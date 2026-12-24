//! End-to-end tests of the QUIC transport over real loopback sockets.

use bytes::Bytes;
use kudel_client::reconnect::{
    ReconnectConfig, ReconnectError, ReconnectState, ReconnectingClient,
};
use kudel_client::transport::quic::{QuicClient, QuicClientError};
use kudel_client::transport::Transport;
use kudel_client::{Client, ClientConfig};
use kudel_protocol::compression::NoCompressor;
use kudel_protocol::encryption::NoEncryptor;
use kudel_protocol::messages::{routes, DisconnectReason};
use kudel_protocol::quic::{CertificateFingerprint, QuicConfig, QuicError, QuicIdentity};
use kudel_protocol::resume::ResumeSnapshot;
use kudel_protocol::{
    CloseReason, CodecType, Envelope, EnvelopeFlags, GameMessage, ReliabilityConfig,
    ReliabilityMode, SessionEnvelope, SessionId, TransportCommand, TransportEvent,
    CURRENT_PROTOCOL_VERSION,
};
use kudel_protocol_derive::GameMessage;
use kudel_server::transport::admission::SessionRateLimitConfig;
use kudel_server::transport::quic::QuicServer;
use kudel_server::transport::ServerTransport;
use kudel_server::{GameEvent, Server, ServerConfig};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const MODES: [ReliabilityMode; 4] = [
    ReliabilityMode::Unreliable,
    ReliabilityMode::UnreliableSequenced,
    ReliabilityMode::Reliable,
    ReliabilityMode::ReliableOrdered,
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, GameMessage)]
#[route_id = 300]
struct TestMsg {
    seq: u32,
}

fn json() -> CodecType {
    CodecType::from_id(1).unwrap()
}

fn envelope(route: u16, msg_id: u64, mode: ReliabilityMode, payload: impl Into<Bytes>) -> Envelope {
    Envelope::new_simple(
        CURRENT_PROTOCOL_VERSION,
        1,
        0,
        route,
        msg_id,
        mode.to_flags(),
        payload.into(),
    )
}

fn ordered(route: u16) -> Envelope {
    envelope(route, 0, ReliabilityMode::ReliableOrdered, "{}")
}

// ---- transport-level harness: raw envelopes, no event loops ----

struct Host {
    addr: SocketAddr,
    fingerprint: CertificateFingerprint,
    rx: mpsc::Receiver<TransportEvent>,
    tx: mpsc::Sender<TransportCommand>,
}

fn host(config: QuicConfig) -> Host {
    host_with(|server| server.with_config(config).unwrap())
}

fn host_with(configure: impl FnOnce(QuicServer) -> QuicServer) -> Host {
    let server = configure(
        QuicServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            QuicIdentity::generate().unwrap(),
        )
        .unwrap(),
    );
    let (addr, fingerprint) = (server.local_addr().unwrap(), server.fingerprint());
    let (in_tx, rx) = mpsc::channel(4096);
    let (tx, out_rx) = mpsc::channel(4096);
    tokio::spawn(server.run(in_tx, out_rx));
    Host {
        addr,
        fingerprint,
        rx,
        tx,
    }
}

struct Peer {
    rx: mpsc::Receiver<Envelope>,
    tx: mpsc::Sender<Envelope>,
    task: JoinHandle<Result<(), QuicClientError>>,
}

fn dial(host: &Host, inbox: usize) -> Peer {
    let client = QuicClient::new(host.addr.to_string(), host.fingerprint);
    let (in_tx, rx) = mpsc::channel(inbox);
    let (tx, out_rx) = mpsc::channel(4096);
    let task = tokio::spawn(client.run(in_tx, out_rx));
    Peer { rx, tx, task }
}

impl Host {
    /// Next message; connections opening and closing are skipped.
    async fn recv(&mut self) -> SessionEnvelope {
        loop {
            if let TransportEvent::Message(message) = self.event().await {
                return message;
            }
        }
    }

    async fn event(&mut self) -> TransportEvent {
        timeout(WAIT, self.rx.recv()).await.unwrap().unwrap()
    }

    async fn closed(&mut self) -> (SessionId, CloseReason) {
        loop {
            if let TransportEvent::Closed { session_id, reason } = self.event().await {
                return (session_id, reason);
            }
        }
    }

    async fn send(&self, session: SessionId, envelope: Envelope) {
        self.tx
            .send(TransportCommand::Send(SessionEnvelope::new(
                session, envelope,
            )))
            .await
            .unwrap();
    }

    /// Completes the HELLO exchange that opens unordered traffic both ways.
    async fn accept(&mut self, peer: &mut Peer) -> SessionId {
        peer.tx.send(ordered(routes::HELLO)).await.unwrap();
        let hello = self.recv().await;
        assert_eq!(hello.envelope.route_id, routes::HELLO);
        assert!(hello.protected);
        self.send(hello.session_id, ordered(routes::HELLO_OK)).await;
        assert_eq!(peer.recv().await.route_id, routes::HELLO_OK);
        hello.session_id
    }
}

impl Peer {
    async fn recv(&mut self) -> Envelope {
        timeout(WAIT, self.rx.recv()).await.unwrap().unwrap()
    }

    async fn result(self) -> Result<(), QuicClientError> {
        timeout(WAIT, self.task).await.unwrap().unwrap()
    }
}

#[tokio::test]
async fn every_mode_works_in_both_directions_at_any_size() {
    let mut host = host(QuicConfig::default());
    let mut peer = dial(&host, 4096);
    let session = host.accept(&mut peer).await;

    // Below the MTU, above it, and above a UDP datagram's 64 KiB maximum.
    for (id, size) in [(1, 10), (2, 5_000), (3, 200_000)] {
        for mode in MODES {
            let sent = envelope(300, id, mode, vec![id as u8; size]);
            peer.tx.send(sent.clone()).await.unwrap();
            let received = host.recv().await;
            assert_eq!(received.session_id, session);
            assert_eq!(received.envelope, sent, "client to server, {mode:?}");
            host.send(session, sent.clone()).await;
            assert_eq!(peer.recv().await, sent, "server to client, {mode:?}");
        }
    }
}

#[tokio::test]
async fn ordered_messages_keep_order_and_reliable_ones_all_arrive() {
    let mut host = host(QuicConfig::default());
    let mut peer = dial(&host, 4096);
    host.accept(&mut peer).await;

    for id in 1..=300 {
        for mode in [ReliabilityMode::ReliableOrdered, ReliabilityMode::Reliable] {
            peer.tx.send(envelope(300, id, mode, "x")).await.unwrap();
        }
    }
    let (mut in_order, mut any_order) = (Vec::new(), Vec::new());
    for _ in 0..600 {
        let env = host.recv().await.envelope;
        match ReliabilityMode::from_flags(env.flags) {
            ReliabilityMode::ReliableOrdered => in_order.push(env.msg_id),
            _ => any_order.push(env.msg_id),
        }
    }
    any_order.sort_unstable();
    let expected: Vec<u64> = (1..=300).collect();
    assert_eq!(in_order, expected);
    assert_eq!(any_order, expected);
}

#[tokio::test]
async fn stale_sequenced_message_is_dropped() {
    let mut host = host(QuicConfig::default());
    let mut peer = dial(&host, 16);
    host.accept(&mut peer).await;

    let sequenced = |id| envelope(300, id, ReliabilityMode::UnreliableSequenced, "x");
    peer.tx.send(sequenced(5)).await.unwrap();
    assert_eq!(host.recv().await.envelope.msg_id, 5);
    peer.tx.send(sequenced(4)).await.unwrap();
    peer.tx.send(sequenced(6)).await.unwrap();
    assert_eq!(host.recv().await.envelope.msg_id, 6);
}

#[tokio::test]
async fn messages_sent_right_after_hello_never_overtake_it() {
    let mut host = host(QuicConfig::default());
    for _ in 0..20 {
        let peer = dial(&host, 16);
        peer.tx.send(ordered(routes::HELLO)).await.unwrap();
        for mode in [ReliabilityMode::Reliable, ReliabilityMode::ReliableOrdered] {
            peer.tx.send(envelope(300, 1, mode, "x")).await.unwrap();
        }
        assert_eq!(host.recv().await.envelope.route_id, routes::HELLO);
        assert_eq!(host.recv().await.envelope.route_id, 300);
        assert_eq!(host.recv().await.envelope.route_id, 300);
        peer.task.abort();
        // The aborted client surfaces as exactly one lost session.
        assert!(host.closed().await.1.may_return());
    }
}

#[tokio::test]
async fn wrong_fingerprint_is_rejected() {
    let mut host = host(QuicConfig::default());
    host.fingerprint = QuicIdentity::generate().unwrap().fingerprint();
    let error = dial(&host, 16).result().await.unwrap_err();
    assert!(matches!(error, QuicClientError::FingerprintMismatch));
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn hello_without_reliability_is_rejected() {
    let host = host(QuicConfig::default());
    let peer = dial(&host, 16);
    let mut hello = ordered(routes::HELLO);
    hello.flags = EnvelopeFlags::RELIABLE;
    peer.tx.send(hello).await.unwrap();
    let error = peer.result().await.unwrap_err();
    assert!(matches!(
        error,
        QuicClientError::Quic(QuicError::ReliabilityRequired)
    ));
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn silent_connection_is_closed_at_the_hello_deadline() {
    let host = host(QuicConfig {
        hello_timeout: Duration::from_millis(200),
        ..Default::default()
    });
    let error = dial(&host, 16).result().await.unwrap_err();
    assert!(error.to_string().contains("HELLO"), "{error}");
}

#[tokio::test]
async fn connections_beyond_the_source_rate_limit_are_refused() {
    let mut host = host_with(|server| {
        server.with_session_rate_limit(SessionRateLimitConfig {
            max_new_sessions_per_second: 0,
            burst: 2,
            ..Default::default()
        })
    });
    let mut first = dial(&host, 16);
    host.accept(&mut first).await;
    let mut second = dial(&host, 16);
    host.accept(&mut second).await;

    let error = dial(&host, 16).result().await.unwrap_err();
    assert!(error.to_string().contains("refused"), "{error}");

    // Players who are already connected are not affected.
    let message = envelope(300, 1, ReliabilityMode::ReliableOrdered, "x");
    first.tx.send(message.clone()).await.unwrap();
    assert_eq!(host.recv().await.envelope, message);
}

#[tokio::test]
async fn connection_cap_refuses_extra_clients_until_a_slot_is_free() {
    let mut host = host_with(|server| server.with_max_connections(1));
    let mut first = dial(&host, 16);
    host.accept(&mut first).await;

    let error = dial(&host, 16).result().await.unwrap_err();
    assert!(error.to_string().contains("refused"), "{error}");

    first.tx.send(ordered(routes::DISCONNECT)).await.unwrap();
    first.result().await.unwrap();
    // The server frees the slot shortly after the client is gone.
    let next = timeout(WAIT, async {
        loop {
            let peer = dial(&host, 16);
            peer.tx.send(ordered(routes::HELLO)).await.unwrap();
            loop {
                match timeout(Duration::from_millis(200), host.rx.recv()).await {
                    Ok(Some(TransportEvent::Message(message)))
                        if message.envelope.route_id == routes::HELLO =>
                    {
                        return
                    }
                    Ok(Some(_)) => {} // the first client leaving
                    _ => break,
                }
            }
        }
    })
    .await;
    assert!(next.is_ok(), "the slot was never freed");
}

#[tokio::test]
async fn slow_client_is_dropped_without_stalling_others() {
    let mut host = host(QuicConfig {
        queue_capacity: 32,
        ..Default::default()
    });
    let mut slow = dial(&host, 1);
    let slow_id = host.accept(&mut slow).await;
    let mut healthy = dial(&host, 4096);
    let healthy_id = host.accept(&mut healthy).await;

    // `slow` never reads again; far more than its flow-control window follows.
    let bulk = vec![0; 200_000];
    for id in 1..=200 {
        let env = envelope(300, id, ReliabilityMode::ReliableOrdered, bulk.clone());
        host.send(slow_id, env).await;
        let env = envelope(300, id, ReliabilityMode::ReliableOrdered, "x");
        host.send(healthy_id, env).await;
        assert_eq!(healthy.recv().await.msg_id, id);
    }
    assert_eq!(host.closed().await, (slow_id, CloseReason::Overloaded));
}

/// Sends big messages followed at once by DISCONNECT, and expects all of them to
/// arrive first. `slow` makes the receiver lag behind the closed connection.
async fn check_graceful_close(mode: ReliabilityMode, from_server: bool, slow: bool) {
    const COUNT: u64 = 5;
    let mut host = host(QuicConfig::default());
    let mut peer = dial(&host, if slow { 1 } else { 64 });
    let session = host.accept(&mut peer).await;

    let mut messages: Vec<_> = (1..=COUNT)
        .map(|id| envelope(300, id, mode, vec![id as u8; 200_000]))
        .collect();
    messages.push(ordered(routes::DISCONNECT));
    for message in messages {
        if from_server {
            host.send(session, message).await;
        } else {
            peer.tx.send(message).await.unwrap();
        }
    }

    let mut received = Vec::new();
    loop {
        if slow {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let env = if from_server {
            peer.recv().await
        } else {
            host.recv().await.envelope
        };
        if env.route_id == routes::DISCONNECT {
            break;
        }
        assert_eq!(env.payload.len(), 200_000);
        received.push(env.msg_id);
    }
    received.sort_unstable();
    let expected: Vec<u64> = (1..=COUNT).collect();
    assert_eq!(received, expected, "{mode:?}, from_server={from_server}");
}

#[tokio::test]
async fn graceful_close_delivers_pending_reliable_messages() {
    for mode in [ReliabilityMode::ReliableOrdered, ReliabilityMode::Reliable] {
        for from_server in [true, false] {
            check_graceful_close(mode, from_server, false).await;
        }
        check_graceful_close(mode, true, true).await;
    }
}

// ---- event-loop harness ----

struct Game {
    addr: SocketAddr,
    fingerprint: CertificateFingerprint,
    events: mpsc::Receiver<GameEvent>,
    kick: mpsc::Sender<SessionId>,
}

fn game(guest_resume: bool, quic: QuicConfig) -> Game {
    let Host {
        addr,
        fingerprint,
        rx,
        tx,
    } = host(quic);
    let config = ServerConfig {
        reliability: Some(ReliabilityConfig::default()),
        guest_resume: guest_resume.then(Default::default),
        ..Default::default()
    };
    let mut server = Server::with_full_config(
        rx,
        tx,
        json(),
        json(),
        config,
        None,
        None,
        NoCompressor,
        NoEncryptor,
    );
    let (event_tx, events) = mpsc::channel(1024);
    let (kick, mut kick_rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut snapshot_id = 0;
        loop {
            let event = tokio::select! {
                event = server.tick() => event.unwrap(),
                Some(session) = kick_rx.recv() => {
                    server
                        .disconnect_session(session, DisconnectReason::ServerShutdown, "bye".into())
                        .await
                        .unwrap();
                    None
                }
            };
            let Some(event) = event else { continue };
            if let GameEvent::SnapshotRequired {
                player_id,
                session_id,
            } = event
            {
                snapshot_id += 1;
                let snapshot = ResumeSnapshot {
                    snapshot_id,
                    route_id: TestMsg::ROUTE_ID,
                    schema_hash: TestMsg::SCHEMA_HASH,
                    codec_id: 1,
                    payload: b"{\"seq\":0}".to_vec(),
                };
                server
                    .supply_resume_snapshot(player_id, session_id, snapshot)
                    .await
                    .unwrap();
            }
            if event_tx.send(event).await.is_err() {
                return;
            }
        }
    });
    Game {
        addr,
        fingerprint,
        events,
        kick,
    }
}

impl Game {
    async fn event(&mut self) -> GameEvent {
        timeout(WAIT, self.events.recv()).await.unwrap().unwrap()
    }
}

fn client(rx: mpsc::Receiver<Envelope>, tx: mpsc::Sender<Envelope>) -> Client {
    let config = ClientConfig {
        reliability: Some(ReliabilityConfig::default()),
        ..Default::default()
    };
    Client::with_full_config(
        rx,
        tx,
        json(),
        json(),
        config,
        None,
        NoCompressor,
        NoEncryptor,
        None,
    )
}

#[tokio::test]
async fn either_side_can_disconnect_and_the_server_sees_it_once() {
    for server_side in [false, true] {
        let mut game = game(false, QuicConfig::default());
        let transport = QuicClient::new(game.addr.to_string(), game.fingerprint);
        let (in_tx, in_rx) = mpsc::channel(64);
        let (out_tx, out_rx) = mpsc::channel(64);
        let mut client = client(in_rx, out_tx);
        let handle = client.handle();
        let transport = tokio::spawn(transport.run(in_tx, out_rx));
        client.connect().await.unwrap();
        tokio::spawn(client.run());

        let GameEvent::PlayerConnected(session) = game.event().await else {
            panic!("expected PlayerConnected");
        };
        for seq in 1..=3 {
            handle
                .send_message(
                    json(),
                    &TestMsg { seq },
                    ReliabilityMode::ReliableOrdered,
                    None,
                )
                .unwrap();
            let GameEvent::GameMessage { envelope, .. } = game.event().await else {
                panic!("expected GameMessage");
            };
            assert_eq!(
                json().decode::<TestMsg>(&envelope.payload).unwrap().seq,
                seq
            );
        }

        if server_side {
            game.kick.send(session).await.unwrap();
        } else {
            handle
                .disconnect(DisconnectReason::ClientRequested, "bye".to_string())
                .unwrap();
        }
        assert!(matches!(game.event().await, GameEvent::PlayerDisconnected(id) if id == session));
        timeout(WAIT, transport).await.unwrap().unwrap().unwrap();
        // The transport's own close notification must not produce a second event.
        assert!(timeout(Duration::from_millis(300), game.events.recv())
            .await
            .is_err());
    }
}

#[tokio::test]
async fn reconnect_stops_on_wrong_fingerprint() {
    let game = game(false, QuicConfig::default());
    let wrong = QuicIdentity::generate().unwrap().fingerprint();
    let addr = game.addr.to_string();
    let coordinator = ReconnectingClient::new(ReconnectConfig::default(), move |rx, tx| {
        (client(rx, tx), QuicClient::new(addr.clone(), wrong))
    })
    .unwrap();
    let result = timeout(WAIT, coordinator.run()).await.unwrap();
    assert!(
        matches!(result, Err(ReconnectError::Terminal(_))),
        "{result:?}"
    );
}

/// Forwards UDP packets between one client and the server until cut, so a test
/// can take the network away without either side noticing.
async fn relay(server: SocketAddr) -> (SocketAddr, JoinHandle<()>) {
    let front = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let back = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    back.connect(server).await.unwrap();
    let addr = front.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut a, mut b) = (vec![0; 65_536], vec![0; 65_536]);
        let mut client = None;
        loop {
            tokio::select! {
                Ok((n, from)) = front.recv_from(&mut a) => {
                    client = Some(from);
                    let _ = back.send(&a[..n]).await;
                }
                Ok(n) = back.recv(&mut b) => {
                    if let Some(client) = client {
                        let _ = front.send_to(&b[..n], client).await;
                    }
                }
            }
        }
    });
    (addr, task)
}

#[tokio::test]
async fn guest_keeps_its_player_after_the_network_drops() {
    let short = QuicConfig {
        idle_timeout: Duration::from_millis(500),
        keep_alive_interval: Duration::from_millis(100),
        ..Default::default()
    };
    let mut game = game(true, short.clone());
    let (relay_addr, network) = relay(game.addr).await;

    // First attempt goes through the relay, later ones straight to the server.
    let mut addrs = vec![game.addr.to_string(), relay_addr.to_string()];
    let fingerprint = game.fingerprint;
    let config = ReconnectConfig {
        guest_resume: true,
        ..Default::default()
    };
    let coordinator = ReconnectingClient::new(config, move |rx, tx| {
        let addr = if addrs.len() > 1 {
            addrs.pop().unwrap()
        } else {
            addrs[0].clone()
        };
        let transport = QuicClient::new(addr, fingerprint).with_config(short.clone());
        (client(rx, tx), transport)
    })
    .unwrap();
    let handle = coordinator.handle();
    let mut state = handle.subscribe();
    tokio::spawn(coordinator.run());

    let mut players = Vec::new();
    timeout(Duration::from_secs(20), async {
        while players.len() < 2 {
            state.changed().await.unwrap();
            let current = state.borrow_and_update().clone();
            match current {
                ReconnectState::Synchronizing {
                    generation,
                    snapshot_id,
                    ..
                } => handle.confirm_snapshot(generation, snapshot_id).unwrap(),
                ReconnectState::Ready {
                    player_id, resumed, ..
                } => {
                    assert_eq!(resumed, !players.is_empty());
                    players.push(player_id);
                    network.abort();
                }
                ReconnectState::Failed(error) => panic!("{error}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(players[0], players[1]);

    let mut suspended = false;
    while let Ok(event) = game.events.try_recv() {
        assert!(!matches!(event, GameEvent::GuestEnded(_)));
        suspended |= matches!(event, GameEvent::GuestSuspended(_));
    }
    assert!(suspended);
}
