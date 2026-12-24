//! QUIC client transport. See [`kudel_protocol::quic`] for the delivery mapping
//! and trust model.

use super::Transport;
use async_trait::async_trait;
use kudel_protocol::quic::{
    client_config, drive, CertificateFingerprint, QuicConfig, QuicError, QuicSide, SERVER_NAME,
};
use kudel_protocol::{CloseReason, Envelope};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;

/// How long to let the event loop read the final message (e.g. DISCONNECT)
/// before the transport reports its own end.
const HANDOFF_GRACE: Duration = Duration::from_millis(100);

/// QUIC client that connects to a server identified by its certificate fingerprint.
///
/// Do not wrap it in `ReliableLink`: QUIC provides every delivery mode itself.
/// Set `reliability: Some(..)` in `ClientConfig` (and in the server's config).
pub struct QuicClient {
    addr: String,
    fingerprint: CertificateFingerprint,
    config: QuicConfig,
}

impl QuicClient {
    /// `addr` is `host:port`; `fingerprint` comes from the server's invite.
    pub fn new(addr: impl Into<String>, fingerprint: CertificateFingerprint) -> Self {
        Self {
            addr: addr.into(),
            fingerprint,
            config: QuicConfig::default(),
        }
    }

    pub fn with_config(mut self, config: QuicConfig) -> Self {
        self.config = config;
        self
    }

    async fn connect(&self) -> Result<quinn::Connection, QuicClientError> {
        let failed = |e: String| QuicClientError::ConnectionError(e);
        let (config, mismatch) = client_config(self.fingerprint, &self.config)?;
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host(&self.addr)
            .await
            .map_err(|e| failed(e.to_string()))?
            .collect();
        let mut last = failed(format!("{} did not resolve", self.addr));
        for addr in addrs {
            let local: SocketAddr = if addr.is_ipv4() {
                (Ipv4Addr::UNSPECIFIED, 0).into()
            } else {
                (Ipv6Addr::UNSPECIFIED, 0).into()
            };
            let endpoint = quinn::Endpoint::client(local).map_err(|e| failed(e.to_string()))?;
            let connecting = match endpoint.connect_with(config.clone(), addr, SERVER_NAME) {
                Ok(connecting) => connecting,
                Err(e) => {
                    last = failed(e.to_string());
                    continue;
                }
            };
            match connecting.await {
                Ok(connection) => return Ok(connection),
                Err(_) if mismatch.load(Ordering::Acquire) => {
                    return Err(QuicClientError::FingerprintMismatch)
                }
                Err(e) => last = failed(e.to_string()),
            }
        }
        Err(last)
    }
}

#[async_trait]
impl Transport for QuicClient {
    type Error = QuicClientError;

    /// Always encrypted, and the server is authenticated by its fingerprint.
    fn protected(&self) -> bool {
        true
    }

    fn close_reason(error: &Self::Error) -> CloseReason {
        match error {
            QuicClientError::FingerprintMismatch => CloseReason::Rejected(error.to_string()),
            QuicClientError::Quic(QuicError::ConnectionLost(text)) => {
                CloseReason::Lost(text.clone())
            }
            _ => CloseReason::Unavailable(error.to_string()),
        }
    }

    async fn run(
        self,
        incoming_tx: mpsc::Sender<Envelope>,
        outgoing_rx: mpsc::Receiver<Envelope>,
    ) -> Result<(), Self::Error> {
        let conn = self.connect().await?;
        tracing::info!(addr = %conn.remote_address(), "QUIC connection established");

        let result = drive(
            &conn,
            QuicSide::Client,
            &self.config,
            &incoming_tx,
            outgoing_rx,
            |envelope| envelope,
        )
        .await;
        match &result {
            Ok(()) => conn.close(0u32.into(), b""),
            Err(error) => conn.close(error.close_code(), error.to_string().as_bytes()),
        }
        let _ = tokio::time::timeout(HANDOFF_GRACE, incoming_tx.closed()).await;
        result.map_err(Into::into)
    }
}

/// QUIC client errors
#[derive(Debug, thiserror::Error)]
pub enum QuicClientError {
    /// The server is not the one the invite was issued for.
    #[error("Server certificate does not match the expected fingerprint")]
    FingerprintMismatch,

    #[error("Failed to connect: {0}")]
    ConnectionError(String),

    #[error(transparent)]
    Quic(#[from] QuicError),
}

impl QuicClientError {
    /// Whether a new attempt could succeed without changing the configuration.
    pub fn is_retryable(&self) -> bool {
        !matches!(
            self,
            Self::FingerprintMismatch
                | Self::Quic(
                    QuicError::ReliabilityRequired | QuicError::Config(_) | QuicError::Identity(_)
                )
        )
    }
}
