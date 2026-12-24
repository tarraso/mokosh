//! Real-socket end-to-end test: the UDP transport and the reliability layer
//! running together over loopback.
//!
//! Unlike `reliability_test.rs` (which drops envelopes on an in-memory channel),
//! this wires the real `UdpServer`/`UdpClient` transports to the real `Server`/
//! `Client` event loops with reliability enabled. It proves the two features
//! integrate over genuine UDP sockets: HELLO handshake, ACK/retransmit plumbing,
//! and ordered delivery all work end-to-end.

use kudel_client::transport::udp::UdpClient;
use kudel_client::transport::{ReliableLink, Transport};
use kudel_client::{Client, ClientConfig};
use kudel_protocol::compression::NoCompressor;
use kudel_protocol::encryption::NoEncryptor;
use kudel_protocol::messages::{
    routes, Disconnect, DisconnectReason, ErrorReason, Hello, HelloError,
};
use kudel_protocol::{
    CodecType, Envelope, EnvelopeFlags, ReliabilityConfig, ReliabilityMode, SessionEnvelope,
    SessionId, TransportCommand, UdpAddressChallenge, UdpAddressResponse, CURRENT_PROTOCOL_VERSION,
};
use kudel_protocol_derive::GameMessage;
use kudel_server::transport::udp::{UdpServer, UdpSessionRateLimitConfig};
use kudel_server::transport::ReliableServerLink;
use kudel_server::transport::ServerTransport;
use kudel_server::{GameEvent, Server, ServerConfig};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, GameMessage)]
#[route_id = 300]
struct TestMsg {
    seq: u32,
    value: f32,
}

fn fast_reliability() -> ReliabilityConfig {
    ReliabilityConfig {
        initial_rto: Duration::from_millis(30),
        min_rto: Duration::from_millis(20),
        max_rto: Duration::from_millis(200),
        backoff_factor: 2.0,
        max_retries: 100,
        default_ttl: Duration::from_secs(30),
        ack_delay: Duration::from_millis(5),
        ordering_buffer_limit: 1024,
        send_window: 64,
        rtt_smoothing: 0.125,
    }
}

fn json() -> CodecType {
    CodecType::from_id(1).unwrap()
}

fn reliable_hello() -> Envelope {
    let hello = Hello {
        guest_resume: false,
        protocol_version: CURRENT_PROTOCOL_VERSION,
        min_protocol_version: 1,
        codec_id: 1,
        schema_hash: 0,
        reliability: true,
    };
    Envelope::new_simple(
        CURRENT_PROTOCOL_VERSION,
        1,
        0,
        routes::HELLO,
        1,
        ReliabilityMode::ReliableOrdered.to_flags(),
        serde_json::to_vec(&hello).unwrap().into(),
    )
}

fn reliable_disconnect() -> Envelope {
    let disconnect = Disconnect {
        reason: DisconnectReason::ClientRequested,
        message: "test disconnect".to_string(),
    };
    Envelope::new_simple(
        CURRENT_PROTOCOL_VERSION,
        1,
        0,
        routes::DISCONNECT,
        2,
        ReliabilityMode::ReliableOrdered.to_flags(),
        serde_json::to_vec(&disconnect).unwrap().into(),
    )
}

fn reliable_game_message(seq: u32) -> Envelope {
    let message = TestMsg {
        seq,
        value: seq as f32,
    };
    Envelope::new_simple(
        CURRENT_PROTOCOL_VERSION,
        1,
        0,
        300,
        seq as u64,
        ReliabilityMode::ReliableOrdered.to_flags(),
        serde_json::to_vec(&message).unwrap().into(),
    )
}

fn probe_envelope(route_id: u16) -> Envelope {
    Envelope::new_simple(
        CURRENT_PROTOCOL_VERSION,
        1,
        0,
        route_id,
        0,
        EnvelopeFlags::empty(),
        Vec::new().into(),
    )
}

struct RawUdpHarness {
    server_addr: std::net::SocketAddr,
    event_rx: mpsc::Receiver<GameEvent>,
    transport_probe_tx: mpsc::Sender<TransportCommand>,
    server_task: tokio::task::JoinHandle<()>,
    transport_task: tokio::task::JoinHandle<()>,
}

impl Drop for RawUdpHarness {
    fn drop(&mut self) {
        self.server_task.abort();
        self.transport_task.abort();
    }
}

async fn spawn_raw_udp_harness(
    udp_config: UdpSessionRateLimitConfig,
    reliability: ReliabilityConfig,
    server_config: ServerConfig,
) -> RawUdpHarness {
    let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = probe.local_addr().unwrap();
    drop(probe);

    let (t_in_tx, t_in_rx) = mpsc::channel(1024);
    let (t_out_tx, t_out_rx) = mpsc::channel(1024);
    let transport_probe_tx = t_out_tx.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

    let transport_task = tokio::spawn(async move {
        let _ = UdpServer::new(server_addr)
            .require_encryption(false)
            .with_session_rate_limit(udp_config)
            .with_ready(ready_tx)
            .run(t_in_tx, t_out_rx)
            .await;
    });
    ready_rx.await.expect("UDP server failed to start");

    let (srv_in_rx, srv_out_tx) = ReliableServerLink::new(reliability.clone())
        .with_tick(Duration::from_millis(10))
        .spawn(t_in_rx, t_out_tx);
    let mut server = Server::with_full_config(
        srv_in_rx,
        srv_out_tx,
        json(),
        json(),
        server_config,
        None,
        None,
        NoCompressor,
        NoEncryptor,
    );

    let (event_tx, event_rx) = mpsc::channel(1024);
    let server_task = tokio::spawn(async move {
        loop {
            match server.tick().await {
                Ok(Some(event)) => {
                    if event_tx.send(event).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
    });

    RawUdpHarness {
        server_addr,
        event_rx,
        transport_probe_tx,
        server_task,
        transport_task,
    }
}

async fn recv_connected(event_rx: &mut mpsc::Receiver<GameEvent>, context: &str) -> SessionId {
    loop {
        match tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("{context}: PlayerConnected timed out"))
            .expect("server event channel closed")
        {
            GameEvent::PlayerConnected(session_id) => return session_id,
            _ => continue,
        }
    }
}

async fn recv_disconnected(event_rx: &mut mpsc::Receiver<GameEvent>, context: &str) -> SessionId {
    loop {
        match tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .unwrap_or_else(|_| panic!("{context}: PlayerDisconnected timed out"))
            .expect("server event channel closed")
        {
            GameEvent::PlayerDisconnected(session_id) => return session_id,
            _ => continue,
        }
    }
}

async fn recv_route(socket: &UdpSocket, route_id: u16, wait: Duration) -> Envelope {
    let deadline = tokio::time::Instant::now() + wait;
    let mut buf = vec![0u8; 65_535];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let len = tokio::time::timeout(remaining, socket.recv(&mut buf))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for route {route_id}"))
            .unwrap();
        let envelope = Envelope::from_bytes(bytes::Bytes::copy_from_slice(&buf[..len])).unwrap();
        if envelope.route_id == route_id {
            return envelope;
        }
    }
}

async fn send_validated_hello(socket: &UdpSocket) {
    let hello = reliable_hello();
    socket.send(&hello.to_bytes()).await.unwrap();
    let challenge = recv_route(
        socket,
        routes::UDP_ADDRESS_CHALLENGE,
        Duration::from_secs(1),
    )
    .await;
    let challenge = UdpAddressChallenge::from_bytes(&challenge.payload).unwrap();
    let response = UdpAddressResponse {
        // Fresh per attempt so same-millisecond reconnects aren't mistaken for a
        // replayed handshake by the server's single-use cache.
        cookie: challenge.cookie,
        client_random: rand::random::<[u8; 32]>(),
        hello,
    };
    let response = Envelope::new_simple(
        CURRENT_PROTOCOL_VERSION,
        3,
        0,
        routes::UDP_ADDRESS_RESPONSE,
        0,
        EnvelopeFlags::empty(),
        response.to_bytes(),
    );
    socket.send(&response.to_bytes()).await.unwrap();
}

async fn assert_route_absent(socket: &UdpSocket, route_id: u16, wait: Duration) {
    let deadline = tokio::time::Instant::now() + wait;
    let mut buf = vec![0u8; 65_535];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, socket.recv(&mut buf)).await {
            Ok(Ok(len)) => {
                let envelope =
                    Envelope::from_bytes(bytes::Bytes::copy_from_slice(&buf[..len])).unwrap();
                assert_ne!(
                    envelope.route_id, route_id,
                    "stale session still routed envelope to its old UDP peer"
                );
            }
            Ok(Err(e)) => panic!("UDP receive failed: {e}"),
            Err(_) => return,
        }
    }
}

/// Server reliably sends ordered messages to a client over real UDP loopback;
/// every message must arrive exactly once and in order.
#[tokio::test]
async fn udp_reliable_ordered_end_to_end() {
    const N: u32 = 12;

    // Pick a free UDP port via a probe socket, then hand the address to UdpServer.
    let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = probe.local_addr().unwrap();
    drop(probe);

    // --- Server: real UdpServer transport <-> Server event loop ---
    let (t_in_tx, t_in_rx) = mpsc::channel(256);
    let (t_out_tx, t_out_rx) = mpsc::channel(256);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

    let server_transport = UdpServer::new(server_addr).require_encryption(false);
    let transport_task = tokio::spawn(async move {
        let _ = server_transport
            .with_ready(ready_tx)
            .run(t_in_tx, t_out_rx)
            .await;
    });
    ready_rx.await.expect("UDP server failed to start");

    // Reliability decorator between the UDP transport and the Server.
    let (srv_in_rx, srv_out_tx) = ReliableServerLink::new(fast_reliability())
        .with_tick(Duration::from_millis(10))
        .spawn(t_in_rx, t_out_tx);

    let server_cfg = ServerConfig::default();
    let mut server = Server::with_full_config(
        srv_in_rx,
        srv_out_tx,
        json(),
        json(),
        server_cfg,
        None,
        None,
        NoCompressor,
        NoEncryptor,
    );

    let server_task = tokio::spawn(async move {
        let mut sent = false;
        loop {
            match server.tick().await {
                Ok(Some(GameEvent::PlayerConnected(s))) => {
                    if !sent {
                        for i in 1..=N {
                            server
                                .send_message_with(
                                    s,
                                    TestMsg {
                                        seq: i,
                                        value: i as f32,
                                    },
                                    ReliabilityMode::ReliableOrdered,
                                    Duration::from_secs(30),
                                )
                                .await
                                .unwrap();
                        }
                        sent = true;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    // --- Client: real UdpClient transport <-> Client event loop ---
    let (cli_in_tx, cli_in_rx) = mpsc::channel(256);
    let (cli_out_tx, cli_out_rx) = mpsc::channel(256);
    let (game_tx, mut game_rx) = mpsc::channel(256);

    // Reliability now lives in the transport decorator: wrap the unreliable
    // UdpClient in ReliableLink (the Client event loop is reliability-agnostic).
    let client_transport = ReliableLink::new(
        UdpClient::new(server_addr.to_string()).require_encryption(false),
        fast_reliability(),
    )
    .with_tick(Duration::from_millis(10));
    let client_transport_task = tokio::spawn(async move {
        let _ = client_transport.run(cli_in_tx, cli_out_rx).await;
    });

    let client_cfg = ClientConfig {
        reliability: Some(fast_reliability()),
        retransmit_tick: Duration::from_millis(10),
        ..Default::default()
    };
    let mut client = Client::with_full_config(
        cli_in_rx,
        cli_out_tx,
        json(),
        json(),
        client_cfg,
        None,
        NoCompressor,
        NoEncryptor,
        Some(game_tx),
    );
    client.connect().await.unwrap();
    let client_task = tokio::spawn(async move { client.run().await });

    // Collect delivered game messages; expect 1..=N in order, exactly once.
    let mut received: Vec<u32> = Vec::new();
    while received.len() < N as usize {
        match tokio::time::timeout(Duration::from_secs(10), game_rx.recv()).await {
            Ok(Some(env)) => {
                let msg: TestMsg = serde_json::from_slice(&env.payload).unwrap();
                received.push(msg.seq);
            }
            _ => break,
        }
    }

    server_task.abort();
    client_task.abort();
    transport_task.abort();
    client_transport_task.abort();

    assert_eq!(
        received,
        (1..=N).collect::<Vec<_>>(),
        "all reliable-ordered messages should arrive over real UDP, exactly once, in order"
    );
}

/// Same as above but with UDP datagram encryption (per-session keys) enabled on
/// both ends: proves the key-agreement handshake and epoch switch work through the
/// full `ReliableLink` + `Client`/`Server` stack, not just at the transport level.
#[tokio::test]
async fn udp_encrypted_reliable_end_to_end() {
    const N: u32 = 6;
    const PSK: [u8; 32] = [0x5a; 32];

    let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = probe.local_addr().unwrap();
    drop(probe);

    // Server transport with datagram encryption required.
    let (t_in_tx, t_in_rx) = mpsc::channel(256);
    let (t_out_tx, t_out_rx) = mpsc::channel(256);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let server_transport = UdpServer::new(server_addr)
        .with_datagram_encryption(PSK)
        .require_encryption(true);
    let transport_task = tokio::spawn(async move {
        let _ = server_transport
            .with_ready(ready_tx)
            .run(t_in_tx, t_out_rx)
            .await;
    });
    ready_rx.await.expect("UDP server failed to start");

    let (srv_in_rx, srv_out_tx) = ReliableServerLink::new(fast_reliability())
        .with_tick(Duration::from_millis(10))
        .spawn(t_in_rx, t_out_tx);
    let server_cfg = ServerConfig::default();
    let mut server = Server::with_full_config(
        srv_in_rx,
        srv_out_tx,
        json(),
        json(),
        server_cfg,
        None,
        None,
        NoCompressor,
        NoEncryptor,
    );
    let server_task = tokio::spawn(async move {
        let mut sent = false;
        loop {
            match server.tick().await {
                Ok(Some(GameEvent::PlayerConnected(s))) => {
                    if !sent {
                        for i in 1..=N {
                            server
                                .send_message_with(
                                    s,
                                    TestMsg {
                                        seq: i,
                                        value: i as f32,
                                    },
                                    ReliabilityMode::ReliableOrdered,
                                    Duration::from_secs(30),
                                )
                                .await
                                .unwrap();
                        }
                        sent = true;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    // Client transport with the same PSK.
    let (cli_in_tx, cli_in_rx) = mpsc::channel(256);
    let (cli_out_tx, cli_out_rx) = mpsc::channel(256);
    let (game_tx, mut game_rx) = mpsc::channel(256);
    let client_transport = ReliableLink::new(
        UdpClient::new(server_addr.to_string())
            .with_datagram_encryption(PSK)
            .require_encryption(true),
        fast_reliability(),
    )
    .with_tick(Duration::from_millis(10));
    let client_transport_task = tokio::spawn(async move {
        let _ = client_transport.run(cli_in_tx, cli_out_rx).await;
    });

    let client_cfg = ClientConfig {
        reliability: Some(fast_reliability()),
        retransmit_tick: Duration::from_millis(10),
        ..Default::default()
    };
    let mut client = Client::with_full_config(
        cli_in_rx,
        cli_out_tx,
        json(),
        json(),
        client_cfg,
        None,
        NoCompressor,
        NoEncryptor,
        Some(game_tx),
    );
    client.connect().await.unwrap();
    let client_task = tokio::spawn(async move { client.run().await });

    let mut received: Vec<u32> = Vec::new();
    while received.len() < N as usize {
        match tokio::time::timeout(Duration::from_secs(10), game_rx.recv()).await {
            Ok(Some(env)) => {
                let msg: TestMsg = serde_json::from_slice(&env.payload).unwrap();
                received.push(msg.seq);
            }
            _ => break,
        }
    }

    server_task.abort();
    client_task.abort();
    transport_task.abort();
    client_transport_task.abort();

    assert_eq!(
        received,
        (1..=N).collect::<Vec<_>>(),
        "encrypted reliable-ordered messages should arrive exactly once, in order"
    );
}

/// Client sends reliable-ordered messages to the server **through `ClientHandle`**
/// (not the raw transport channel). Proves the handle routes sends via the running
/// `Client`, so the reliability layer engages: every message arrives at the server
/// exactly once and in order over real UDP.
#[tokio::test]
async fn udp_client_handle_reliable_to_server() {
    const N: u32 = 12;

    let probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = probe.local_addr().unwrap();
    drop(probe);

    // --- Server ---
    let (t_in_tx, t_in_rx) = mpsc::channel(256);
    let (t_out_tx, t_out_rx) = mpsc::channel(256);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

    let server_transport = UdpServer::new(server_addr).require_encryption(false);
    let transport_task = tokio::spawn(async move {
        let _ = server_transport
            .with_ready(ready_tx)
            .run(t_in_tx, t_out_rx)
            .await;
    });
    ready_rx.await.expect("UDP server failed to start");

    // Reliability decorator between the UDP transport and the Server.
    let (srv_in_rx, srv_out_tx) = ReliableServerLink::new(fast_reliability())
        .with_tick(Duration::from_millis(10))
        .spawn(t_in_rx, t_out_tx);

    let server_cfg = ServerConfig::default();
    let mut server = Server::with_full_config(
        srv_in_rx,
        srv_out_tx,
        json(),
        json(),
        server_cfg,
        None,
        None,
        NoCompressor,
        NoEncryptor,
    );

    // Server forwards received game messages (route 300) to the test.
    let (recv_tx, mut recv_rx) = mpsc::channel(256);
    let server_task = tokio::spawn(async move {
        loop {
            match server.tick().await {
                Ok(Some(GameEvent::GameMessage { envelope, .. })) => {
                    if envelope.route_id == 300 {
                        let msg: TestMsg = serde_json::from_slice(&envelope.payload).unwrap();
                        let _ = recv_tx.send(msg.seq).await;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    // --- Client ---
    let (cli_in_tx, cli_in_rx) = mpsc::channel(256);
    let (cli_out_tx, cli_out_rx) = mpsc::channel(256);
    let (game_tx, _game_rx) = mpsc::channel(256);

    // Reliability now lives in the transport decorator: wrap the unreliable
    // UdpClient in ReliableLink (the Client event loop is reliability-agnostic).
    let client_transport = ReliableLink::new(
        UdpClient::new(server_addr.to_string()).require_encryption(false),
        fast_reliability(),
    )
    .with_tick(Duration::from_millis(10));
    let client_transport_task = tokio::spawn(async move {
        let _ = client_transport.run(cli_in_tx, cli_out_rx).await;
    });

    let client_cfg = ClientConfig {
        reliability: Some(fast_reliability()),
        retransmit_tick: Duration::from_millis(10),
        ..Default::default()
    };
    let mut client = Client::with_full_config(
        cli_in_rx,
        cli_out_tx,
        json(),
        json(),
        client_cfg,
        None,
        NoCompressor,
        NoEncryptor,
        Some(game_tx),
    );
    // Grab the handle BEFORE run() consumes the client.
    let handle = client.handle();
    client.connect().await.unwrap();
    let client_task = tokio::spawn(async move { client.run().await });

    // Send through the handle (not the raw transport channel). Retransmission
    // covers any sent before the handshake completes.
    for i in 1..=N {
        handle
            .send_message(
                json(),
                &TestMsg {
                    seq: i,
                    value: i as f32,
                },
                ReliabilityMode::ReliableOrdered,
                None,
            )
            .expect("queue send via handle");
    }

    let mut received: Vec<u32> = Vec::new();
    while received.len() < N as usize {
        match tokio::time::timeout(Duration::from_secs(10), recv_rx.recv()).await {
            Ok(Some(seq)) => received.push(seq),
            _ => break,
        }
    }

    server_task.abort();
    client_task.abort();
    transport_task.abort();
    client_transport_task.abort();

    assert_eq!(
        received,
        (1..=N).collect::<Vec<_>>(),
        "messages sent via ClientHandle must reach the server reliably, in order, exactly once"
    );
}

#[tokio::test]
async fn udp_connection_timeout_reclaims_transport_and_reliability_session() {
    // Keep HELLO_OK unacknowledged in a one-message window. Timeout teardown
    // must bypass that full reliability window.
    let reliability = ReliabilityConfig {
        send_window: 1,
        ..fast_reliability()
    };
    let server_cfg = ServerConfig {
        max_concurrent_sessions: 1,
        connection_timeout: Duration::from_millis(50),
        keepalive_interval: Duration::from_secs(30),
        ..Default::default()
    };
    let mut harness = spawn_raw_udp_harness(
        UdpSessionRateLimitConfig::default(),
        reliability,
        server_cfg,
    )
    .await;

    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client.connect(harness.server_addr).await.unwrap();
    send_validated_hello(&client).await;

    let old_session = recv_connected(&mut harness.event_rx, "initial HELLO").await;
    let _hello_ok = recv_route(&client, routes::HELLO_OK, Duration::from_secs(1)).await;

    let disconnected_session = recv_disconnected(&mut harness.event_rx, "connection timeout").await;
    assert_eq!(disconnected_session, old_session);

    let disconnect = recv_route(&client, routes::DISCONNECT, Duration::from_secs(1)).await;
    let disconnect: Disconnect = serde_json::from_slice(&disconnect.payload).unwrap();
    assert_eq!(disconnect.reason, DisconnectReason::Timeout);

    // Probe the transport directly. If session_to_addr leaked, this route would
    // still be delivered to the old peer.
    const STALE_PROBE_ROUTE: u16 = 321;
    harness
        .transport_probe_tx
        .send(TransportCommand::Send(SessionEnvelope::new(
            old_session,
            probe_envelope(STALE_PROBE_ROUTE),
        )))
        .await
        .unwrap();
    assert_route_absent(&client, STALE_PROBE_ROUTE, Duration::from_millis(150)).await;

    // The same SocketAddr must mint a new UDP SessionId. Reusing reliable
    // control sequence 1 must be accepted by a fresh reliability pipe.
    send_validated_hello(&client).await;
    let new_session = recv_connected(&mut harness.event_rx, "reconnect after timeout").await;
    assert_ne!(new_session, old_session);
    let _hello_ok = recv_route(&client, routes::HELLO_OK, Duration::from_secs(1)).await;
}

#[tokio::test]
async fn udp_session_limit_rejects_and_releases_transport_state() {
    let server_cfg = ServerConfig {
        max_concurrent_sessions: 1,
        ..Default::default()
    };
    let mut harness = spawn_raw_udp_harness(
        UdpSessionRateLimitConfig::default(),
        fast_reliability(),
        server_cfg,
    )
    .await;

    let first = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    first.connect(harness.server_addr).await.unwrap();
    send_validated_hello(&first).await;

    let first_session = recv_connected(&mut harness.event_rx, "first connection").await;
    let _hello_ok = recv_route(&first, routes::HELLO_OK, Duration::from_secs(1)).await;

    let rejected = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    rejected.connect(harness.server_addr).await.unwrap();
    send_validated_hello(&rejected).await;

    let hello_error = recv_route(&rejected, routes::HELLO_ERROR, Duration::from_secs(1)).await;
    let hello_error: HelloError = serde_json::from_slice(&hello_error.payload).unwrap();
    assert_eq!(hello_error.reason, ErrorReason::ServerFull);
    let disconnect = recv_route(&rejected, routes::DISCONNECT, Duration::from_secs(1)).await;
    let disconnect: Disconnect = serde_json::from_slice(&disconnect.payload).unwrap();
    assert_eq!(disconnect.reason, DisconnectReason::Overloaded);

    // Reaching the admission cap must not disrupt an already-established peer.
    first
        .send(&reliable_game_message(1).to_bytes())
        .await
        .unwrap();
    let game_event = tokio::time::timeout(Duration::from_secs(2), harness.event_rx.recv())
        .await
        .expect("existing session game message timed out")
        .expect("server event channel closed");
    match game_event {
        GameEvent::GameMessage {
            session_id,
            envelope,
        } => {
            assert_eq!(session_id, first_session);
            assert_eq!(envelope.route_id, 300);
            let message: TestMsg = serde_json::from_slice(&envelope.payload).unwrap();
            assert_eq!(message.seq, 1);
        }
        other => panic!("expected GameMessage from existing session, got {other:?}"),
    }

    first.send(&reliable_disconnect().to_bytes()).await.unwrap();
    let disconnected_session =
        recv_disconnected(&mut harness.event_rx, "first client disconnect").await;
    assert_eq!(disconnected_session, first_session);

    // The rejection DISCONNECT must have removed this peer from both the UDP
    // routing maps and the reliability peer set, so control sequence 1 is fresh.
    send_validated_hello(&rejected).await;
    let admitted_session =
        recv_connected(&mut harness.event_rx, "reconnect after capacity release").await;
    assert_ne!(admitted_session, first_session);
    let _hello_ok = recv_route(&rejected, routes::HELLO_OK, Duration::from_secs(1)).await;
}

#[tokio::test]
async fn udp_per_ip_session_creation_flood_is_limited() {
    const BURST: usize = 2;
    const FLOOD_CLIENTS: usize = 32;

    let udp_config = UdpSessionRateLimitConfig {
        max_new_sessions_per_second: 0,
        burst: BURST as u32,
        ..Default::default()
    };
    let server_config = ServerConfig {
        max_concurrent_sessions: 64,
        ..Default::default()
    };
    let mut harness = spawn_raw_udp_harness(udp_config, fast_reliability(), server_config).await;

    let mut accepted = Vec::new();
    for index in 0..BURST {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.connect(harness.server_addr).await.unwrap();
        send_validated_hello(&socket).await;
        let session_id = recv_connected(
            &mut harness.event_rx,
            &format!("accepted burst client {index}"),
        )
        .await;
        let _hello_ok = recv_route(&socket, routes::HELLO_OK, Duration::from_secs(1)).await;
        accepted.push((socket, session_id));
    }
    assert_ne!(accepted[0].1, accepted[1].1);

    let mut flood = Vec::with_capacity(FLOOD_CLIENTS);
    for _ in 0..FLOOD_CLIENTS {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.connect(harness.server_addr).await.unwrap();
        send_validated_hello(&socket).await;
        flood.push(socket);
    }

    // All flood sockets share 127.0.0.1's exhausted bucket. Admission happens
    // before SessionId/reliability allocation, so no game event or response
    // (including ACK, HELLO_ERROR, or DISCONNECT) may be produced.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), harness.event_rx.recv())
            .await
            .is_err(),
        "same-IP flood unexpectedly created a server session"
    );
    let mut buf = [0u8; 65_535];
    for socket in &flood {
        match socket.try_recv(&mut buf) {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Ok(len) => {
                let envelope =
                    Envelope::from_bytes(bytes::Bytes::copy_from_slice(&buf[..len])).unwrap();
                panic!(
                    "rate-limited flood client unexpectedly received route {}",
                    envelope.route_id
                );
            }
            Err(error) => panic!("failed to inspect flood socket: {error}"),
        }
    }

    // Empty admission tokens affect only new sessions. An established peer
    // must still traverse UDP + reliability + Server normally.
    accepted[0]
        .0
        .send(&reliable_game_message(1).to_bytes())
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(2), harness.event_rx.recv())
        .await
        .expect("existing session stopped working after flood")
        .expect("server event channel closed");
    match event {
        GameEvent::GameMessage {
            session_id,
            envelope,
        } => {
            assert_eq!(session_id, accepted[0].1);
            assert_eq!(envelope.route_id, 300);
            let message: TestMsg = serde_json::from_slice(&envelope.payload).unwrap();
            assert_eq!(message.seq, 1);
        }
        other => panic!("expected GameMessage after flood, got {other:?}"),
    }
}

/// One `Reliable` message must not stop the `ReliableOrdered` ones after it, and
/// more than a send window of them must get through. The network loses nothing.
#[tokio::test]
async fn udp_mixed_reliable_modes_all_arrive() {
    const COUNT: u32 = 150;
    let (ready, address) = tokio::sync::oneshot::channel();
    let udp = UdpServer::new("127.0.0.1:0".parse().unwrap())
        .with_datagram_encryption([1; 32])
        .with_ready(ready);
    let (incoming, outgoing, _task) = ReliableServerLink::new(fast_reliability())
        .wrap(udp)
        .start();
    let mut server = Server::new(incoming, outgoing);

    let (in_tx, in_rx) = mpsc::channel(64);
    let (out_tx, out_rx) = mpsc::channel(64);
    let config = ClientConfig {
        reliability: Some(fast_reliability()),
        ..Default::default()
    };
    let mut client = Client::with_full_config(
        in_rx,
        out_tx,
        json(),
        json(),
        config,
        None,
        NoCompressor,
        NoEncryptor,
        None,
    );
    client.connect().await.unwrap();
    let handle = client.handle();
    let udp = UdpClient::new(address.await.unwrap().to_string()).with_datagram_encryption([1; 32]);
    let link = ReliableLink::new(udp, fast_reliability());
    tokio::spawn(client.run_with(link, in_tx, out_rx));

    let mut sender = Some(handle);
    let mut got = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while got.len() < COUNT as usize {
            match server.tick().await.unwrap() {
                Some(GameEvent::PlayerConnected(_)) => {
                    let handle = sender.take().unwrap();
                    tokio::spawn(async move {
                        for seq in 0..COUNT {
                            let mode = match seq % 10 {
                                5 => ReliabilityMode::Reliable,
                                _ => ReliabilityMode::ReliableOrdered,
                            };
                            let message = TestMsg { seq, value: 0.0 };
                            handle.send_message(json(), &message, mode, None).unwrap();
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    });
                }
                Some(GameEvent::GameMessage { envelope, .. }) => {
                    got.push(json().decode::<TestMsg>(&envelope.payload).unwrap().seq);
                }
                Some(GameEvent::PlayerDisconnected(_)) => break,
                _ => {}
            }
        }
    })
    .await;
    got.sort();
    assert_eq!(got, (0..COUNT).collect::<Vec<_>>());
}

/// The TTL given to `send_message_with` reaches the reliability layer.
#[tokio::test]
async fn message_ttl_overrides_the_default() {
    use kudel_protocol::{PeerIdentity, ReliabilitySupport, TransportEvent};
    let (net_tx, net_rx) = mpsc::channel(64);
    let (to_net, mut sent) = mpsc::channel(64);
    let (incoming, outgoing) = ReliableServerLink::new(fast_reliability())
        .with_tick(Duration::from_millis(5))
        .spawn(net_rx, to_net);
    let mut server = Server::new(incoming, outgoing);
    let session_id = SessionId::new_v4();
    net_tx
        .send(TransportEvent::Opened {
            session_id,
            identity: PeerIdentity::Anonymous,
            reliability: ReliabilitySupport::Off,
        })
        .await
        .unwrap();
    let hello = SessionEnvelope::new(session_id, reliable_hello());
    net_tx.send(TransportEvent::Message(hello)).await.unwrap();
    let wait = Duration::from_secs(5);
    let connected = async {
        while !matches!(
            server.tick().await.unwrap(),
            Some(GameEvent::PlayerConnected(_))
        ) {}
    };
    tokio::time::timeout(wait, connected).await.unwrap();

    let message = TestMsg { seq: 1, value: 0.0 };
    let ttl = Duration::from_millis(50); // the default is 30 s
    server
        .send_message_with(session_id, message, ReliabilityMode::Reliable, ttl)
        .await
        .unwrap();
    let dropped = async {
        while !matches!(
            server.tick().await.unwrap(),
            Some(GameEvent::MessageDropped { .. })
        ) {}
    };
    tokio::time::timeout(wait, dropped).await.unwrap();
    // The other side is told not to wait for it.
    let skipped = async {
        while !matches!(sent.recv().await.unwrap(),
            TransportCommand::Send(m) if m.envelope.route_id == routes::SKIP)
        {}
    };
    tokio::time::timeout(wait, skipped).await.unwrap();
}
