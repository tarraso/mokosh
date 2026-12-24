//! In-memory transport for a player whose server runs in the same process.
//!
//! No port is opened and nothing is encrypted, because messages never leave the
//! process. Otherwise such a player is an ordinary client.

use super::ServerTransport;
use async_trait::async_trait;
pub use kudel_protocol::memory::{MemoryTransport, MemoryTransportError};
use kudel_protocol::{
    CloseReason, Envelope, PeerIdentity, ReliabilitySupport, SessionEnvelope, SessionId,
    TransportCommand, TransportEvent,
};
use std::collections::HashMap;
use std::convert::Infallible;
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::task::JoinSet;

/// Messages queued per direction. A client that lets it fill up is disconnected.
const QUEUE_CAPACITY: usize = 1024;

struct Connection {
    identity: PeerIdentity,
    from_client: mpsc::Receiver<Envelope>,
    to_client: mpsc::Sender<Envelope>,
}

/// Server side of the in-memory transport.
///
/// ```
/// use kudel_server::transport::{MemoryServer, Mux, PeerIdentity};
///
/// let (server, connector) = MemoryServer::new();
/// let transport = Mux::new().with("local", server); // add UDP or others here
/// // The host's own client; run it like any other client transport.
/// let client_transport = connector.connect(PeerIdentity::Anonymous).unwrap();
/// ```
pub struct MemoryServer {
    connections: mpsc::UnboundedReceiver<Connection>,
}

/// Creates client connections to a [`MemoryServer`].
#[derive(Clone)]
pub struct MemoryConnector {
    connections: mpsc::UnboundedSender<Connection>,
}

impl MemoryServer {
    #[allow(clippy::new_without_default)]
    pub fn new() -> (Self, MemoryConnector) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self { connections: rx },
            MemoryConnector { connections: tx },
        )
    }
}

impl MemoryConnector {
    /// Opens a connection. The caller says who the player is, since this is the
    /// game's own process.
    pub fn connect(&self, identity: PeerIdentity) -> Result<MemoryTransport, MemoryTransportError> {
        let (to_server, from_client) = mpsc::channel(QUEUE_CAPACITY);
        let (to_client, from_server) = mpsc::channel(QUEUE_CAPACITY);
        self.connections
            .send(Connection {
                identity,
                from_client,
                to_client,
            })
            .map_err(|_| MemoryTransportError::ChannelClosed)?;
        Ok(MemoryTransport::new(to_server, from_server))
    }
}

#[async_trait]
impl ServerTransport for MemoryServer {
    type Error = Infallible;

    async fn run(
        mut self,
        events: mpsc::Sender<TransportEvent>,
        mut commands: mpsc::Receiver<TransportCommand>,
    ) -> Result<(), Infallible> {
        let mut clients: HashMap<SessionId, mpsc::Sender<Envelope>> = HashMap::new();
        // Dropping the set ends every connection together with this future.
        let mut readers: JoinSet<Option<SessionId>> = JoinSet::new();
        loop {
            tokio::select! {
                Some(connection) = self.connections.recv() => {
                    let session_id = SessionId::new_v4();
                    clients.insert(session_id, connection.to_client);
                    readers.spawn(read(
                        session_id,
                        connection.identity,
                        connection.from_client,
                        events.clone(),
                    ));
                }
                Some(finished) = readers.join_next() => {
                    if let Ok(Some(session_id)) = finished {
                        clients.remove(&session_id);
                    }
                }
                command = commands.recv() => match command {
                    None => return Ok(()),
                    Some(TransportCommand::Close(session_id)) => {
                        clients.remove(&session_id);
                    }
                    Some(TransportCommand::Send(message)) => {
                        let Some(client) = clients.get(&message.session_id) else {
                            continue;
                        };
                        match client.try_send(message.envelope) {
                            // Unreliable messages may be lost by definition.
                            Err(TrySendError::Full(envelope)) if envelope.is_reliable() => {
                                tracing::info!(session = %message.session_id, "Local client is too slow");
                                clients.remove(&message.session_id);
                                let events = events.clone();
                                // Not awaited here: the server may be waiting for us.
                                readers.spawn(async move {
                                    let _ = events
                                        .send(TransportEvent::Closed {
                                            session_id: message.session_id,
                                            reason: CloseReason::Overloaded,
                                        })
                                        .await;
                                    None
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

/// Forwards one client's messages. Returns its session once it is gone, or `None`
/// if the server is: its last messages must still reach the client.
async fn read(
    session_id: SessionId,
    identity: PeerIdentity,
    mut from_client: mpsc::Receiver<Envelope>,
    events: mpsc::Sender<TransportEvent>,
) -> Option<SessionId> {
    let opened = TransportEvent::Opened {
        session_id,
        identity,
        reliability: ReliabilitySupport::ClientChoice,
    };
    if events.send(opened).await.is_err() {
        return None;
    }
    while let Some(envelope) = from_client.recv().await {
        let message = SessionEnvelope {
            session_id,
            envelope,
            protected: true,
        };
        if events.send(TransportEvent::Message(message)).await.is_err() {
            return None;
        }
    }
    let _ = events
        .send(TransportEvent::Closed {
            session_id,
            reason: CloseReason::PeerLeft,
        })
        .await;
    Some(session_id)
}
