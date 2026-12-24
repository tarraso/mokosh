//! QUIC server transport. See [`mokosh_protocol::quic`] for the delivery mapping
//! and trust model.
//!
//! One connection is one session. A connection is identified by QUIC connection
//! ids rather than by address, so a client that changes networks keeps it.

use super::admission::{SessionAdmissionLimiter, SessionRateLimitConfig};
use mokosh_protocol::messages::{routes, Disconnect, DisconnectReason};
use mokosh_protocol::quic::{
    drive, server_config, CertificateFingerprint, QuicConfig, QuicError, QuicIdentity, QuicSide,
    MAX_CLOSE_TIME,
};
use mokosh_protocol::{
    Envelope, EnvelopeFlags, SessionEnvelope, SessionId, CURRENT_PROTOCOL_VERSION,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinSet;

/// QUIC server that accepts connections and bridges them to envelope channels.
///
/// Do not add a `ReliableServerLink`: QUIC provides every delivery mode itself.
/// Set `reliability: Some(..)` in `ServerConfig` (and in the clients' config).
pub struct QuicServer {
    endpoint: quinn::Endpoint,
    identity: QuicIdentity,
    config: QuicConfig,
    session_rate_limit: SessionRateLimitConfig,
    max_connections: usize,
}

/// Routing entry of a live connection.
struct Client {
    outgoing: mpsc::Sender<Envelope>,
    /// Tells the connection task to give up on a client that cannot keep up.
    overloaded: Arc<Notify>,
}

impl QuicServer {
    /// Binds the socket. Must be called within a tokio runtime. Port 0 picks a
    /// free port; see [`local_addr`](Self::local_addr).
    pub fn bind(addr: SocketAddr, identity: QuicIdentity) -> Result<Self, QuicServerError> {
        let config = QuicConfig::default();
        let endpoint = quinn::Endpoint::server(server_config(&identity, &config)?, addr)
            .map_err(|e| QuicServerError::BindError(e.to_string()))?;
        Ok(Self {
            endpoint,
            identity,
            config,
            session_rate_limit: SessionRateLimitConfig::default(),
            max_connections: 1024,
        })
    }

    pub fn with_config(mut self, config: QuicConfig) -> Result<Self, QuicServerError> {
        self.endpoint
            .set_server_config(Some(server_config(&self.identity, &config)?));
        self.config = config;
        Ok(self)
    }

    /// Overrides the per-source admission limit for new connections.
    pub fn with_session_rate_limit(mut self, config: SessionRateLimitConfig) -> Self {
        self.session_rate_limit = config;
        self
    }

    /// Caps open connections, including those that have not sent HELLO yet.
    pub fn with_max_connections(mut self, max: usize) -> Self {
        self.max_connections = max;
        self
    }

    pub fn local_addr(&self) -> Result<SocketAddr, QuicServerError> {
        self.endpoint
            .local_addr()
            .map_err(|e| QuicServerError::BindError(e.to_string()))
    }

    /// The value clients need in order to connect.
    pub fn fingerprint(&self) -> CertificateFingerprint {
        self.identity.fingerprint()
    }

    /// Runs until the event loop drops its outgoing channel.
    pub async fn run(
        self,
        incoming_tx: mpsc::Sender<SessionEnvelope>,
        mut outgoing_rx: mpsc::Receiver<SessionEnvelope>,
    ) -> Result<(), QuicServerError> {
        tracing::info!(addr = ?self.endpoint.local_addr(), "QUIC server listening");
        let config = Arc::new(self.config);
        let mut admission = SessionAdmissionLimiter::new(self.session_rate_limit, Instant::now());
        let mut clients: HashMap<SessionId, Client> = HashMap::new();
        // Dropping the set aborts every connection together with this future.
        let mut tasks: JoinSet<SessionId> = JoinSet::new();

        loop {
            tokio::select! {
                incoming = self.endpoint.accept() => {
                    let Some(incoming) = incoming else { return Ok(()) };
                    if !incoming.remote_address_validated() {
                        // Prove the return path before spending a token or a TLS handshake.
                        let _ = incoming.retry();
                        continue;
                    }
                    let peer = incoming.remote_address();
                    if tasks.len() >= self.max_connections
                        || !admission.try_acquire(peer.ip(), Instant::now())
                    {
                        tracing::debug!(%peer, "Refusing QUIC connection: limit reached");
                        incoming.refuse();
                        continue;
                    }
                    let session_id = SessionId::new_v4();
                    let (outgoing, client_rx) = mpsc::channel(config.queue_capacity);
                    let overloaded = Arc::new(Notify::new());
                    clients.insert(session_id, Client { outgoing, overloaded: overloaded.clone() });
                    let (config, incoming_tx) = (config.clone(), incoming_tx.clone());
                    tasks.spawn(async move {
                        serve(incoming, session_id, &config, incoming_tx, client_rx, overloaded).await;
                        session_id
                    });
                }
                Some(finished) = tasks.join_next_with_id() => {
                    if let Ok((_, session_id)) = finished {
                        clients.remove(&session_id);
                    }
                }
                message = outgoing_rx.recv() => {
                    let Some(SessionEnvelope { session_id, envelope, .. }) = message else {
                        break;
                    };
                    let Some(client) = clients.get(&session_id) else {
                        tracing::debug!(session = %session_id, "Cannot route envelope: not connected");
                        continue;
                    };
                    let last = envelope.route_id == routes::DISCONNECT;
                    // Never wait here: one slow client must not stall the others.
                    match client.outgoing.try_send(envelope) {
                        Ok(()) if !last => {}
                        Ok(()) => {
                            clients.remove(&session_id);
                        }
                        Err(_) => {
                            client.overloaded.notify_one();
                            clients.remove(&session_id);
                        }
                    }
                }
            }
        }

        // The event loop is gone: let every connection close gracefully.
        clients.clear();
        let _ = tokio::time::timeout(MAX_CLOSE_TIME + Duration::from_secs(1), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        Ok(())
    }
}

/// Runs one connection from handshake to close.
async fn serve(
    incoming: quinn::Incoming,
    session_id: SessionId,
    config: &QuicConfig,
    incoming_tx: mpsc::Sender<SessionEnvelope>,
    outgoing_rx: mpsc::Receiver<Envelope>,
    overloaded: Arc<Notify>,
) {
    let peer = incoming.remote_address();
    let conn = match tokio::time::timeout(config.hello_timeout, incoming).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(error)) => {
            tracing::debug!(%peer, %error, "QUIC handshake failed");
            return;
        }
        Err(_) => {
            tracing::debug!(%peer, "QUIC handshake timed out");
            return;
        }
    };
    tracing::info!(%peer, session = %session_id, "QUIC connection established");

    let wrap = |envelope| SessionEnvelope {
        session_id,
        envelope,
        protected: true,
    };
    let result = tokio::select! {
        result = drive(&conn, QuicSide::Server, config, &incoming_tx, outgoing_rx, wrap) => result,
        () = overloaded.notified() => Err(QuicError::Overloaded),
    };
    let reason = match &result {
        Ok(()) => {
            conn.close(0u32.into(), b"");
            DisconnectReason::Timeout
        }
        Err(error) => {
            tracing::info!(%peer, session = %session_id, %error, "QUIC connection failed");
            conn.close(error.close_code(), error.to_string().as_bytes());
            match error {
                QuicError::Overloaded => DisconnectReason::Overloaded,
                QuicError::Protocol(_) | QuicError::EnvelopeTooLarge { .. } => {
                    DisconnectReason::ProtocolViolation
                }
                _ => DisconnectReason::Timeout,
            }
        }
    };

    // Tell the event loop the session is over. It ignores this if a DISCONNECT
    // already ended the session. Losing the connection counts as `Timeout`, not
    // as a request to leave, so that a guest can still resume.
    let disconnect = Disconnect {
        reason,
        message: "QUIC connection closed".to_string(),
    };
    match config.control_codec.encode(&disconnect) {
        Ok(payload) => {
            let envelope = Envelope::new_simple(
                CURRENT_PROTOCOL_VERSION,
                config.control_codec.id(),
                0,
                routes::DISCONNECT,
                0,
                EnvelopeFlags::RELIABLE,
                payload,
            );
            let _ = incoming_tx.send(wrap(envelope)).await;
        }
        Err(error) => tracing::error!(%error, "Failed to encode DISCONNECT"),
    }
}

/// QUIC server errors
#[derive(Debug, thiserror::Error)]
pub enum QuicServerError {
    #[error("Failed to bind to address: {0}")]
    BindError(String),

    #[error(transparent)]
    Quic(#[from] QuicError),
}
