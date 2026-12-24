//! One server, several transports: the host's own client in memory and a player
//! over real UDP.

use kudel_client::reconnect::{
    ReconnectConfig, ReconnectError, ReconnectFailure, ReconnectingClient,
};
use kudel_client::transport::{
    udp::UdpClient, websocket::WebSocketClient, ReliableLink, Transport,
};
use kudel_client::{Client, ClientConfig, ClientError, ClientExit, ClientHandle};
use kudel_protocol::compression::NoCompressor;
use kudel_protocol::encryption::NoEncryptor;
use kudel_protocol::messages::{routes, Disconnect};
use kudel_protocol::{
    CloseReason, CodecType, DisconnectReason, Envelope, EnvelopeFlags, PeerIdentity,
    ReliabilityConfig, ReliabilityMode, ReliabilitySupport, SessionEnvelope, SessionId,
    TransportCommand, TransportEvent,
};
use kudel_protocol_derive::GameMessage;
use kudel_server::transport::{
    udp::UdpServer, websocket::WebSocketServer, MemoryConnector, MemoryServer, Mux, MuxError,
    ReliableServerLink, ServerTransport,
};
use kudel_server::{GameEvent, Server, ServerConfig, ServerError};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const KEY: [u8; 32] = [7; 32];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, GameMessage)]
#[route_id = 300]
struct Note(String);

fn json() -> CodecType {
    CodecType::from_id(1).unwrap()
}

struct Host {
    server: Server,
    transport: JoinHandle<Result<(), MuxError>>,
    connector: MemoryConnector,
    udp: SocketAddr,
}

async fn host() -> Host {
    let (local, connector) = MemoryServer::new();
    let (ready, udp) = oneshot::channel();
    let lan = UdpServer::new("127.0.0.1:0".parse().unwrap())
        .with_datagram_encryption(KEY)
        .with_ready(ready);
    let lan = ReliableServerLink::new(ReliabilityConfig::default()).wrap(lan);
    let (events, commands, transport) = Mux::new().with("local", local).with("lan", lan).start();
    Host {
        server: server(events, commands),
        transport,
        connector,
        udp: udp.await.unwrap(),
    }
}

fn server(
    events: mpsc::Receiver<TransportEvent>,
    commands: mpsc::Sender<TransportCommand>,
) -> Server {
    let config = ServerConfig::default();
    Server::with_full_config(
        events,
        commands,
        json(),
        json(),
        config,
        None,
        None,
        NoCompressor,
        NoEncryptor,
    )
}

impl Host {
    async fn event(&mut self) -> GameEvent {
        let wait = async {
            loop {
                if let Some(event) = self.server.tick().await.unwrap() {
                    return event;
                }
            }
        };
        timeout(WAIT, wait).await.expect("no event")
    }

    async fn joined(&mut self) -> SessionId {
        match self.event().await {
            GameEvent::PlayerConnected(id) => id,
            other => panic!("expected a player, got {other:?}"),
        }
    }

    async fn note(&mut self) -> (SessionId, Note) {
        match self.event().await {
            GameEvent::GameMessage {
                session_id,
                envelope,
            } => (session_id, json().decode(&envelope.payload).unwrap()),
            other => panic!("expected a message, got {other:?}"),
        }
    }

    fn udp_transport(&self) -> impl Transport {
        let udp = UdpClient::new(self.udp.to_string()).with_datagram_encryption(KEY);
        ReliableLink::new(udp, ReliabilityConfig::default())
    }
}

struct Player {
    handle: ClientHandle,
    inbox: mpsc::Receiver<Envelope>,
    task: JoinHandle<Result<ClientExit, ClientError>>,
}

async fn player(transport: impl Transport) -> Player {
    player_with(transport, Some(ReliabilityConfig::default())).await
}

async fn player_with(transport: impl Transport, reliability: Option<ReliabilityConfig>) -> Player {
    let (in_tx, in_rx) = mpsc::channel(64);
    let (out_tx, out_rx) = mpsc::channel(64);
    let (game_tx, inbox) = mpsc::channel(64);
    let config = ClientConfig {
        reliability,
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
        Some(game_tx),
    );
    let handle = client.handle();
    client.connect().await.unwrap();
    Player {
        handle,
        inbox,
        task: tokio::spawn(client.run_with(transport, in_tx, out_rx)),
    }
}

impl Player {
    fn say(&self, text: &str) {
        let note = Note(text.into());
        self.handle
            .send_message(json(), &note, ReliabilityMode::ReliableOrdered, None)
            .unwrap();
    }

    async fn hear(&mut self) -> Note {
        let envelope = timeout(WAIT, self.inbox.recv()).await.unwrap().unwrap();
        json().decode(&envelope.payload).unwrap()
    }

    async fn exit(self) -> ClientExit {
        timeout(WAIT, self.task).await.unwrap().unwrap().unwrap()
    }
}

#[tokio::test]
async fn memory_and_udp_players_share_one_server() {
    let mut host = host().await;
    let me = PeerIdentity::verified("steam", "42");
    let mut local = player(host.connector.connect(me.clone()).unwrap()).await;
    let local_id = host.joined().await;
    let mut lan = player(host.udp_transport()).await;
    let lan_id = host.joined().await;
    assert_eq!(host.server.peer_identity(local_id), Some(&me));
    assert_eq!(
        host.server.peer_identity(lan_id),
        Some(&PeerIdentity::Anonymous)
    );

    // Everybody is heard and answers go to the right player.
    for (player, id) in [(&mut local, local_id), (&mut lan, lan_id)] {
        player.say("hello");
        assert_eq!(host.note().await, (id, Note("hello".into())));
        let answer = Note(id.to_string());
        host.server.send_message(id, answer.clone()).await.unwrap();
        // UDP needs the server to keep running only for keepalive, not to deliver.
        assert_eq!(player.hear().await, answer);
    }

    // One player leaves; the other does not notice.
    local
        .handle
        .disconnect(DisconnectReason::ClientRequested, "bye")
        .unwrap();
    assert!(matches!(host.event().await, GameEvent::PlayerDisconnected(id) if id == local_id));
    assert!(matches!(local.exit().await, ClientExit::LocalDisconnect));
    lan.say("still here");
    assert_eq!(host.note().await, (lan_id, Note("still here".into())));

    // The local player can come back.
    let _local = player(host.connector.connect(me).unwrap()).await;
    host.joined().await;
}

#[tokio::test]
async fn last_disconnect_is_delivered_without_sleeping() {
    // Repeated because a lost message would be a race.
    for _ in 0..20 {
        let mut host = host().await;
        let local = player(host.connector.connect(PeerIdentity::Anonymous).unwrap()).await;
        host.joined().await;
        let lan = player(host.udp_transport()).await;
        host.joined().await;

        for id in host.server.get_active_sessions() {
            host.server
                .disconnect_session(id, DisconnectReason::ServerShutdown, "bye".into())
                .await
                .unwrap();
        }
        // Players keep talking while the host quits.
        lan.say("wait");
        drop(host.server);
        timeout(WAIT, host.transport)
            .await
            .expect("the transport must stop on its own")
            .unwrap()
            .unwrap();
        for (name, player) in [("local", local), ("lan", lan)] {
            match player.exit().await {
                ClientExit::ServerDisconnect(d) => {
                    assert_eq!(d.reason, DisconnectReason::ServerShutdown)
                }
                other => panic!("{name}: {other:?}"),
            }
        }
    }
}

/// Opens one connection and then never takes a command.
struct Stuck;

#[async_trait::async_trait]
impl ServerTransport for Stuck {
    type Error = Broken;
    async fn run(
        self,
        events: mpsc::Sender<TransportEvent>,
        _commands: mpsc::Receiver<TransportCommand>,
    ) -> Result<(), Broken> {
        events.send(opened(SessionId::new_v4())).await.unwrap();
        std::future::pending().await
    }
}

fn opened(session_id: SessionId) -> TransportEvent {
    TransportEvent::Opened {
        session_id,
        identity: PeerIdentity::Anonymous,
        reliability: ReliabilitySupport::Off,
    }
}

#[tokio::test]
async fn stuck_transport_does_not_hold_up_the_others() {
    let (local, connector) = MemoryServer::new();
    let (mut events, commands, task) = Mux::new().with("stuck", Stuck).with("local", local).start();
    let stuck = timeout(WAIT, events.recv()).await.unwrap().unwrap();
    let (in_tx, mut in_rx) = mpsc::channel(16);
    let (out_tx, out_rx) = mpsc::channel(16);
    let client = connector.connect(PeerIdentity::Anonymous).unwrap();
    let client = tokio::spawn(client.run(in_tx, out_rx));
    let healthy = timeout(WAIT, events.recv()).await.unwrap().unwrap();

    let message = |session_id| {
        let envelope =
            Envelope::new_simple(1, 1, 0, 300, 1, EnvelopeFlags::empty(), Default::default());
        TransportCommand::Send(SessionEnvelope::new(session_id, envelope))
    };
    // Far more than the stuck transport may keep waiting.
    let flood = async {
        for _ in 0..100_000 {
            commands.send(message(stuck.session_id())).await.unwrap();
        }
        commands.send(message(healthy.session_id())).await.unwrap();
    };
    timeout(WAIT, flood).await.expect("commands are held up");
    let received = timeout(WAIT, in_rx.recv()).await.unwrap().unwrap();
    assert_eq!(received.route_id, 300);
    match timeout(WAIT, events.recv()).await.unwrap().unwrap() {
        TransportEvent::Closed { session_id, reason } => {
            assert_eq!(session_id, stuck.session_id());
            assert_eq!(reason, CloseReason::Overloaded);
        }
        other => panic!("{other:?}"),
    }
    assert!(!client.is_finished());
    drop(out_tx);
    task.abort();
}

/// Panics after opening a connection, and leaves a task that keeps the channel open.
struct Panicking;

#[async_trait::async_trait]
impl ServerTransport for Panicking {
    type Error = Broken;
    async fn run(
        self,
        events: mpsc::Sender<TransportEvent>,
        _commands: mpsc::Receiver<TransportCommand>,
    ) -> Result<(), Broken> {
        events.send(opened(SessionId::new_v4())).await.unwrap();
        tokio::spawn(async move {
            let _events = events;
            std::future::pending::<()>().await
        });
        tokio::task::yield_now().await;
        panic!("oops");
    }
}

#[tokio::test]
async fn panic_of_a_transport_is_a_failure_like_any_other() {
    let (local, _connector) = MemoryServer::new();
    let (report_tx, mut reports) = mpsc::unbounded_channel();
    let (mut events, _commands, _task) = Mux::new()
        .with("steam", Panicking)
        .with("local", local)
        .on_failure(move |name, error| {
            let _ = report_tx.send(format!("{name}: {error}"));
        })
        .start();
    let opened = timeout(WAIT, events.recv()).await.unwrap().unwrap();
    match timeout(WAIT, events.recv()).await.unwrap().unwrap() {
        TransportEvent::Closed { session_id, reason } => {
            assert_eq!(session_id, opened.session_id());
            assert!(matches!(reason, CloseReason::Unavailable(_)), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    let report = timeout(WAIT, reports.recv()).await.unwrap().unwrap();
    assert_eq!(report, "steam: the transport panicked: oops");
}

#[tokio::test]
async fn transports_with_different_reliability_share_one_server() {
    let (ready, address) = oneshot::channel();
    let web = WebSocketServer::new("127.0.0.1:0".parse().unwrap()).with_ready(ready);
    let (ready, udp) = oneshot::channel();
    let lan = UdpServer::new("127.0.0.1:0".parse().unwrap())
        .with_datagram_encryption(KEY)
        .with_ready(ready);
    let lan = ReliableServerLink::new(ReliabilityConfig::default()).wrap(lan);
    let (events, commands, transport) = Mux::new().with("web", web).with("lan", lan).start();
    let mut host = Host {
        server: server(events, commands),
        transport,
        connector: MemoryServer::new().1,
        udp: udp.await.unwrap(),
    };
    let web = WebSocketClient::new(format!("ws://{}", address.await.unwrap()));
    let mut web = player_with(web, None).await;
    let web_id = host.joined().await;
    let mut lan = player(host.udp_transport()).await;
    let lan_id = host.joined().await;
    for (player, id) in [(&mut web, web_id), (&mut lan, lan_id)] {
        for text in ["one", "two"] {
            player.say(text);
            assert_eq!(host.note().await, (id, Note(text.into())));
        }
        host.server
            .send_message(id, Note("hi".into()))
            .await
            .unwrap();
        assert_eq!(player.hear().await, Note("hi".into()));
    }
}

/// Opens one connection, then fails when told to.
struct Fragile(oneshot::Receiver<()>);

#[derive(Debug, thiserror::Error)]
#[error("Steam is not running")]
struct Broken;

#[async_trait::async_trait]
impl ServerTransport for Fragile {
    type Error = Broken;
    async fn run(
        self,
        events: mpsc::Sender<TransportEvent>,
        _commands: mpsc::Receiver<TransportCommand>,
    ) -> Result<(), Broken> {
        events.send(opened(SessionId::new_v4())).await.unwrap();
        let _ = self.0.await;
        Err(Broken)
    }
}

#[tokio::test]
async fn failed_transport_loses_its_sessions_but_not_the_others() {
    let (local, connector) = MemoryServer::new();
    let (fail, failure) = oneshot::channel();
    let (report_tx, mut reports) = mpsc::unbounded_channel();
    let (mut events, commands, _transport) = Mux::new()
        .with("steam", Fragile(failure))
        .with("local", local)
        .on_failure(move |name, error| {
            let _ = report_tx.send(format!("{name}: {error}"));
        })
        .start();

    let opened = timeout(WAIT, events.recv()).await.unwrap().unwrap();
    assert!(matches!(opened, TransportEvent::Opened { .. }));
    fail.send(()).unwrap();
    match timeout(WAIT, events.recv()).await.unwrap().unwrap() {
        TransportEvent::Closed { session_id, reason } => {
            assert_eq!(session_id, opened.session_id());
            assert_eq!(
                reason,
                CloseReason::Unavailable("Steam is not running".into())
            );
        }
        other => panic!("{other:?}"),
    }
    let report = timeout(WAIT, reports.recv()).await.unwrap().unwrap();
    assert_eq!(report, "steam: Steam is not running");

    let mut server = server(events, commands);
    let _player = player(connector.connect(PeerIdentity::Anonymous).unwrap()).await;
    let joined = async {
        while server.tick().await.unwrap().is_none() {}
        assert_eq!(server.client_count(), 1);
    };
    timeout(WAIT, joined).await.unwrap();
}

#[tokio::test]
async fn server_reports_that_no_transport_is_left() {
    let taken = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp = UdpServer::new(taken.local_addr().unwrap()).with_datagram_encryption(KEY);
    let (events, commands, transport) = Mux::new().with("lan", udp).start();
    let mut server = server(events, commands);
    let stopped = async {
        loop {
            if let Err(error) = server.tick().await {
                return error;
            }
        }
    };
    let error = timeout(WAIT, stopped).await.unwrap();
    assert!(matches!(error, ServerError::TransportClosed), "{error}");
    let MuxError::NoTransports(error) = transport.await.unwrap().unwrap_err();
    assert!(error.starts_with("lan: Failed to bind"), "{error}");
}

struct Refusing;

#[async_trait::async_trait]
impl Transport for Refusing {
    type Error = Broken;
    async fn run(
        self,
        _incoming: mpsc::Sender<Envelope>,
        _outgoing: mpsc::Receiver<Envelope>,
    ) -> Result<(), Broken> {
        Err(Broken)
    }
}

#[tokio::test]
async fn client_learns_why_its_transport_failed() {
    let link = ReliableLink::new(Refusing, ReliabilityConfig::default());
    match player(link).await.exit().await {
        ClientExit::TransportClosed(CloseReason::Unavailable(text)) => {
            assert_eq!(text, "Steam is not running");
        }
        other => panic!("{other:?}"),
    }
}

/// Sends a DISCONNECT and closes at once, before anybody could read it.
struct Goodbye;

#[async_trait::async_trait]
impl Transport for Goodbye {
    type Error = Broken;
    async fn run(
        self,
        incoming: mpsc::Sender<Envelope>,
        _outgoing: mpsc::Receiver<Envelope>,
    ) -> Result<(), Broken> {
        let text = Disconnect {
            reason: DisconnectReason::Replaced,
            message: "bye".into(),
        };
        let payload = json().encode(&text).unwrap();
        let envelope = Envelope::new_simple(
            1,
            1,
            0,
            routes::DISCONNECT,
            0,
            EnvelopeFlags::empty(),
            payload,
        );
        incoming.send(envelope).await.unwrap();
        Ok(())
    }
}

#[tokio::test]
async fn reason_sent_right_before_the_end_is_not_lost() {
    for _ in 0..50 {
        let link = ReliableLink::new(Goodbye, ReliabilityConfig::default());
        let exit = player(link).await.exit().await;
        assert!(
            matches!(&exit, ClientExit::ServerDisconnect(d) if d.reason == DisconnectReason::Replaced),
            "{exit:?}"
        );
    }
}

#[tokio::test]
async fn replaced_player_does_not_reconnect() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = attempts.clone();
    let client = ReconnectingClient::new(ReconnectConfig::default(), move |rx, tx| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (Client::new(rx, tx), Goodbye)
    })
    .unwrap();
    let error = timeout(WAIT, client.run()).await.unwrap().unwrap_err();
    assert!(
        matches!(
            &error,
            ReconnectError::Terminal(ReconnectFailure::ServerDisconnect(d))
                if d.reason == DisconnectReason::Replaced
        ),
        "{error:?}"
    );
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
}
