//! 2D Platformer Server over **UDP** with the reliability layer enabled.
//!
//! Same game logic as `platformer_server`, but the transport is `UdpServer`
//! (unreliable datagrams) with Kudel's reliability layer turned on. The HELLO
//! handshake and reliable game messages survive packet loss; unreliable inputs
//! are delivered best-effort.
//!
//! Run (two terminals):
//! ```bash
//! cargo run --example platformer_server_udp
//! cargo run --example platformer_client_udp
//! ```

use kudel_examples_shared::platformer::{PlatformerSimulation, PlayerInput, Simulation};
use kudel_examples_shared::DEMO_UDP_PSK;
use kudel_protocol::compression::NoCompressor;
use kudel_protocol::encryption::NoEncryptor;
use kudel_protocol::{
    resume::ResumeSnapshot, CodecType, GameMessage, ReliabilityConfig, ReliabilityMode,
};
use kudel_server::transport::udp::UdpServer;
use kudel_server::transport::ReliableServerLink;
use kudel_server::transport::ServerTransport;
use kudel_server::{GameEvent, Server, ServerConfig};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::mpsc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();

    println!("🎮 Starting 2D Platformer Server (UDP) on port 8080...");

    // Channels between the UDP transport and the reliability decorator.
    let (t_in_tx, t_in_rx) = mpsc::channel(100);
    let (t_out_tx, t_out_rx) = mpsc::channel(100);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

    // Start the UDP transport. A short handshake derives per-session, per-direction
    // keys from the shared PSK, and every datagram is authenticated and bound to its
    // session, direction, and sequence (with an anti-replay window) — closing
    // on-path / same-NAT replay, redirection, and reflection (UDP security #3).
    // `require_encryption(true)` makes startup fail closed if the key is dropped.
    let addr: SocketAddr = "127.0.0.1:8080".parse()?;
    let transport = UdpServer::new(addr)
        .with_datagram_encryption(DEMO_UDP_PSK)
        .require_encryption(true);
    tokio::spawn(async move {
        if let Err(e) = transport.with_ready(ready_tx).run(t_in_tx, t_out_rx).await {
            eprintln!("❌ Transport error: {}", e);
        }
    });
    ready_rx.await.expect("Transport failed to start");

    // Reliability decorator between the transport and the Server (the event loop
    // is reliability-agnostic; the link adds ACK/retransmit/ordering per session).
    let (incoming_rx, outgoing_tx) =
        ReliableServerLink::new(ReliabilityConfig::default()).spawn(t_in_rx, t_out_tx);

    // Server with the reliability layer enabled (required for UDP). The handshake
    // negotiates reliability, so the client must also enable it.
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

    println!("✅ Server running on udp://127.0.0.1:8080 (reliability ON, datagram encryption ON)");
    println!("📊 Initial boxes spawned: {}", platformer_sim.boxes.len());
    println!("🎮 Waiting for players to connect...\n");

    // Physics tick (~60 FPS).
    let mut physics_interval = tokio::time::interval(Duration::from_millis(16));

    loop {
        tokio::select! {
            _ = physics_interval.tick() => {
                platformer_sim.step_physics(0.016);

                // Snapshots are high-rate latest-wins state → send UNRELIABLE
                // (sequenced: stale ones dropped). Reliable-ordered at 60/s would
                // saturate the ACK window and drop clients (Overloaded). The
                // reliable path is still exercised by the HELLO/AUTH handshake.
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
                            server.supply_resume_snapshot(player_id, session_id, ResumeSnapshot {
                                snapshot_id, route_id: kudel_examples_shared::platformer::GameState::ROUTE_ID,
                                schema_hash: kudel_examples_shared::platformer::GameState::SCHEMA_HASH,
                                codec_id: 1, payload: serde_json::to_vec(&state)?,
                            }).await?;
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
