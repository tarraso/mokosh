//! QUIC building blocks shared by the client and server transports
//! (native-only, `quic` feature).
//!
//! Every [`ReliabilityMode`] maps to a QUIC primitive, so the
//! `ReliableLink` / `ReliableServerLink` decorators are **not** used here:
//!
//! | Traffic | Carrier |
//! |---|---|
//! | control (route < 100) and `ReliableOrdered` | one bidirectional stream |
//! | `Reliable` | one unidirectional stream per message |
//! | `Unreliable`, `UnreliableSequenced` | datagram, or a short-lived unidirectional stream when too large |
//!
//! Both event loops must still run with `reliability: Some(..)`: messages may
//! arrive out of order, which the legacy replay window treats as an attack. The
//! transport checks this on HELLO and fails with [`QuicError::ReliabilityRequired`].
//!
//! # Closing
//! DISCONNECT is sent at once, but the control stream is finished only after all
//! outstanding `Reliable` messages have been acknowledged (for up to a second).
//! The receiver waits for that end of stream and hands over everything that
//! arrived before it reports the DISCONNECT.
//!
//! # Trust model
//! The client trusts exactly one certificate, identified by its
//! [`CertificateFingerprint`]; there is no CA lookup and no way to skip the check.
//! The fingerprint has to reach the player over a channel they trust (an invite,
//! a lobby). TLS does **not** authenticate the client: use an `AuthProvider`.
//! 0-RTT is never enabled because early data can be replayed.

use crate::link::dropped_envelope;
use crate::messages::{routes, GAME_MESSAGES_START};
use crate::{CodecType, Envelope, EnvelopeFlags, ReliabilityMode, ENVELOPE_HEADER_SIZE};
use bytes::{Bytes, BytesMut};
use futures::stream::{FuturesUnordered, StreamExt};
use quinn::congestion::{Controller, ControllerFactory, CubicConfig};
use quinn::{Connection, ConnectionError, RecvStream, SendStream, VarInt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, PeerIncompatible, SignatureScheme};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{timeout, timeout_at, Instant};

const ALPN: &[u8] = b"mokosh/1";

/// TLS server name sent by clients. Identity comes from the fingerprint, so the
/// name is a constant and is never checked.
#[doc(hidden)]
pub const SERVER_NAME: &str = "mokosh";

/// Concurrent oversized unreliable messages; more than this are dropped.
const MAX_UNRELIABLE_STREAMS: usize = 16;

/// Time for each phase of a graceful close: getting outstanding `Reliable`
/// messages acknowledged, then flushing the control stream.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// Upper bound on a whole graceful close.
#[doc(hidden)]
pub const MAX_CLOSE_TIME: Duration = Duration::from_secs(2);

/// Errors shared by the QUIC client and server transports.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuicError {
    #[error("invalid certificate or key: {0}")]
    Identity(String),
    #[error("invalid QUIC configuration: {0}")]
    Config(String),
    #[error("QUIC requires `reliability: Some(..)` in both the client and server config")]
    ReliabilityRequired,
    #[error("peer did not send HELLO in time")]
    HelloTimeout,
    #[error("peer is too slow: outgoing queue is full")]
    Overloaded,
    #[error("envelope of {size} bytes exceeds the {max} byte limit")]
    EnvelopeTooLarge { size: usize, max: usize },
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error("connection lost: {0}")]
    ConnectionLost(String),
}

impl QuicError {
    /// Application close code reported to the peer.
    #[doc(hidden)]
    pub fn close_code(&self) -> VarInt {
        VarInt::from_u32(match self {
            Self::Overloaded => 2,
            Self::HelloTimeout => 3,
            Self::ReliabilityRequired => 4,
            _ => 1,
        })
    }
}

impl From<ConnectionError> for QuicError {
    fn from(e: ConnectionError) -> Self {
        Self::ConnectionLost(e.to_string())
    }
}

/// SHA-256 of a DER-encoded certificate. Prints and parses as 64 hex digits, so
/// it can be embedded in an invite.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CertificateFingerprint(pub [u8; 32]);

impl CertificateFingerprint {
    fn of(cert: &[u8]) -> Self {
        Self(Sha256::digest(cert).into())
    }
}

impl std::fmt::Display for CertificateFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl std::fmt::Debug for CertificateFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CertificateFingerprint({self})")
    }
}

impl std::str::FromStr for CertificateFingerprint {
    type Err = QuicError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || QuicError::Identity("fingerprint must be 64 hex digits".into());
        if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let mut out = [0; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| invalid())?;
        }
        Ok(Self(out))
    }
}

/// A server's self-signed certificate and private key.
///
/// Persist [`certificate_der`](Self::certificate_der) and
/// [`private_key_der`](Self::private_key_der) to keep the fingerprint stable
/// across restarts; otherwise old invites stop working.
#[derive(Clone)]
pub struct QuicIdentity {
    cert: Vec<u8>,
    key: Vec<u8>,
}

impl std::fmt::Debug for QuicIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "QuicIdentity({}, key: [REDACTED])", self.fingerprint())
    }
}

impl QuicIdentity {
    /// Generates a new key and self-signed certificate.
    pub fn generate() -> Result<Self, QuicError> {
        let generated = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])
            .map_err(|e| QuicError::Identity(e.to_string()))?;
        Ok(Self {
            cert: generated.cert.der().to_vec(),
            key: generated.key_pair.serialize_der(),
        })
    }

    /// Loads a DER certificate and its PKCS#8 DER private key.
    pub fn from_der(cert: Vec<u8>, key: Vec<u8>) -> Result<Self, QuicError> {
        let identity = Self { cert, key };
        identity.tls_config()?; // rejects malformed or mismatched pairs early
        Ok(identity)
    }

    pub fn certificate_der(&self) -> &[u8] {
        &self.cert
    }

    /// PKCS#8 private key. Store it with owner-only permissions.
    pub fn private_key_der(&self) -> &[u8] {
        &self.key
    }

    /// The value clients need in order to connect.
    pub fn fingerprint(&self) -> CertificateFingerprint {
        CertificateFingerprint::of(&self.cert)
    }

    fn tls_config(&self) -> Result<rustls::ServerConfig, QuicError> {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.clone()));
        let mut tls = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .and_then(|b| {
                b.with_no_client_auth()
                    .with_single_cert(vec![CertificateDer::from(self.cert.clone())], key)
            })
            .map_err(|e| QuicError::Identity(e.to_string()))?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        Ok(tls)
    }
}

/// Passed explicitly because another rustls version in the dependency tree may
/// leave the process-wide default unset or ambiguous.
// rustls deprecates ring for lacking post-quantum key exchange. The alternative,
// aws-lc-rs, needs a C toolchain (and CMake on some targets) to build.
#[allow(deprecated)]
fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

/// Accepts exactly one certificate. The name and validity period are ignored:
/// the pinned fingerprint alone identifies the server.
#[derive(Debug)]
struct PinnedServerVerifier {
    expected: CertificateFingerprint,
    provider: Arc<CryptoProvider>,
    mismatch: Arc<AtomicBool>,
}

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if CertificateFingerprint::of(end_entity) == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            self.mismatch.store(true, Ordering::Release);
            Err(CertificateError::ApplicationVerificationFailure.into())
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(PeerIncompatible::Tls12NotOffered.into())
    }

    /// Proves the peer holds the private key. A certificate is public, so
    /// without this check anyone could present the pinned one.
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Tuning for a QUIC connection.
#[derive(Debug, Clone)]
pub struct QuicConfig {
    /// Largest accepted envelope, header included.
    pub max_envelope_size: usize,
    /// Messages queued per connection and per carrier before the peer is
    /// considered too slow and disconnected.
    pub queue_capacity: usize,
    /// `Reliable` messages in flight at once, in each direction.
    pub max_reliable_streams: usize,
    /// Give up on a `Reliable` message this long after it was sent, including
    /// the time it waited for a free stream, and report
    /// `MESSAGE_DROPPED`. `ReliableOrdered` messages never expire.
    pub reliable_ttl: Duration,
    /// Give up on an unreliable message that was too large for a datagram.
    pub unreliable_ttl: Duration,
    /// Time a new connection has to deliver HELLO (server only).
    pub hello_timeout: Duration,
    /// Drop the connection after this long without any packet from the peer.
    pub idle_timeout: Duration,
    /// Keep-alive interval; must be well below `idle_timeout`.
    pub keep_alive_interval: Duration,
    /// Codec of locally generated control messages; must match the control
    /// codec of the event loop.
    pub control_codec: CodecType,
}

impl Default for QuicConfig {
    fn default() -> Self {
        Self {
            max_envelope_size: 1024 * 1024,
            queue_capacity: 1024,
            max_reliable_streams: 64,
            reliable_ttl: Duration::from_secs(10),
            unreliable_ttl: Duration::from_millis(500),
            hello_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(10),
            keep_alive_interval: Duration::from_secs(3),
            control_codec: CodecType::from_id(1).expect("JSON codec"),
        }
    }
}

impl QuicConfig {
    fn transport(&self, side: QuicSide) -> Result<Arc<quinn::TransportConfig>, QuicError> {
        let config = |m: &str| QuicError::Config(m.to_string());
        if self.queue_capacity == 0 || self.max_reliable_streams == 0 {
            return Err(config("queue and stream limits must be positive"));
        }
        if self.max_envelope_size < ENVELOPE_HEADER_SIZE {
            return Err(config("max_envelope_size is smaller than the header"));
        }
        if self.keep_alive_interval >= self.idle_timeout {
            return Err(config("keep_alive_interval must be below idle_timeout"));
        }
        let uni = u32::try_from(self.max_reliable_streams + MAX_UNRELIABLE_STREAMS)
            .map_err(|_| config("max_reliable_streams is too large"))?;
        let idle = self
            .idle_timeout
            .try_into()
            .map_err(|_| config("idle_timeout is too large"))?;
        let mut transport = quinn::TransportConfig::default();
        transport
            .max_concurrent_bidi_streams(VarInt::from_u32((side == QuicSide::Server) as u32))
            .max_concurrent_uni_streams(VarInt::from_u32(uni))
            .receive_window(VarInt::from_u32(8 * 1024 * 1024))
            .datagram_receive_buffer_size(Some(1024 * 1024))
            // Small on purpose: stale datagrams are evicted instead of queueing.
            .datagram_send_buffer_size(32 * 1024)
            .congestion_controller_factory(Arc::new(FlooredCubicFactory(Arc::new(
                CubicConfig::default(),
            ))))
            .max_idle_timeout(Some(idle))
            .keep_alive_interval(Some(self.keep_alive_interval));
        Ok(Arc::new(transport))
    }
}

/// Cubic with a lower bound on the window.
///
/// Cubic reads every loss, and heavy reordering, as congestion and shrinks to
/// two packets per round trip. Game traffic is thin and app-limited, so on a
/// Wi-Fi link that only starves snapshots without relieving anything. The bound
/// is the RFC 9002 initial window, which any sender may use on an unknown path.
struct FlooredCubic(Box<dyn Controller>);

struct FlooredCubicFactory(Arc<CubicConfig>);

impl ControllerFactory for FlooredCubicFactory {
    fn build(self: Arc<Self>, now: std::time::Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(FlooredCubic(self.0.clone().build(now, mtu)))
    }
}

impl Controller for FlooredCubic {
    fn on_sent(&mut self, now: std::time::Instant, bytes: u64, last_packet_number: u64) {
        self.0.on_sent(now, bytes, last_packet_number);
    }

    fn on_ack(
        &mut self,
        now: std::time::Instant,
        sent: std::time::Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &quinn_proto::RttEstimator,
    ) {
        self.0.on_ack(now, sent, bytes, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: std::time::Instant,
        in_flight: u64,
        app_limited: bool,
        largest_acked: Option<u64>,
    ) {
        self.0
            .on_end_acks(now, in_flight, app_limited, largest_acked);
    }

    fn on_congestion_event(
        &mut self,
        now: std::time::Instant,
        sent: std::time::Instant,
        persistent: bool,
        lost_bytes: u64,
    ) {
        self.0
            .on_congestion_event(now, sent, persistent, lost_bytes);
    }

    fn on_mtu_update(&mut self, mtu: u16) {
        self.0.on_mtu_update(mtu);
    }

    fn window(&self) -> u64 {
        self.0.window().max(self.0.initial_window())
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self(self.0.clone_box()))
    }

    fn initial_window(&self) -> u64 {
        self.0.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// Builds the quinn server configuration.
#[doc(hidden)]
pub fn server_config(
    identity: &QuicIdentity,
    config: &QuicConfig,
) -> Result<quinn::ServerConfig, QuicError> {
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(identity.tls_config()?)
        .map_err(|e| QuicError::Config(e.to_string()))?;
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    server.transport_config(config.transport(QuicSide::Server)?);
    Ok(server)
}

/// Builds the quinn client configuration. The flag is set when the server
/// presents a certificate other than the pinned one.
#[doc(hidden)]
pub fn client_config(
    expected: CertificateFingerprint,
    config: &QuicConfig,
) -> Result<(quinn::ClientConfig, Arc<AtomicBool>), QuicError> {
    let provider = crypto_provider();
    let mismatch = Arc::new(AtomicBool::new(false));
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| QuicError::Config(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServerVerifier {
            expected,
            provider,
            mismatch: mismatch.clone(),
        }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|e| QuicError::Config(e.to_string()))?;
    let mut client = quinn::ClientConfig::new(Arc::new(crypto));
    client.transport_config(config.transport(QuicSide::Client)?);
    Ok((client, mismatch))
}

/// Which end of the connection [`drive`] runs.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuicSide {
    Client,
    Server,
}

/// Bridges one established connection to envelope channels until either side
/// disconnects. `wrap` turns an inbound envelope into the channel's item type.
///
/// Dropping the future drops every stream; the caller owns closing `conn`.
#[doc(hidden)]
pub async fn drive<M, W>(
    conn: &Connection,
    side: QuicSide,
    cfg: &QuicConfig,
    incoming: &mpsc::Sender<M>,
    outgoing: mpsc::Receiver<Envelope>,
    wrap: W,
) -> Result<(), QuicError>
where
    M: Send,
    W: Fn(Envelope) -> M + Send + Sync,
{
    let deadline = Instant::now() + cfg.hello_timeout;
    let (send, recv) = match side {
        QuicSide::Client => conn.open_bi().await?,
        QuicSide::Server => timeout_at(deadline, conn.accept_bi())
            .await
            .map_err(|_| QuicError::HelloTimeout)??,
    };

    let sink = Sink { incoming, wrap };
    let (gate_tx, gate_rx) = watch::channel(Gate::Closed);
    let (drained_tx, drained_rx) = oneshot::channel();
    let (flushed_tx, flushed_rx) = oneshot::channel();
    let (ordered_tx, ordered_rx) = mpsc::channel(cfg.queue_capacity);
    let (reliable_tx, reliable_rx) = mpsc::channel(cfg.queue_capacity);
    let (bulky_tx, bulky_rx) = mpsc::channel(MAX_UNRELIABLE_STREAMS);

    // Each of these is a long-lived future rather than a `select!` arm inside a
    // loop, because partially read or written envelopes are not cancel-safe.
    let control = read_ordered(recv, side, cfg, deadline, &sink, gate_tx, drained_rx);
    let unordered = read_unordered(conn, cfg, &sink, gate_rx, drained_tx);
    let route = route_outgoing(
        conn,
        side,
        cfg,
        &sink,
        outgoing,
        ordered_tx,
        reliable_tx,
        bulky_tx,
    );
    let ordered = write_ordered(send, ordered_rx, flushed_rx);
    let reliable = write_unordered(
        conn,
        cfg,
        &sink,
        reliable_rx,
        cfg.max_reliable_streams,
        Some(flushed_tx),
    );
    let bulky = write_unordered(conn, cfg, &sink, bulky_rx, MAX_UNRELIABLE_STREAMS, None);
    // Without an event loop there is nobody to read for, but its last messages
    // still deserve a chance to go out.
    let abandoned = async {
        incoming.closed().await;
        tokio::time::sleep(MAX_CLOSE_TIME).await;
    };
    tokio::pin!(control, unordered, route, ordered, reliable, bulky, abandoned);

    let (mut control_done, mut unordered_done) = (false, false);
    let result = loop {
        tokio::select! {
            biased;
            result = &mut control, if !control_done => {
                control_done = true;
                match result {
                    Err(QuicError::ConnectionLost(_)) => break result,
                    result => return result,
                }
            }
            result = &mut unordered, if !unordered_done => {
                unordered_done = true;
                if result.is_err() {
                    break result;
                }
            }
            result = &mut route => break result,
            result = &mut ordered => break result,
            () = &mut reliable => {}
            () = &mut bulky => {}
            () = &mut abandoned => break Ok(()),
        }
    };

    let Some(reason) = conn.close_reason() else {
        return result;
    };
    // Messages received before the connection went away may still be buffered.
    let _ = timeout(MAX_CLOSE_TIME, async {
        tokio::join!(
            async {
                if !control_done {
                    let _ = control.await;
                }
            },
            async {
                if !unordered_done {
                    let _ = unordered.await;
                }
            }
        )
    })
    .await;
    match reason {
        ConnectionError::ApplicationClosed(close) if close.error_code == 0u32.into() => Ok(()),
        ConnectionError::ApplicationClosed(close) if close.error_code == 4u32.into() => {
            Err(QuicError::ReliabilityRequired)
        }
        reason => Err(reason.into()),
    }
}

/// Whether unordered traffic may reach the event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// The handshake message has not been delivered yet.
    Closed,
    Open,
    /// The peer is done sending: deliver what has arrived, then stop.
    Draining,
}

/// Destination of inbound envelopes.
struct Sink<'a, M, W> {
    incoming: &'a mpsc::Sender<M>,
    wrap: W,
}

impl<M: Send, W: Fn(Envelope) -> M> Sink<'_, M, W> {
    /// Returns `false` once the event loop is gone.
    async fn deliver(&self, envelope: Envelope) -> bool {
        self.incoming.send((self.wrap)(envelope)).await.is_ok()
    }

    async fn report_dropped(&self, cfg: &QuicConfig, seq: u64, route_id: u16) {
        self.deliver(dropped_envelope(cfg.control_codec, seq, route_id))
            .await;
    }
}

/// Reads one envelope; `None` when the stream ended on a message boundary.
async fn read_envelope(recv: &mut RecvStream, max: usize) -> Result<Option<Envelope>, QuicError> {
    let lost = |e: String| QuicError::ConnectionLost(e);
    let mut header = [0; ENVELOPE_HEADER_SIZE];
    match recv.read_exact(&mut header).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(quinn::ReadExactError::FinishedEarly(_)) => {
            return Err(QuicError::Protocol("truncated envelope".into()))
        }
        Err(quinn::ReadExactError::ReadError(e)) => return Err(lost(e.to_string())),
    }
    // The length is the last header field. Check it before buffering anything.
    let len = u32::from_be_bytes(
        header[ENVELOPE_HEADER_SIZE - 4..]
            .try_into()
            .expect("4 bytes"),
    ) as usize;
    let size = ENVELOPE_HEADER_SIZE.saturating_add(len);
    if size > max {
        return Err(QuicError::EnvelopeTooLarge { size, max });
    }
    // Grow with the data that actually arrives, not with the claimed length.
    let mut buf = BytesMut::from(&header[..]);
    while buf.len() < size {
        match recv.read_chunk(size - buf.len(), true).await {
            Ok(Some(chunk)) => buf.extend_from_slice(&chunk.bytes),
            Ok(None) => return Err(QuicError::Protocol("truncated envelope".into())),
            Err(e) => return Err(lost(e.to_string())),
        }
    }
    parse(buf.freeze()).map(Some)
}

fn parse_datagram(bytes: Bytes, max: usize) -> Result<Option<Envelope>, QuicError> {
    if bytes.len() > max {
        let size = bytes.len();
        return Err(QuicError::EnvelopeTooLarge { size, max });
    }
    Ok(parse(bytes)
        .inspect_err(|error| tracing::debug!(%error, "Discarding malformed datagram"))
        .ok())
}

fn parse(bytes: Bytes) -> Result<Envelope, QuicError> {
    Envelope::from_bytes(bytes).map_err(|e| QuicError::Protocol(e.to_string()))
}

/// Reads the control/ordered stream. Opens the gate for unordered traffic once
/// the handshake message has reached the event loop: anything delivered before
/// it would belong to an unknown session and be discarded.
async fn read_ordered<M: Send, W: Fn(Envelope) -> M>(
    mut recv: RecvStream,
    side: QuicSide,
    cfg: &QuicConfig,
    deadline: Instant,
    sink: &Sink<'_, M, W>,
    gate: watch::Sender<Gate>,
    drained: oneshot::Receiver<()>,
) -> Result<(), QuicError> {
    if side == QuicSide::Server {
        let hello = timeout_at(deadline, read_envelope(&mut recv, cfg.max_envelope_size))
            .await
            .map_err(|_| QuicError::HelloTimeout)??
            .ok_or_else(|| QuicError::Protocol("stream closed before HELLO".into()))?;
        if hello.route_id != routes::HELLO {
            return Err(QuicError::Protocol("expected HELLO".into()));
        }
        if !hello.flags.contains(EnvelopeFlags::ORDERED) {
            return Err(QuicError::ReliabilityRequired);
        }
        if !sink.deliver(hello).await {
            return std::future::pending().await; // `drive` handles a gone event loop
        }
        gate.send_replace(Gate::Open);
    }
    let mut disconnect = None;
    while let Some(envelope) = read_envelope(&mut recv, cfg.max_envelope_size).await? {
        let route = envelope.route_id;
        if is_link_local(route) {
            continue;
        }
        if route == routes::DISCONNECT {
            disconnect = Some(envelope);
            // The end of the stream (or of the connection) marks the point where
            // the peer has nothing left in flight.
            let _ = timeout(MAX_CLOSE_TIME, async {
                while let Ok(Some(_)) = read_envelope(&mut recv, cfg.max_envelope_size).await {}
            })
            .await;
            break;
        }
        if !sink.deliver(envelope).await {
            return std::future::pending().await;
        }
        if route == routes::HELLO_OK {
            gate.send_replace(Gate::Open);
        }
    }
    gate.send_replace(Gate::Draining);
    let _ = timeout(MAX_CLOSE_TIME, drained).await;
    if let Some(disconnect) = disconnect {
        sink.deliver(disconnect).await;
    }
    Ok(())
}

/// Routes generated by the local link layer; a peer has no business sending them.
fn is_link_local(route: u16) -> bool {
    matches!(route, routes::ACK | routes::MESSAGE_DROPPED)
}

/// Reads datagrams and per-message streams. A single loop delivers both, so the
/// staleness check and the hand-off to the event loop stay in the same order.
///
/// Dropping `drained` tells the control reader that nothing is left to deliver.
async fn read_unordered<M: Send, W: Fn(Envelope) -> M>(
    conn: &Connection,
    cfg: &QuicConfig,
    sink: &Sink<'_, M, W>,
    mut gate: watch::Receiver<Gate>,
    drained: oneshot::Sender<()>,
) -> Result<(), QuicError> {
    let _drained = drained;
    if gate.wait_for(|gate| *gate != Gate::Closed).await.is_err() {
        return Ok(()); // the control reader reports why
    }
    let max = cfg.max_envelope_size;
    let mut newest_sequenced = None;
    // The peer cannot exceed `max_concurrent_uni_streams`, which bounds this set.
    let mut streams = FuturesUnordered::new();
    let mut lost = None;
    let mut draining = *gate.borrow() == Gate::Draining;

    while !draining && lost.is_none() {
        let envelope = tokio::select! {
            datagram = conn.read_datagram() => match datagram {
                Ok(datagram) => parse_datagram(datagram, max)?,
                Err(error) => {
                    lost = Some(error);
                    None
                }
            },
            stream = conn.accept_uni() => {
                match stream {
                    Ok(stream) => streams.push(read_message(stream, max)),
                    Err(error) => lost = Some(error),
                }
                None
            }
            Some(result) = streams.next() => result?,
            Ok(()) = gate.changed() => {
                draining = *gate.borrow() == Gate::Draining;
                None
            }
        };
        if !deliver_unordered(sink, &mut newest_sequenced, envelope).await {
            return Ok(());
        }
    }

    // quinn keeps handing out streams that arrived before the connection closed,
    // so collect those first. `biased` makes the last arm mean "nothing left".
    loop {
        let envelope = tokio::select! {
            biased;
            Ok(stream) = conn.accept_uni() => {
                streams.push(read_message(stream, max));
                None
            }
            Some(result) = streams.next() => result?,
            () = std::future::ready(()), if streams.is_empty() => break,
        };
        if !deliver_unordered(sink, &mut newest_sequenced, envelope).await {
            return Ok(());
        }
    }
    lost.map_or(Ok(()), |error| Err(error.into()))
}

/// Reads the single message of a unidirectional stream. `None` if the sender
/// gave up on it (TTL) or the connection was lost halfway.
async fn read_message(mut stream: RecvStream, max: usize) -> Result<Option<Envelope>, QuicError> {
    match read_envelope(&mut stream, max).await {
        Err(QuicError::ConnectionLost(_)) => Ok(None),
        result => result,
    }
}

/// Filters and delivers one unordered message; `false` if the event loop is gone.
async fn deliver_unordered<M: Send, W: Fn(Envelope) -> M>(
    sink: &Sink<'_, M, W>,
    newest_sequenced: &mut Option<u64>,
    envelope: Option<Envelope>,
) -> bool {
    let Some(envelope) = envelope else {
        return true;
    };
    if envelope.route_id < GAME_MESSAGES_START {
        tracing::debug!(
            route_id = envelope.route_id,
            "Discarding unordered control message"
        );
        return true;
    }
    if ReliabilityMode::from_flags(envelope.flags) == ReliabilityMode::UnreliableSequenced {
        if newest_sequenced.is_some_and(|newest| envelope.msg_id <= newest) {
            return true;
        }
        *newest_sequenced = Some(envelope.msg_id);
    }
    sink.deliver(envelope).await
}

/// A message bound for its own stream. The deadline is fixed when the message is
/// queued, so waiting for a free stream counts towards its TTL.
struct Timed {
    envelope: Envelope,
    deadline: Instant,
}

/// Assigns outgoing envelopes to carriers. Never waits for the network, so a
/// stalled stream cannot delay datagrams.
#[allow(clippy::too_many_arguments)]
async fn route_outgoing<M: Send, W: Fn(Envelope) -> M>(
    conn: &Connection,
    side: QuicSide,
    cfg: &QuicConfig,
    sink: &Sink<'_, M, W>,
    mut outgoing: mpsc::Receiver<Envelope>,
    ordered: mpsc::Sender<Envelope>,
    reliable: mpsc::Sender<Timed>,
    bulky: mpsc::Sender<Timed>,
) -> Result<(), QuicError> {
    while let Some(envelope) = outgoing.recv().await {
        let route = envelope.route_id;
        let mode = ReliabilityMode::from_flags(envelope.flags);
        if side == QuicSide::Client && route == routes::HELLO && !mode.is_ordered() {
            return Err(QuicError::ReliabilityRequired);
        }
        let size = envelope.total_size();
        if size > cfg.max_envelope_size {
            // The peer would drop the whole connection over it.
            tracing::error!(
                route_id = route,
                size,
                "Outgoing envelope is too large, dropping"
            );
            sink.report_dropped(cfg, envelope.msg_id, route).await;
            continue;
        }
        if route < GAME_MESSAGES_START || mode.is_ordered() {
            enqueue(&ordered, envelope)?;
            if route == routes::DISCONNECT {
                break;
            }
        } else if mode.is_reliable() {
            let deadline = Instant::now() + cfg.reliable_ttl;
            enqueue(&reliable, Timed { envelope, deadline })?;
        } else if conn.max_datagram_size().is_some_and(|max| size <= max) {
            match conn.send_datagram(envelope.to_bytes()) {
                Err(quinn::SendDatagramError::ConnectionLost(e)) => return Err(e.into()),
                Err(error) => tracing::debug!(%error, "Datagram not sent"),
                Ok(()) => {}
            }
        } else {
            let deadline = Instant::now() + cfg.unreliable_ttl;
            if bulky.try_send(Timed { envelope, deadline }).is_err() {
                tracing::debug!(
                    route_id = route,
                    "Congested, dropping large unreliable message"
                );
            }
        }
    }
    // Closing the queues starts the graceful close (see the module docs), which
    // ends in `write_ordered`. Cap how long an unresponsive peer can delay it.
    drop((ordered, reliable, bulky));
    tokio::time::sleep(MAX_CLOSE_TIME).await;
    Ok(())
}

fn enqueue<T>(queue: &mpsc::Sender<T>, message: T) -> Result<(), QuicError> {
    queue.try_send(message).map_err(|_| QuicError::Overloaded)
}

/// Writes the control/ordered stream. Once the queue closes, waits for `flushed`
/// (all `Reliable` messages settled) before ending the stream, then for the peer
/// to acknowledge everything.
async fn write_ordered(
    mut send: SendStream,
    mut queue: mpsc::Receiver<Envelope>,
    flushed: oneshot::Receiver<()>,
) -> Result<(), QuicError> {
    while let Some(envelope) = queue.recv().await {
        send.write_chunk(envelope.to_bytes())
            .await
            .map_err(|e| QuicError::ConnectionLost(e.to_string()))?;
    }
    let _ = timeout(CLOSE_GRACE, flushed).await;
    let _ = send.finish();
    let _ = send.stopped().await;
    Ok(())
}

/// Sends each message on its own stream. Runs until dropped; drops `flushed` once
/// the queue is closed and every message is settled.
async fn write_unordered<M: Send, W: Fn(Envelope) -> M>(
    conn: &Connection,
    cfg: &QuicConfig,
    sink: &Sink<'_, M, W>,
    mut queue: mpsc::Receiver<Timed>,
    max_in_flight: usize,
    flushed: Option<oneshot::Sender<()>>,
) {
    let mut in_flight = FuturesUnordered::new();
    loop {
        tokio::select! {
            Some(Timed { envelope, deadline }) = queue.recv(), if in_flight.len() < max_in_flight => {
                in_flight.push(async move {
                    let delivered = send_on_stream(conn, &envelope, deadline).await;
                    (delivered, envelope.msg_id, envelope.route_id, envelope.is_reliable())
                });
            }
            Some((delivered, seq, route, reliable)) = in_flight.next() => {
                if !delivered && reliable && conn.close_reason().is_none() {
                    sink.report_dropped(cfg, seq, route).await;
                }
            }
            else => break,
        }
    }
    drop(flushed);
    std::future::pending().await
}

/// Returns whether the peer acknowledged the whole message before `deadline`.
async fn send_on_stream(conn: &Connection, envelope: &Envelope, deadline: Instant) -> bool {
    if Instant::now() >= deadline {
        return false;
    }
    let Ok(Ok(mut stream)) = timeout_at(deadline, conn.open_uni()).await else {
        return false;
    };
    let sent = timeout_at(deadline, async {
        stream.write_chunk(envelope.to_bytes()).await.is_ok()
            && stream.finish().is_ok()
            && matches!(stream.stopped().await, Ok(None))
    })
    .await;
    if sent.is_err() {
        // Dropping the stream would finish it and keep retransmitting.
        let _ = stream.reset(VarInt::from_u32(0));
    }
    sent.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_round_trips_as_hex() {
        let fingerprint = QuicIdentity::generate().unwrap().fingerprint();
        assert_eq!(fingerprint.to_string().parse(), Ok(fingerprint));
        for bad in ["", "zz", &"+1".repeat(32), &"é".repeat(32)] {
            assert!(bad.parse::<CertificateFingerprint>().is_err(), "{bad}");
        }
    }

    #[test]
    fn identity_survives_persistence_and_rejects_foreign_key() {
        let a = QuicIdentity::generate().unwrap();
        let b = QuicIdentity::generate().unwrap();
        assert_ne!(a.fingerprint(), b.fingerprint());
        let load = |cert: &QuicIdentity, key: &QuicIdentity| {
            QuicIdentity::from_der(cert.cert.clone(), key.key.clone())
        };
        assert_eq!(load(&a, &a).unwrap().fingerprint(), a.fingerprint());
        assert!(load(&a, &b).is_err());
    }

    #[test]
    fn debug_never_prints_the_private_key() {
        let identity = QuicIdentity::generate().unwrap();
        assert!(format!("{identity:?}").contains("REDACTED"));
    }

    #[test]
    fn invalid_config_is_rejected() {
        let identity = QuicIdentity::generate().unwrap();
        let cfg = QuicConfig {
            keep_alive_interval: Duration::from_secs(10),
            ..Default::default()
        };
        assert!(matches!(
            server_config(&identity, &cfg),
            Err(QuicError::Config(_))
        ));
    }

    #[test]
    fn congestion_window_never_starves_game_traffic() {
        let now = std::time::Instant::now();
        let config = Arc::new(CubicConfig::default());
        let mut plain = config.clone().build(now, 1200);
        let mut floored = Arc::new(FlooredCubicFactory(config)).build(now, 1200);
        for i in 1..=10 {
            let at = now + Duration::from_secs(i);
            plain.on_congestion_event(at, at, true, 1200);
            floored.on_congestion_event(at, at, true, 1200);
        }
        assert!(plain.window() < plain.initial_window());
        assert_eq!(floored.window(), floored.initial_window());
        assert_eq!(floored.clone_box().window(), floored.initial_window());
    }

    /// Connected quinn pair; the endpoints must stay alive with it.
    struct Pair {
        client: Connection,
        server: Connection,
        client_endpoint: quinn::Endpoint,
        _server_endpoint: quinn::Endpoint,
    }

    fn listen(config: quinn::ServerConfig) -> quinn::Endpoint {
        quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap()
    }

    async fn connect() -> Pair {
        connect_with(|_| {}).await
    }

    /// `tune` adjusts the client's transport settings.
    async fn connect_with(tune: impl FnOnce(&mut quinn::TransportConfig)) -> Pair {
        let identity = QuicIdentity::generate().unwrap();
        let cfg = QuicConfig::default();
        let server_endpoint = listen(server_config(&identity, &cfg).unwrap());
        let client_endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let (mut config, _) = client_config(identity.fingerprint(), &cfg).unwrap();
        let mut transport = quinn::TransportConfig::default();
        tune(&mut transport);
        config.transport_config(Arc::new(transport));
        let connecting = client_endpoint
            .connect_with(config, server_endpoint.local_addr().unwrap(), SERVER_NAME)
            .unwrap();
        let (client, server) = tokio::join!(connecting, async {
            server_endpoint.accept().await.unwrap().await
        });
        Pair {
            client: client.unwrap(),
            server: server.unwrap(),
            client_endpoint,
            _server_endpoint: server_endpoint,
        }
    }

    fn message(route: u16, mode: ReliabilityMode) -> Envelope {
        Envelope::new_simple(1, 1, 0, route, 1, mode.to_flags(), Bytes::from_static(b"x"))
    }

    /// Starts the server side of `pair` and returns its inbound envelopes.
    #[allow(clippy::type_complexity)]
    fn spawn_server(
        pair: &Pair,
        cfg: QuicConfig,
    ) -> (
        mpsc::Receiver<Envelope>,
        mpsc::Sender<Envelope>,
        tokio::task::JoinHandle<Result<(), QuicError>>,
    ) {
        let (in_tx, in_rx) = mpsc::channel(16);
        let (out_tx, out_rx) = mpsc::channel(16);
        let conn = pair.server.clone();
        let task = tokio::spawn(async move {
            drive(&conn, QuicSide::Server, &cfg, &in_tx, out_rx, |e| e).await
        });
        (in_rx, out_tx, task)
    }

    #[tokio::test]
    async fn copied_certificate_without_its_key_is_rejected() {
        let victim = QuicIdentity::generate().unwrap();
        let attacker = QuicIdentity::generate().unwrap();

        #[derive(Debug)]
        struct Stolen(Arc<rustls::sign::CertifiedKey>);
        impl rustls::server::ResolvesServerCert for Stolen {
            fn resolve(
                &self,
                _hello: rustls::server::ClientHello<'_>,
            ) -> Option<Arc<rustls::sign::CertifiedKey>> {
                Some(self.0.clone())
            }
        }
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(attacker.key.clone()));
        let stolen = rustls::sign::CertifiedKey::new(
            vec![CertificateDer::from(victim.cert.clone())],
            ring::sign::any_supported_type(&key).unwrap(),
        );
        let mut tls = attacker.tls_config().unwrap();
        tls.cert_resolver = Arc::new(Stolen(Arc::new(stolen)));
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
        let server = listen(quinn::ServerConfig::with_crypto(Arc::new(crypto)));

        let cfg = QuicConfig::default();
        let (config, mismatch) = client_config(victim.fingerprint(), &cfg).unwrap();
        let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let connecting = client
            .connect_with(config, server.local_addr().unwrap(), SERVER_NAME)
            .unwrap();
        let (result, _) = tokio::join!(connecting, async {
            let _ = server.accept().await.unwrap().await;
        });
        let error = result.unwrap_err().to_string();
        // The certificate itself matched; the handshake signature did not.
        assert!(!mismatch.load(Ordering::Acquire));
        assert!(error.to_lowercase().contains("signature"), "{error}");
    }

    #[tokio::test]
    async fn oversized_length_is_rejected_from_the_header_alone() {
        let pair = connect().await;
        let (_in_rx, _out_tx, task) = spawn_server(&pair, QuicConfig::default());
        let (mut send, _recv) = pair.client.open_bi().await.unwrap();
        let mut header = message(routes::HELLO, ReliabilityMode::ReliableOrdered)
            .to_bytes()
            .to_vec();
        header.truncate(ENVELOPE_HEADER_SIZE);
        header[ENVELOPE_HEADER_SIZE - 4..].copy_from_slice(&u32::MAX.to_be_bytes());
        send.write_all(&header).await.unwrap(); // the stream stays open
        let result = timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(QuicError::EnvelopeTooLarge { .. })));
    }

    #[tokio::test]
    async fn connection_survives_a_client_address_change() {
        let pair = connect().await;
        let (mut in_rx, _out_tx, _task) = spawn_server(&pair, QuicConfig::default());
        let (mut send, _recv) = pair.client.open_bi().await.unwrap();
        let hello = message(routes::HELLO, ReliabilityMode::ReliableOrdered);
        send.write_all(&hello.to_bytes()).await.unwrap();
        assert_eq!(in_rx.recv().await.unwrap(), hello);

        let before = pair.server.remote_address();
        pair.client_endpoint
            .rebind(std::net::UdpSocket::bind("127.0.0.1:0").unwrap())
            .unwrap();
        let after = message(300, ReliabilityMode::ReliableOrdered);
        send.write_all(&after.to_bytes()).await.unwrap();
        let received = timeout(Duration::from_secs(5), in_rx.recv()).await.unwrap();
        assert_eq!(received.unwrap(), after);
        assert_ne!(pair.server.remote_address(), before);
    }

    #[tokio::test]
    async fn peer_cannot_forge_link_local_or_unordered_control_messages() {
        let pair = connect().await;
        let (mut in_rx, _out_tx, _task) = spawn_server(&pair, QuicConfig::default());
        let (mut send, _recv) = pair.client.open_bi().await.unwrap();
        for route in [routes::HELLO, routes::MESSAGE_DROPPED] {
            let env = message(route, ReliabilityMode::ReliableOrdered);
            send.write_all(&env.to_bytes()).await.unwrap();
        }
        let forged = message(routes::DISCONNECT, ReliabilityMode::Unreliable);
        pair.client.send_datagram(forged.to_bytes()).unwrap();
        let legitimate = message(300, ReliabilityMode::ReliableOrdered);
        send.write_all(&legitimate.to_bytes()).await.unwrap();

        assert_eq!(in_rx.recv().await.unwrap().route_id, routes::HELLO);
        assert_eq!(in_rx.recv().await.unwrap().route_id, 300);
        assert!(timeout(Duration::from_millis(100), in_rx.recv())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn size_limit_applies_to_datagrams_too() {
        let pair = connect().await;
        let cfg = QuicConfig {
            max_envelope_size: 256,
            ..Default::default()
        };
        let (mut in_rx, _out_tx, task) = spawn_server(&pair, cfg);
        let (mut send, _recv) = pair.client.open_bi().await.unwrap();
        let hello = message(routes::HELLO, ReliabilityMode::ReliableOrdered);
        send.write_all(&hello.to_bytes()).await.unwrap();
        assert_eq!(in_rx.recv().await.unwrap(), hello);

        let mut sized = message(300, ReliabilityMode::Unreliable);
        for payload in [256 - ENVELOPE_HEADER_SIZE, 500] {
            sized.payload = vec![0; payload].into();
            sized.payload_len = payload as u32;
            pair.client.send_datagram(sized.to_bytes()).unwrap();
        }
        assert_eq!(in_rx.recv().await.unwrap().total_size(), 256);
        let result = timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result,
            Err(QuicError::EnvelopeTooLarge {
                size: 534,
                max: 256
            })
        );
        assert!(in_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn ttl_includes_the_time_spent_in_the_queue() {
        // The peer accepts a few bytes per stream, so nothing is ever delivered.
        let pair = connect_with(|t| {
            t.stream_receive_window(VarInt::from_u32(100));
        })
        .await;
        let cfg = QuicConfig {
            max_reliable_streams: 1,
            reliable_ttl: Duration::from_millis(200),
            ..Default::default()
        };
        let (mut in_rx, out_tx, _task) = spawn_server(&pair, cfg);
        let (mut send, _recv) = pair.client.open_bi().await.unwrap();
        let hello = message(routes::HELLO, ReliabilityMode::ReliableOrdered);
        send.write_all(&hello.to_bytes()).await.unwrap();
        assert_eq!(in_rx.recv().await.unwrap(), hello);

        let mut stuck = message(300, ReliabilityMode::Reliable);
        stuck.payload = vec![0; 5_000].into();
        stuck.payload_len = 5_000;
        let start = Instant::now();
        for _ in 0..5 {
            out_tx.send(stuck.clone()).await.unwrap();
        }
        let mut elapsed = Vec::new();
        for _ in 0..5 {
            let dropped = timeout(Duration::from_secs(3), in_rx.recv()).await.unwrap();
            assert_eq!(dropped.unwrap().route_id, routes::MESSAGE_DROPPED);
            elapsed.push(start.elapsed());
        }
        assert!(elapsed[0] >= Duration::from_millis(200), "{elapsed:?}");
        assert!(elapsed[4] < Duration::from_millis(400), "{elapsed:?}");
    }
}
