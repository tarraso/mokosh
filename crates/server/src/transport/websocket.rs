//! WebSocket server transport.

use super::admission::{SessionAdmissionLimiter, SessionRateLimitConfig};
use super::ServerTransport;
use async_trait::async_trait;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use kudel_protocol::messages::routes;
use kudel_protocol::{
    CloseReason, Envelope, PeerIdentity, ReliabilitySupport, SessionEnvelope, SessionId,
    TransportCommand, TransportEvent,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};
use tokio_tungstenite::{accept_async_with_config, WebSocketStream};

/// How long the final messages may take to reach the client.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// Limits that keep a single client from exhausting the server.
#[derive(Debug, Clone)]
pub struct WebSocketServerConfig {
    /// Time a connection has to finish the WebSocket handshake, and then the
    /// same time again to send HELLO.
    pub handshake_timeout: Duration,

    /// Largest accepted message.
    pub max_message_size: usize,

    /// Messages queued per client before it is considered too slow and
    /// disconnected.
    pub queue_capacity: usize,

    /// Open connections, including those that have not sent HELLO yet.
    pub max_connections: usize,

    /// Limit on new connections per source address. Off by default, because
    /// behind a reverse proxy all clients share the proxy's address. Enable it
    /// when clients connect directly.
    pub session_rate_limit: Option<SessionRateLimitConfig>,
}

impl Default for WebSocketServerConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: Duration::from_secs(5),
            max_message_size: 1024 * 1024,
            queue_capacity: 1024,
            max_connections: 1024,
            session_rate_limit: None,
        }
    }
}

/// WebSocket server that accepts connections and bridges them to envelope channels
pub struct WebSocketServer {
    addr: SocketAddr,
    config: WebSocketServerConfig,
    ready: Option<oneshot::Sender<SocketAddr>>,
}

/// Routing entry of a live connection.
struct Client {
    outgoing: mpsc::Sender<Envelope>,
    /// Tells the connection task to give up on a client that cannot keep up.
    overloaded: Arc<Notify>,
}

impl WebSocketServer {
    /// Creates a new WebSocket server bound to the given address
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            config: WebSocketServerConfig::default(),
            ready: None,
        }
    }

    /// Reports the actual address once the server accepts connections. If it
    /// cannot start, the sender is dropped.
    pub fn with_ready(mut self, ready: oneshot::Sender<SocketAddr>) -> Self {
        self.ready = Some(ready);
        self
    }

    /// Overrides the connection limits.
    pub fn with_config(mut self, config: WebSocketServerConfig) -> Self {
        self.config = config;
        self
    }
}

#[async_trait]
impl ServerTransport for WebSocketServer {
    type Error = WebSocketServerError;

    /// Runs the WebSocket server with multi-client session routing
    ///
    /// Each connection is assigned a unique session ID, and incoming/outgoing
    /// messages are tagged with it. Runs until the event loop drops its outgoing
    /// channel. Dropping the future closes every connection.
    async fn run(
        self,
        incoming_tx: mpsc::Sender<TransportEvent>,
        mut outgoing_rx: mpsc::Receiver<TransportCommand>,
    ) -> Result<(), WebSocketServerError> {
        let listener = TcpListener::bind(self.addr)
            .await
            .map_err(|e| WebSocketServerError::BindError(e.to_string()))?;

        tracing::info!(addr = %self.addr, "WebSocket server listening");

        // Signal that server is ready to accept connections
        if let Some(tx) = self.ready {
            let _ = tx.send(listener.local_addr().unwrap_or(self.addr));
        }

        let config = Arc::new(self.config);
        let mut admission = config
            .session_rate_limit
            .clone()
            .map(|limit| SessionAdmissionLimiter::new(limit, Instant::now()));
        let mut clients: HashMap<SessionId, Client> = HashMap::new();
        let mut tasks: JoinSet<SessionId> = JoinSet::new();

        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, peer) = match accepted {
                        Ok(accepted) => accepted,
                        Err(e) => {
                            tracing::error!(error = %e, "Failed to accept connection");
                            continue;
                        }
                    };
                    if tasks.len() >= config.max_connections
                        || admission
                            .as_mut()
                            .is_some_and(|limit| !limit.try_acquire(peer.ip(), Instant::now()))
                    {
                        tracing::debug!(%peer, "Refusing connection: limit reached");
                        continue;
                    }

                    let session_id = SessionId::new_v4();
                    let (outgoing, client_rx) = mpsc::channel(config.queue_capacity.max(1));
                    let overloaded = Arc::new(Notify::new());
                    clients.insert(session_id, Client { outgoing, overloaded: overloaded.clone() });
                    let (config, incoming_tx) = (config.clone(), incoming_tx.clone());
                    tasks.spawn(async move {
                        serve(stream, peer, session_id, &config, incoming_tx, client_rx, overloaded)
                            .await;
                        session_id
                    });
                }

                Some(finished) = tasks.join_next() => {
                    if let Ok(session_id) = finished {
                        clients.remove(&session_id);
                    }
                }

                message = outgoing_rx.recv() => {
                    let SessionEnvelope { session_id, envelope, .. } = match message {
                        None => break,
                        Some(TransportCommand::Send(message)) => message,
                        Some(TransportCommand::Close(session_id)) => {
                            // The connection sends what is queued, then ends.
                            clients.remove(&session_id);
                            continue;
                        }
                    };
                    let Some(client) = clients.get(&session_id) else {
                        tracing::debug!(session = %session_id, "Cannot route envelope: not connected");
                        continue;
                    };
                    // Never wait here: one slow client must not stall the others.
                    if client.outgoing.try_send(envelope).is_err() {
                        client.overloaded.notify_one();
                        clients.remove(&session_id);
                    }
                }
            }
        }

        // The event loop is gone: let queued messages reach the clients.
        clients.clear();
        let _ = tokio::time::timeout(CLOSE_GRACE, async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        Ok(())
    }
}

/// Runs one connection and reports its end to the event loop.
async fn serve(
    stream: TcpStream,
    peer: SocketAddr,
    session_id: SessionId,
    config: &WebSocketServerConfig,
    incoming_tx: mpsc::Sender<TransportEvent>,
    outgoing_rx: mpsc::Receiver<Envelope>,
    overloaded: Arc<Notify>,
) {
    let limits = WebSocketConfig {
        max_message_size: Some(config.max_message_size),
        max_frame_size: Some(config.max_message_size),
        ..Default::default()
    };
    let handshake = accept_async_with_config(stream, Some(limits));
    let ws = match tokio::time::timeout(config.handshake_timeout, handshake).await {
        Ok(Ok(ws)) => ws,
        Ok(Err(error)) => {
            tracing::debug!(%peer, %error, "WebSocket handshake failed");
            return;
        }
        Err(_) => {
            tracing::debug!(%peer, "WebSocket handshake timed out");
            return;
        }
    };
    tracing::info!(%peer, session = %session_id, "WebSocket connection established");

    let opened = TransportEvent::Opened {
        session_id,
        identity: PeerIdentity::Anonymous,
        reliability: ReliabilitySupport::Off,
    };
    if incoming_tx.send(opened).await.is_err() {
        return;
    }

    let hello_deadline = tokio::time::Instant::now() + config.handshake_timeout;
    let reason = tokio::select! {
        () = bridge(ws, peer, session_id, hello_deadline, &incoming_tx, outgoing_rx) => {
            CloseReason::PeerLeft
        }
        () = overloaded.notified() => {
            tracing::info!(%peer, session = %session_id, "Disconnecting client: too slow");
            CloseReason::Overloaded
        }
    };

    let _ = incoming_tx
        .send(TransportEvent::Closed { session_id, reason })
        .await;
    tracing::info!(%peer, session = %session_id, "Client connection closed");
}

/// Forwards messages both ways until either side closes the connection.
async fn bridge(
    ws: WebSocketStream<TcpStream>,
    peer: SocketAddr,
    session_id: SessionId,
    hello_deadline: tokio::time::Instant,
    incoming_tx: &mpsc::Sender<TransportEvent>,
    mut outgoing_rx: mpsc::Receiver<Envelope>,
) {
    let (mut ws_sender, mut ws_receiver) = ws.split();
    let mut greeted = false;
    // Once the server is gone, only its last messages are left to send.
    let mut server_gone = false;

    loop {
        tokio::select! {
            msg = ws_receiver.next(), if !server_gone => match msg {
                Some(Ok(Message::Binary(data))) => match Envelope::from_bytes(Bytes::from(data)) {
                    Ok(envelope) => {
                        greeted |= envelope.route_id == routes::HELLO;
                        let message = SessionEnvelope::new(session_id, envelope);
                        if incoming_tx.send(TransportEvent::Message(message)).await.is_err() {
                            server_gone = true;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%peer, %error, "Failed to parse envelope");
                    }
                },
                Some(Ok(Message::Close(_))) | None => return,
                Some(Ok(_)) => {} // text messages and other types
                Some(Err(error)) => {
                    tracing::debug!(%peer, %error, "WebSocket error");
                    return;
                }
            },

            envelope = outgoing_rx.recv() => {
                let Some(envelope) = envelope else { return };
                let bytes = envelope.to_bytes();
                if let Err(error) = ws_sender.send(Message::Binary(bytes.to_vec())).await {
                    tracing::debug!(%peer, %error, "Failed to send to client");
                    return;
                }
            }

            // Until HELLO the event loop has no session and would never notice
            // that this connection is idle.
            () = tokio::time::sleep_until(hello_deadline), if !greeted => {
                tracing::debug!(%peer, "Client did not send HELLO in time");
                return;
            }
        }
    }
}

/// WebSocket server errors
#[derive(Debug, thiserror::Error)]
pub enum WebSocketServerError {
    #[error("Failed to bind to address: {0}")]
    BindError(String),

    #[error("WebSocket error: {0}")]
    WebSocketError(String),

    #[error("Channel error: {0}")]
    ChannelError(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{CommandTx, EventRx};
    use bytes::Bytes;
    use kudel_protocol::EnvelopeFlags;
    use tokio_tungstenite::connect_async;

    #[tokio::test]
    async fn test_server_accepts_connection() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (incoming_tx, _incoming_rx) = mpsc::channel(10);
        let (_outgoing_tx, outgoing_rx) = mpsc::channel(10);

        let _server = WebSocketServer::new(addr);
        let actual_addr = addr;

        let server_handle = tokio::spawn(async move {
            let listener = TcpListener::bind(actual_addr).await.unwrap();
            let bound_addr = listener.local_addr().unwrap();
            drop(listener);

            let server = WebSocketServer::new(bound_addr);
            let _ = server.run(incoming_tx, outgoing_rx).await;
        });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_receives_envelope() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (incoming_tx, incoming_rx) = mpsc::channel(10);
        let mut incoming_rx = EventRx(incoming_rx);
        let (_outgoing_tx, outgoing_rx) = mpsc::channel(10);

        let listener = TcpListener::bind(addr).await.unwrap();
        let bound_addr = listener.local_addr().unwrap();
        drop(listener);

        let server = WebSocketServer::new(bound_addr);

        let server_handle = tokio::spawn(async move {
            let _ = server.run(incoming_tx, outgoing_rx).await;
        });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!("ws://{}", bound_addr);
        let (mut ws_stream, _) = connect_async(&url).await.unwrap();

        use futures::SinkExt;
        let test_envelope = Envelope::new_simple(
            1,
            1,
            0,
            100,
            1,
            EnvelopeFlags::RELIABLE,
            Bytes::from_static(b"test"),
        );

        let bytes = test_envelope.to_bytes();
        ws_stream
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                bytes.to_vec(),
            ))
            .await
            .unwrap();

        let session_envelope =
            tokio::time::timeout(tokio::time::Duration::from_secs(1), incoming_rx.recv())
                .await
                .unwrap()
                .unwrap();

        // Verify session ID is present
        assert!(!session_envelope.session_id.is_nil());

        // Verify envelope contents
        let received = session_envelope.envelope;
        assert_eq!(received.route_id, test_envelope.route_id);
        assert_eq!(received.msg_id, test_envelope.msg_id);
        assert_eq!(received.payload, test_envelope.payload);

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_handles_multiple_messages() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (incoming_tx, incoming_rx) = mpsc::channel(10);
        let mut incoming_rx = EventRx(incoming_rx);
        let (_outgoing_tx, outgoing_rx) = mpsc::channel(10);

        let listener = TcpListener::bind(addr).await.unwrap();
        let bound_addr = listener.local_addr().unwrap();
        drop(listener);

        let server = WebSocketServer::new(bound_addr);

        let server_handle = tokio::spawn(async move {
            let _ = server.run(incoming_tx, outgoing_rx).await;
        });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!("ws://{}", bound_addr);
        let (mut ws_stream, _) = connect_async(&url).await.unwrap();

        use futures::SinkExt;

        for i in 1u64..=5 {
            let envelope = Envelope::new_simple(
                1,
                1,
                0,
                (100 + i) as u16,
                i,
                EnvelopeFlags::RELIABLE,
                Bytes::from(format!("message {}", i)),
            );

            let bytes = envelope.to_bytes();
            ws_stream
                .send(tokio_tungstenite::tungstenite::Message::Binary(
                    bytes.to_vec(),
                ))
                .await
                .unwrap();
        }

        for i in 1u64..=5 {
            let session_envelope =
                tokio::time::timeout(tokio::time::Duration::from_secs(1), incoming_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();

            let received = session_envelope.envelope;
            assert_eq!(received.msg_id, i);
            assert_eq!(received.route_id, (100 + i) as u16);
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_server_handles_invalid_envelope() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (incoming_tx, incoming_rx) = mpsc::channel(10);
        let mut incoming_rx = EventRx(incoming_rx);
        let (_outgoing_tx, outgoing_rx) = mpsc::channel(10);

        let listener = TcpListener::bind(addr).await.unwrap();
        let bound_addr = listener.local_addr().unwrap();
        drop(listener);

        let server = WebSocketServer::new(bound_addr);

        let server_handle = tokio::spawn(async move {
            let _ = server.run(incoming_tx, outgoing_rx).await;
        });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!("ws://{}", bound_addr);
        let (mut ws_stream, _) = connect_async(&url).await.unwrap();

        use futures::SinkExt;

        ws_stream
            .send(tokio_tungstenite::tungstenite::Message::Binary(vec![
                1, 2, 3, 4, 5,
            ]))
            .await
            .unwrap();

        let valid_envelope = Envelope::new_simple(
            1,
            1,
            0,
            100,
            1,
            EnvelopeFlags::RELIABLE,
            Bytes::from_static(b"valid"),
        );

        let bytes = valid_envelope.to_bytes();
        ws_stream
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                bytes.to_vec(),
            ))
            .await
            .unwrap();

        let session_envelope =
            tokio::time::timeout(tokio::time::Duration::from_secs(1), incoming_rx.recv())
                .await
                .unwrap()
                .unwrap();

        let received = session_envelope.envelope;
        assert_eq!(received.route_id, valid_envelope.route_id);

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_multiple_clients_connect() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (incoming_tx, incoming_rx) = mpsc::channel(10);
        let mut incoming_rx = EventRx(incoming_rx);
        let (_outgoing_tx, outgoing_rx) = mpsc::channel(10);

        let listener = TcpListener::bind(addr).await.unwrap();
        let bound_addr = listener.local_addr().unwrap();
        drop(listener);

        let server = WebSocketServer::new(bound_addr);

        let server_handle = tokio::spawn(async move {
            let _ = server.run(incoming_tx, outgoing_rx).await;
        });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!("ws://{}", bound_addr);

        // Connect two clients
        let (mut ws_stream1, _) = connect_async(&url).await.unwrap();
        let (mut ws_stream2, _) = connect_async(&url).await.unwrap();

        use futures::SinkExt;

        // Send messages from both clients
        let envelope1 = Envelope::new_simple(
            1,
            1,
            0,
            100,
            1,
            EnvelopeFlags::RELIABLE,
            Bytes::from_static(b"client1"),
        );

        let envelope2 = Envelope::new_simple(
            1,
            1,
            0,
            100,
            2,
            EnvelopeFlags::RELIABLE,
            Bytes::from_static(b"client2"),
        );

        ws_stream1
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                envelope1.to_bytes().to_vec(),
            ))
            .await
            .unwrap();

        ws_stream2
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                envelope2.to_bytes().to_vec(),
            ))
            .await
            .unwrap();

        // Receive both messages
        let session_envelope1 =
            tokio::time::timeout(tokio::time::Duration::from_secs(1), incoming_rx.recv())
                .await
                .unwrap()
                .unwrap();

        let session_envelope2 =
            tokio::time::timeout(tokio::time::Duration::from_secs(1), incoming_rx.recv())
                .await
                .unwrap()
                .unwrap();

        // Verify different session IDs
        assert_ne!(session_envelope1.session_id, session_envelope2.session_id);

        // Verify payloads
        let recv1 = session_envelope1.envelope;
        let recv2 = session_envelope2.envelope;

        assert!(
            (recv1.payload == Bytes::from_static(b"client1")
                && recv2.payload == Bytes::from_static(b"client2"))
                || (recv1.payload == Bytes::from_static(b"client2")
                    && recv2.payload == Bytes::from_static(b"client1"))
        );

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_message_routing_to_correct_client() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (incoming_tx, incoming_rx) = mpsc::channel(10);
        let mut incoming_rx = EventRx(incoming_rx);
        let (outgoing_tx, outgoing_rx) = mpsc::channel(10);
        let outgoing_tx = CommandTx(outgoing_tx);

        let listener = TcpListener::bind(addr).await.unwrap();
        let bound_addr = listener.local_addr().unwrap();
        drop(listener);

        let server = WebSocketServer::new(bound_addr);

        let server_handle = tokio::spawn(async move {
            let _ = server.run(incoming_tx, outgoing_rx).await;
        });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!("ws://{}", bound_addr);

        // Connect two clients
        let (mut ws_stream1, _) = connect_async(&url).await.unwrap();
        let (_ws_stream2, _) = connect_async(&url).await.unwrap();

        use futures::SinkExt;

        // Send a message from client1 to get its session ID
        let test_envelope = Envelope::new_simple(
            1,
            1,
            0,
            100,
            1,
            EnvelopeFlags::RELIABLE,
            Bytes::from_static(b"test"),
        );

        ws_stream1
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                test_envelope.to_bytes().to_vec(),
            ))
            .await
            .unwrap();

        // Get the session envelope
        let session_envelope =
            tokio::time::timeout(tokio::time::Duration::from_secs(1), incoming_rx.recv())
                .await
                .unwrap()
                .unwrap();

        let client1_session = session_envelope.session_id;

        // Send a response specifically to client1
        let response_envelope = Envelope::new_simple(
            1,
            1,
            0,
            200,
            2,
            EnvelopeFlags::RELIABLE,
            Bytes::from_static(b"response"),
        );

        let response_session_envelope = SessionEnvelope::new(client1_session, response_envelope);
        outgoing_tx.send(response_session_envelope).await.unwrap();

        // Client1 should receive the response
        let received_msg =
            tokio::time::timeout(tokio::time::Duration::from_secs(1), ws_stream1.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();

        if let Message::Binary(data) = received_msg {
            let received_envelope = Envelope::from_bytes(Bytes::from(data)).unwrap();
            assert_eq!(received_envelope.route_id, 200);
            assert_eq!(received_envelope.payload, Bytes::from_static(b"response"));
        } else {
            panic!("Expected binary message");
        }

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_client_disconnect_cleanup() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (incoming_tx, _incoming_rx) = mpsc::channel(10);
        let (outgoing_tx, outgoing_rx) = mpsc::channel(10);
        let outgoing_tx = CommandTx(outgoing_tx);

        let listener = TcpListener::bind(addr).await.unwrap();
        let bound_addr = listener.local_addr().unwrap();
        drop(listener);

        let server = WebSocketServer::new(bound_addr);

        let server_handle = tokio::spawn(async move {
            let _ = server.run(incoming_tx, outgoing_rx).await;
        });

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let url = format!("ws://{}", bound_addr);

        // Connect a client
        let (ws_stream, _) = connect_async(&url).await.unwrap();

        // Disconnect immediately
        drop(ws_stream);

        // Wait for cleanup
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        // Try to send a message to a non-existent session (should log error but not crash)
        let fake_session = SessionId::new_v4();
        let test_envelope = Envelope::new_simple(
            1,
            1,
            0,
            100,
            1,
            EnvelopeFlags::RELIABLE,
            Bytes::from_static(b"test"),
        );
        let session_envelope = SessionEnvelope::new(fake_session, test_envelope);

        // This should not panic, just log an error
        let _ = outgoing_tx.send(session_envelope).await;

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        server_handle.abort();
    }

    // ---- limits ----

    type Ws = WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

    struct Host {
        url: String,
        incoming: EventRx,
        outgoing: CommandTx,
    }

    async fn host(config: WebSocketServerConfig) -> Host {
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);
        let (incoming_tx, incoming) = mpsc::channel(1024);
        let (outgoing, outgoing_rx) = mpsc::channel(1024);
        let (ready_tx, ready) = tokio::sync::oneshot::channel();
        let server = WebSocketServer::new(addr).with_config(config);
        tokio::spawn(server.with_ready(ready_tx).run(incoming_tx, outgoing_rx));
        ready.await.unwrap();
        Host {
            url: format!("ws://{addr}"),
            incoming: EventRx(incoming),
            outgoing: CommandTx(outgoing),
        }
    }

    fn message(route: u16, payload: Vec<u8>) -> Envelope {
        Envelope::new_simple(1, 1, 0, route, 1, EnvelopeFlags::RELIABLE, payload.into())
    }

    impl Host {
        async fn recv(&mut self) -> SessionEnvelope {
            tokio::time::timeout(Duration::from_secs(5), self.incoming.recv())
                .await
                .unwrap()
                .unwrap()
        }

        /// Waits until the transport reports the end of a connection.
        async fn lost(&mut self) -> (SessionId, CloseReason) {
            let wait = async {
                loop {
                    if let TransportEvent::Closed { session_id, reason } =
                        self.incoming.0.recv().await.unwrap()
                    {
                        return (session_id, reason);
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .unwrap()
        }

        async fn join(&mut self) -> (Ws, SessionId) {
            let (mut ws, _) = connect_async(&self.url).await.unwrap();
            let hello = message(routes::HELLO, vec![]).to_bytes().to_vec();
            ws.send(Message::Binary(hello)).await.unwrap();
            let received = self.recv().await;
            assert_eq!(received.envelope.route_id, routes::HELLO);
            (ws, received.session_id)
        }

        async fn send(&self, session: SessionId, envelope: Envelope) {
            let message = SessionEnvelope::new(session, envelope);
            self.outgoing.send(message).await.unwrap();
        }
    }

    /// Waits until the server closes `ws`.
    async fn closed(mut ws: Ws) {
        let wait = async { while let Some(Ok(_)) = ws.next().await {} };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("connection stayed open");
    }

    #[tokio::test]
    async fn slow_client_is_dropped_without_stalling_others() {
        let mut host = host(WebSocketServerConfig {
            queue_capacity: 16,
            ..Default::default()
        })
        .await;
        let (_slow, slow_id) = host.join().await; // never reads its socket
        let (mut healthy, healthy_id) = host.join().await;

        for _ in 0..200 {
            host.send(slow_id, message(100, vec![0; 200_000])).await;
            host.send(healthy_id, message(100, vec![1])).await;
            tokio::time::timeout(Duration::from_secs(5), healthy.next())
                .await
                .expect("healthy client is stalled")
                .unwrap()
                .unwrap();
        }
        // New players can still join.
        assert_eq!(host.lost().await, (slow_id, CloseReason::Overloaded));
        host.join().await;
    }

    #[tokio::test]
    async fn silent_connections_are_closed() {
        let host = host(WebSocketServerConfig {
            handshake_timeout: Duration::from_millis(200),
            ..Default::default()
        })
        .await;
        // Stuck before the WebSocket handshake.
        let address = host.url.trim_start_matches("ws://").to_string();
        let mut tcp = TcpStream::connect(address).await.unwrap();
        let mut buf = [0; 1];
        let read = tokio::io::AsyncReadExt::read(&mut tcp, &mut buf);
        let read = tokio::time::timeout(Duration::from_secs(5), read).await;
        assert!(matches!(read.unwrap(), Ok(0) | Err(_)));

        // Stuck after it, even while sending something other than HELLO.
        let (mut ws, _) = connect_async(&host.url).await.unwrap();
        let other = message(100, vec![]).to_bytes().to_vec();
        ws.send(Message::Binary(other)).await.unwrap();
        closed(ws).await;
    }

    #[tokio::test]
    async fn greeted_client_may_stay_silent() {
        let mut host = host(WebSocketServerConfig {
            handshake_timeout: Duration::from_millis(100),
            ..Default::default()
        })
        .await;
        let (mut ws, session) = host.join().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        host.send(session, message(100, vec![1])).await;
        assert!(matches!(ws.next().await, Some(Ok(Message::Binary(_)))));
    }

    #[tokio::test]
    async fn oversized_message_closes_the_connection() {
        let mut host = host(WebSocketServerConfig {
            max_message_size: 1000,
            ..Default::default()
        })
        .await;
        let (mut ws, session) = host.join().await;
        let _ = ws.send(Message::Binary(vec![0; 2000])).await;
        closed(ws).await;
        assert_eq!(host.lost().await.0, session);
    }

    #[tokio::test]
    async fn connection_limits_refuse_extra_clients() {
        let capped = WebSocketServerConfig {
            max_connections: 1,
            ..Default::default()
        };
        let throttled = WebSocketServerConfig {
            session_rate_limit: Some(SessionRateLimitConfig {
                max_new_sessions_per_second: 0,
                burst: 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        for config in [capped, throttled] {
            let mut host = host(config).await;
            let (mut first, session) = host.join().await;
            assert!(connect_async(&host.url).await.is_err());
            host.send(session, message(100, vec![1])).await;
            assert!(matches!(first.next().await, Some(Ok(Message::Binary(_)))));
        }
    }
}
