//! One server, several transports: the host's own client in memory and a player
//! over real UDP.

use kudel_client::transport::{udp::UdpClient, ReliableLink, Transport};
use kudel_client::{Client, ClientConfig, ClientError, ClientExit, ClientHandle};
use kudel_protocol::compression::NoCompressor;
use kudel_protocol::encryption::NoEncryptor;
use kudel_protocol::{
    CloseReason, CodecType, DisconnectReason, Envelope, PeerIdentity, ReliabilityConfig,
    ReliabilityMode, SessionId, TransportCommand, TransportEvent,
};
use kudel_protocol_derive::GameMessage;
use kudel_server::transport::{
    udp::UdpServer, MemoryConnector, MemoryServer, Mux, MuxError, ReliableServerLink,
    ServerTransport,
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
    let config = ServerConfig {
        reliability: Some(ReliabilityConfig::default()),
        ..Default::default()
    };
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
    let (in_tx, in_rx) = mpsc::channel(64);
    let (out_tx, out_rx) = mpsc::channel(64);
    let (game_tx, inbox) = mpsc::channel(64);
    let config = ClientConfig {
        reliability: Some(ReliabilityConfig::default()),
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
        let session_id = SessionId::new_v4();
        let opened = TransportEvent::Opened {
            session_id,
            identity: PeerIdentity::Anonymous,
        };
        events.send(opened).await.unwrap();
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
