//! 2D Platformer Server over **QUIC**.
//!
//! Same game logic as `platformer_server_udp`. QUIC provides encryption and every
//! delivery mode, so there is no pre-shared key and no `ReliableServerLink`.
//! The player who hosts sends the printed address and fingerprint to the others.
//!
//! Run (two terminals):
//! ```bash
//! cargo run --features quic --example platformer_server_quic
//! cargo run --features quic --example platformer_client_quic -- 127.0.0.1:8080 <fingerprint>
//! ```
//!
//! Optional arguments: `[bind address] [identity directory]`. Bind `0.0.0.0:8080`
//! to accept players from the LAN. With a directory, the certificate is kept
//! there and the fingerprint survives restarts.

use kudel_examples_shared::platformer::{PlatformerSimulation, PlayerInput, Simulation};
use kudel_protocol::compression::NoCompressor;
use kudel_protocol::encryption::NoEncryptor;
use kudel_protocol::messages::DisconnectReason;
use kudel_protocol::quic::QuicIdentity;
use kudel_protocol::{
    resume::ResumeSnapshot, CodecType, GameMessage, ReliabilityConfig, ReliabilityMode,
};
use kudel_server::transport::quic::QuicServer;
use kudel_server::transport::ServerTransport;
use kudel_server::{GameEvent, Server, ServerConfig};
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc;

/// Loads the host's certificate, or creates it on the first run.
fn load_or_create_identity(dir: &Path) -> Result<QuicIdentity, Box<dyn std::error::Error>> {
    let (cert, key) = (dir.join("cert.der"), dir.join("key.der"));
    if cert.exists() && key.exists() {
        return Ok(QuicIdentity::from_der(
            std::fs::read(cert)?,
            std::fs::read(key)?,
        )?);
    }
    let identity = QuicIdentity::generate()?;
    std::fs::create_dir_all(dir)?;
    // `create_new` never overwrites half of an existing pair.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(key)?.write_all(identity.private_key_der())?;
    options.open(cert)?.write_all(identity.certificate_der())?;
    Ok(identity)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();

    let mut args = std::env::args().skip(1);
    let addr: SocketAddr = args.next().as_deref().unwrap_or("127.0.0.1:8080").parse()?;
    let identity = match args.next() {
        Some(dir) => load_or_create_identity(Path::new(&dir))?,
        None => QuicIdentity::generate()?,
    };

    let transport = QuicServer::bind(addr, identity)?;
    let addr = transport.local_addr()?;
    let fingerprint = transport.fingerprint();
    let (in_tx, incoming_rx) = mpsc::channel(100);
    let (outgoing_tx, out_rx) = mpsc::channel(100);
    tokio::spawn(async move {
        if let Err(e) = transport.run(in_tx, out_rx).await {
            eprintln!("❌ Transport error: {}", e);
        }
    });

    // `reliability` must be set: it tells both event loops that messages carry
    // delivery modes and may arrive out of order. QUIC does the actual work, so
    // the retransmission settings inside are not used.
    let config = ServerConfig {
        guest_resume: Some(Default::default()),
        keepalive_interval: Duration::from_secs(1),
        connection_timeout: Duration::from_secs(3),
        reliability: Some(ReliabilityConfig::default()),
        ..Default::default()
    };
    let mut server = Server::with_full_config(
        incoming_rx,
        outgoing_tx,
        CodecType::from_id(1).unwrap(), // JSON control codec
        CodecType::from_id(1).unwrap(), // JSON game codec
        config,
        None, // no message registry
        None, // no auth provider
        NoCompressor,
        NoEncryptor,
    );

    let mut platformer_sim = PlatformerSimulation::new();
    let mut snapshot_id = 0;

    println!("✅ Server running on quic://{addr}");
    println!("🔑 Certificate fingerprint: {fingerprint}");
    println!("📊 Initial boxes spawned: {}", platformer_sim.boxes.len());
    println!("🎮 Waiting for players to connect...\n");

    // Physics tick (~60 FPS).
    let mut physics_interval = tokio::time::interval(Duration::from_millis(16));

    loop {
        tokio::select! {
            _ = physics_interval.tick() => {
                platformer_sim.step_physics(0.016);

                // Only the newest snapshot matters. One that does not fit a datagram
                // travels on its own stream, so the size does not need attention here.
                if server.client_count() > 0 {
                    let snapshot = platformer_sim.snapshot();
                    if let Err(e) = server
                        .broadcast_with(snapshot, ReliabilityMode::UnreliableSequenced, Duration::from_secs(1))
                        .await
                    {
                        eprintln!("Failed to broadcast snapshot: {}", e);
                    }
                }
            }

            result = server.tick() => {
                if let Some(event) = result? {
                    match event {
                        GameEvent::GuestCreated(id) => platformer_sim.add_player(id),
                        GameEvent::GuestEnded(id) => platformer_sim.remove_player(id),
                        GameEvent::GuestSuspended(id) => platformer_sim.apply_input_to_player(id, &PlayerInput { move_x: 0.0, jump: false }),
                        GameEvent::GuestResumed { player_id, session_id } => println!("Ready: player={player_id}, transport={session_id}"),
                        GameEvent::SnapshotRequired { player_id, session_id } => {
                            // Clear the last input during live handover, too; retain the body.
                            platformer_sim.apply_input_to_player(player_id, &PlayerInput { move_x: 0.0, jump: false });
                            snapshot_id += 1;
                            let state = platformer_sim.snapshot();
                            let supplied = server.supply_resume_snapshot(player_id, session_id, ResumeSnapshot {
                                snapshot_id, route_id: kudel_examples_shared::platformer::GameState::ROUTE_ID,
                                schema_hash: kudel_examples_shared::platformer::GameState::SCHEMA_HASH,
                                codec_id: 1, payload: serde_json::to_vec(&state)?,
                            }).await;
                            // The world may outgrow the resume limit, or the player may
                            // already be gone. Either way only this player is affected.
                            if let Err(e) = supplied {
                                eprintln!("Cannot sync player {player_id}: {e}");
                                let _ = server
                                    .disconnect_session(session_id, DisconnectReason::Overloaded, e.to_string())
                                    .await;
                            }
                        }
                        GameEvent::PlayerConnected(session_id) => {
                            platformer_sim.add_player(session_id);
                            println!("👤 Player {} joined (total: {})",
                                session_id, server.client_count());
                        }

                        GameEvent::PlayerDisconnected(session_id) => {
                            platformer_sim.remove_player(session_id);
                            println!("👋 Player {} left (total: {})",
                                session_id, server.client_count());
                        }

                        GameEvent::GameMessage { session_id, envelope } => {
                            if envelope.route_id == 100 {
                                if let Ok(input) = serde_json::from_slice::<PlayerInput>(&envelope.payload) {
                                    if let Some(id) = server.player_id(session_id) { platformer_sim.apply_input_to_player(id, &input); }
                                } else {
                                    eprintln!("Failed to decode PlayerInput from {}", session_id);
                                }
                            }
                        }

                        GameEvent::MessageDropped { session_id, seq, route_id } => {
                            eprintln!("⚠️  Dropped reliable msg to {} (seq={}, route={})",
                                session_id, seq, route_id);
                        }
                    }
                }
            }
        }
    }
}
