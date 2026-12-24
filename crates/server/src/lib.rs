//! # Kudel Server
//!
//! Server-side event loop for Kudel protocol with event-based API.
//!
//! Uses `tick()` method for non-blocking event processing.

pub mod resume;
#[cfg(test)]
mod test_util;
pub mod transport;
use futures::FutureExt;
use kudel_protocol::{open_payload, resume::*, PayloadError, PlayerId};
use resume::Guests;

use kudel_protocol::{
    auth::{AuthProvider, AuthResult},
    compression::{CompressionType, Compressor, NoCompressor},
    encryption::{EncryptionType, Encryptor, NoEncryptor},
    messages::{
        routes, AuthRequest, AuthResponse, Disconnect, DisconnectReason, ErrorReason, Hello,
        HelloError, HelloOk, MessageDropped, Ping, Pong, GAME_MESSAGES_START,
    },
    negotiate_version,
    reliability::ReliabilityMode,
    CodecType, ConnectionState, Envelope, EnvelopeFlags, MessageRegistry, PeerIdentity,
    ReliabilitySupport, SessionEnvelope, SessionId, TransportCommand, TransportEvent,
    CURRENT_PROTOCOL_VERSION, MIN_PROTOCOL_VERSION,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

/// Game events that can be returned from `Server::tick()`
///
/// These events represent game-level actions (connections, disconnections,
/// game messages) that the game server should handle. Control messages
/// (HELLO, PING, AUTH, etc.) are handled automatically by the server.
#[derive(Debug)]
pub enum GameEvent {
    GuestCreated(PlayerId),
    GuestSuspended(PlayerId),
    SnapshotRequired {
        player_id: PlayerId,
        session_id: SessionId,
    },
    GuestResumed {
        player_id: PlayerId,
        session_id: SessionId,
    },
    GuestEnded(PlayerId),
    /// A player joined: game messages may be sent. With
    /// [`ServerConfig::auth_required`] this comes after a successful login.
    PlayerConnected(SessionId),

    /// A player announced by [`PlayerConnected`](Self::PlayerConnected) left.
    PlayerDisconnected(SessionId),

    GameMessage {
        session_id: SessionId,
        envelope: Envelope,
    },

    /// A reliable message could not be delivered before its TTL / retry cap
    /// expired and was given up on. Only emitted when reliability is enabled.
    MessageDropped {
        session_id: SessionId,
        /// Sequence number (envelope `msg_id`) of the dropped message.
        seq: u64,
        /// Route of the dropped message.
        route_id: u16,
    },
}

/// Per-client session state
///
/// Each connected client has its own SessionState which tracks:
/// - Connection state (Connecting, Connected, Authorized, etc.)
/// - Timing information (last activity, last PING, RTT)
/// - Client-specific configuration (codec preferences)
/// - Security state (replay protection, rate limiting)
#[derive(Debug)]
struct SessionState {
    identity: PeerIdentity,
    protected: bool,
    guest_resume: bool,
    ordinal: u64,
    /// Current connection state for this client
    state: ConnectionState,

    /// Last time a message was received from this client
    last_received: Instant,

    /// Last time a PING was sent to this client
    last_ping_sent: Instant,

    /// Last measured round-trip time (RTT) for this client
    last_rtt: Option<Duration>,

    /// What the transport offers; the client's HELLO settles
    /// [`ClientChoice`](ReliabilitySupport::ClientChoice)
    reliability: ReliabilitySupport,

    /// Newest protocol version the client knows
    client_version: u16,

    /// Authentication in progress
    auth: Option<AuthTask>,

    /// Codec to use for game messages (set by client during HELLO)
    game_codec: CodecType,

    /// Monotonic message-id counter for outgoing messages. Used directly on the
    /// legacy/unwrapped path; when the transport is wrapped in `ReliableServerLink`,
    /// that decorator reassigns the sequence number.
    msg_id_counter: u64,

    /// Last received msg_id (for replay protection and out-of-order detection)
    last_received_msg_id: u64,

    /// Recent msg_ids within tolerance window (for out-of-order delivery support)
    received_recent_ids: HashSet<u64>,

    /// Token bucket for rate limiting (current number of available tokens)
    rate_limit_tokens: f64,

    /// Last time tokens were refilled for rate limiting
    last_token_refill: Instant,
}

impl SessionState {
    /// Creates a new session state for a newly connected client
    fn new(peer: PendingPeer, game_codec: CodecType, rate_limit_burst: u32) -> Self {
        let now = Instant::now();
        Self {
            identity: peer.identity,
            reliability: peer.reliability,
            client_version: MIN_PROTOCOL_VERSION,
            auth: None,
            protected: false,
            guest_resume: false,
            ordinal: 0,
            state: ConnectionState::Connecting,
            last_received: now,
            last_ping_sent: now,
            last_rtt: None,
            game_codec,
            msg_id_counter: 1,
            last_received_msg_id: 0,
            received_recent_ids: HashSet::new(),
            rate_limit_tokens: rate_limit_burst as f64,
            last_token_refill: now,
        }
    }
}

/// Bound on [`Server::backlog`].
const MAX_BACKLOG: usize = 4096;

/// A connection that has not sent HELLO yet. It does not take a player slot.
struct PendingPeer {
    identity: PeerIdentity,
    reliability: ReliabilitySupport,
    opened_at: Instant,
}

/// Decides whether a player may join. `Err` carries the text shown to the player.
type Admission = Box<dyn FnMut(&PeerIdentity) -> Result<(), String> + Send>;

/// A running [`AuthProvider`] call. It ends together with its session.
#[derive(Debug)]
struct AuthTask(tokio::task::AbortHandle);

impl Drop for AuthTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Outcome of an [`AuthProvider`] call.
type AuthOutcome = (SessionId, kudel_protocol::Result<AuthResult>);

/// Server configuration
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Opt-in in-memory guest resume over a protected, reliable connection.
    /// A rejected resume closes the connection. Retry on a new connection.
    pub guest_resume: Option<resume::GuestResumeConfig>,
    /// Maximum concurrent clients. With guest resume, detached guests reserve
    /// this logical capacity and pending transports have a separate bounded cap.
    /// Connections that have not sent HELLO yet do not count.
    /// A value of 0 rejects all new clients.
    pub max_concurrent_sessions: usize,

    /// Time a new connection has to send HELLO
    pub hello_timeout: Duration,

    /// Keepalive PING interval
    pub keepalive_interval: Duration,

    /// Connection timeout if no messages received
    pub connection_timeout: Duration,

    /// Whether authentication is required before sending game messages
    pub auth_required: bool,

    /// Tolerance window for out-of-order messages (allow messages up to N behind last_received_msg_id)
    pub replay_tolerance_window: u64,

    /// Maximum age of messages before rejection (TTL)
    pub message_ttl: Duration,

    /// Maximum messages per second allowed per client
    pub max_messages_per_second: u32,

    /// Burst capacity for rate limiting (max accumulated tokens)
    pub rate_limit_burst: u32,

    /// How long an [`AuthProvider`] may take. The client waits a little longer by
    /// default, see `ClientConfig::auth_timeout`. After that the player is rejected,
    /// so a provider that hangs cannot keep a slot.
    pub auth_timeout: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            guest_resume: None,
            max_concurrent_sessions: 1024,
            hello_timeout: Duration::from_secs(5),
            keepalive_interval: Duration::from_secs(30),
            connection_timeout: Duration::from_secs(60),
            auth_required: false, // Backward compatible: auth is optional by default
            replay_tolerance_window: 10, // Allow up to 10 messages out-of-order
            message_ttl: Duration::from_secs(60), // Reject messages older than 60s
            max_messages_per_second: 100, // 100 msg/s steady state
            rate_limit_burst: 150, // Allow bursts up to 150 tokens
            auth_timeout: Duration::from_secs(10),
        }
    }
}

/// Server event loop handler
///
/// The server receives envelopes from incoming channel, processes them,
/// and sends responses through the outgoing channel.
///
/// The server supports multiple concurrent client connections. Each client
/// is tracked independently in the `sessions` HashMap, with per-client state,
/// RTT measurements, and keepalive timers.
///
/// Generic parameters:
/// - `C`: Compressor type (NoCompressor, ZstdCompressor, Lz4Compressor)
/// - `E`: Encryptor type (NoEncryptor, ChaCha20Poly1305Encryptor)
pub struct Server<C = NoCompressor, E = NoEncryptor>
where
    C: Compressor,
    E: Encryptor,
{
    /// What happens on the connections, from the transport layer
    incoming_rx: mpsc::Receiver<TransportEvent>,

    /// Commands for the transport layer
    outgoing_tx: mpsc::Sender<TransportCommand>,

    /// Commands not handed to the transport yet. Handlers only queue them, so that
    /// a cancelled `tick()` cannot stop halfway through a message.
    outbox: VecDeque<TransportCommand>,

    /// Events that arrived while the server was waiting to send. Without it the
    /// server and a transport could wait for each other forever.
    backlog: VecDeque<TransportEvent>,

    /// Connections that have not sent HELLO yet
    pending: HashMap<SessionId, PendingPeer>,

    /// The game's own check of who may join
    admission: Option<Admission>,

    /// Map of active client sessions
    /// Each SessionId maps to a SessionState containing per-client data
    sessions: HashMap<SessionId, SessionState>,
    guests: Guests,
    next_ordinal: u64,

    /// Codec to use for control messages (default: JSON)
    control_codec: CodecType,

    /// Default codec for game messages (can be overridden per-client during HELLO)
    default_game_codec: CodecType,

    /// Server configuration (timeouts, intervals)
    config: ServerConfig,

    /// Optional message registry for schema validation
    message_registry: Option<MessageRegistry>,

    /// Optional authentication provider
    auth_provider: Option<Arc<dyn AuthProvider>>,

    /// Results of authentication, which runs in tasks of its own so that a slow
    /// provider does not hold up the other players
    auth_tx: mpsc::UnboundedSender<AuthOutcome>,
    auth_rx: mpsc::UnboundedReceiver<AuthOutcome>,

    /// Compressor for game messages (zero-cost via generics)
    compressor: C,

    /// Encryptor for game messages (zero-cost via generics)
    encryptor: E,

    /// Internal channel for game events (connections, disconnections, game messages)
    event_tx: mpsc::UnboundedSender<GameEvent>,
    event_rx: mpsc::UnboundedReceiver<GameEvent>,

    /// Interval for periodic tasks (keepalive, timeouts)
    periodic_interval: tokio::time::Interval,
}

// Default implementation (no compression, no encryption)
impl Server<NoCompressor, NoEncryptor> {
    /// Creates a new server with the given channels and default codecs
    ///
    /// Uses JSON codec (ID=1) for both control and game messages.
    /// No compression or encryption.
    pub fn new(
        incoming_rx: mpsc::Receiver<TransportEvent>,
        outgoing_tx: mpsc::Sender<TransportCommand>,
    ) -> Self {
        Self::with_compression_encryption(
            incoming_rx,
            outgoing_tx,
            1, // JSON for control messages
            1, // JSON for game messages (default, updated by client HELLO)
            NoCompressor,
            NoEncryptor,
        )
    }
}

// Generic implementation for all compressor/encryptor combinations
impl<C, E> Server<C, E>
where
    C: Compressor,
    E: Encryptor,
{
    /// Creates a new server with custom compressor and encryptor
    pub fn with_compression_encryption(
        incoming_rx: mpsc::Receiver<TransportEvent>,
        outgoing_tx: mpsc::Sender<TransportCommand>,
        control_codec_id: u8,
        game_codec_id: u8,
        compressor: C,
        encryptor: E,
    ) -> Self {
        let control_codec = CodecType::from_id(control_codec_id)
            .unwrap_or_else(|_| panic!("Invalid control codec ID: {}", control_codec_id));
        let game_codec = CodecType::from_id(game_codec_id)
            .unwrap_or_else(|_| panic!("Invalid game codec ID: {}", game_codec_id));

        Self::with_full_config(
            incoming_rx,
            outgoing_tx,
            control_codec,
            game_codec,
            ServerConfig::default(),
            None,
            None,
            compressor,
            encryptor,
        )
    }

    /// Creates a new server with full configuration
    ///
    /// # Arguments
    ///
    /// * `incoming_rx` - Events from the transport
    /// * `outgoing_tx` - Commands to the transport
    /// * `control_codec` - Codec for control messages (typically JSON)
    /// * `game_codec` - Codec for game messages (JSON, Postcard, or Raw)
    /// * `config` - Server configuration (timeouts, intervals, auth_required)
    /// * `message_registry` - Optional message registry for schema validation
    /// * `auth_provider` - Optional authentication provider
    /// * `compressor` - Compressor instance (NoCompressor, ZstdCompressor, etc.)
    /// * `encryptor` - Encryptor instance (NoEncryptor, ChaCha20Poly1305Encryptor, etc.)
    #[allow(clippy::too_many_arguments)]
    pub fn with_full_config(
        incoming_rx: mpsc::Receiver<TransportEvent>,
        outgoing_tx: mpsc::Sender<TransportCommand>,
        control_codec: CodecType,
        game_codec: CodecType,
        config: ServerConfig,
        message_registry: Option<MessageRegistry>,
        auth_provider: Option<Arc<dyn AuthProvider>>,
        compressor: C,
        encryptor: E,
    ) -> Self {
        // Create internal event channel for game events
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (auth_tx, auth_rx) = mpsc::unbounded_channel();

        // Create interval for periodic tasks (keepalive, timeout checks)
        let periodic_interval = tokio::time::interval(Duration::from_secs(1));

        Self {
            incoming_rx,
            outgoing_tx,
            outbox: VecDeque::new(),
            backlog: VecDeque::new(),
            pending: HashMap::new(),
            admission: None,
            sessions: HashMap::new(), // Initially no connected clients
            guests: Guests::default(),
            next_ordinal: 0,
            control_codec,
            default_game_codec: game_codec, // Default, overridden by client HELLO
            config,
            message_registry,
            auth_provider,
            auth_tx,
            auth_rx,
            compressor,
            encryptor,
            event_tx,
            event_rx,
            periodic_interval,
        }
    }

    /// Resolve the logical identity of the current owner. Non-resumable peers use their transport UUID.
    pub fn player_id(&self, session_id: SessionId) -> Option<PlayerId> {
        self.guests.player(session_id).or_else(|| {
            self.sessions
                .get(&session_id)
                .filter(|s| !s.guest_resume)
                .map(|_| PlayerId(session_id))
        })
    }

    /// Sets the game's own check of who may join, for example only friends or only
    /// members of a lobby. It runs for every transport, when a compatible client
    /// says HELLO and there is room for the player.
    /// The text in `Err` is shown to the player.
    ///
    /// ```
    /// # use kudel_server::Server;
    /// # use kudel_protocol::PeerIdentity;
    /// # fn example(server: &mut Server) {
    /// server.set_admission(|player| match player {
    ///     PeerIdentity::Verified { id, .. } if id == "banned" => Err("You are banned".into()),
    ///     _ => Ok(()),
    /// });
    /// # }
    /// ```
    pub fn set_admission(
        &mut self,
        check: impl FnMut(&PeerIdentity) -> Result<(), String> + Send + 'static,
    ) {
        self.admission = Some(Box::new(check));
    }

    /// Who the player is, as reported by the transport. `None` for a session that
    /// does not exist, also right after it ended.
    pub fn peer_identity(&self, session_id: SessionId) -> Option<&PeerIdentity> {
        self.sessions.get(&session_id).map(|s| &s.identity)
    }

    /// Newest protocol version the client knows; the oldest one until it said HELLO.
    fn client_version(&self, session_id: SessionId) -> u16 {
        self.sessions
            .get(&session_id)
            .map_or(MIN_PROTOCOL_VERSION, |s| s.client_version)
    }

    /// Whether the connection has the library's delivery modes.
    fn has_reliability(&self, session_id: SessionId) -> bool {
        self.sessions
            .get(&session_id)
            .is_some_and(|s| s.reliability == ReliabilitySupport::On)
    }

    /// Other sessions of the same verified player.
    fn same_player(&self, session_id: SessionId, identity: &PeerIdentity) -> Vec<SessionId> {
        if !identity.is_verified() {
            return Vec::new();
        }
        self.sessions
            .iter()
            .filter(|(id, state)| **id != session_id && state.identity == *identity)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Ends a session: tells the client why, lets the transport drop the
    /// connection and tells the game.
    fn close_session(
        &mut self,
        session_id: SessionId,
        reason: DisconnectReason,
        message: String,
        final_exit: bool,
    ) {
        let reason = reason.for_client(self.client_version(session_id));
        let disconnect = Disconnect { reason, message };
        if let Err(error) = self.send_control_message(session_id, routes::DISCONNECT, &disconnect) {
            tracing::error!(session = %session_id, %error, "Failed to encode DISCONNECT");
        }
        self.outbox.push_back(TransportCommand::Close(session_id));
        self.pending.remove(&session_id);
        self.retire_session(session_id, final_exit);
    }

    /// Hands queued commands to the transport. Cancel-safe.
    async fn flush(&mut self) -> Result<(), ServerError> {
        while !self.outbox.is_empty() {
            tokio::select! {
                biased;
                permit = self.outgoing_tx.reserve() => {
                    let permit = permit.map_err(|_| ServerError::ChannelSendError)?;
                    if let Some(command) = self.outbox.pop_front() {
                        permit.send(command);
                    }
                }
                Some(event) = self.incoming_rx.recv(), if self.backlog.len() < MAX_BACKLOG => {
                    self.backlog.push_back(event);
                }
            }
        }
        Ok(())
    }

    /// Whether the player has joined the game. Optional login does not interrupt it.
    fn can_exchange_game_messages(&self, session: &SessionState) -> bool {
        match session.state {
            ConnectionState::Authorized => true,
            ConnectionState::Connected | ConnectionState::AuthPending => !self.config.auth_required,
            _ => false,
        }
    }

    /// Forgets a session and tells the game. The connection itself is not touched.
    fn retire_session(&mut self, session_id: SessionId, final_exit: bool) {
        let Some(state) = self.sessions.remove(&session_id) else {
            return;
        };
        if state.guest_resume {
            if final_exit {
                if let Some(id) = self.guests.player(session_id) {
                    self.guests.remove(id, ResumeError::Revoked, Instant::now());
                    let _ = self.event_tx.send(GameEvent::GuestEnded(id));
                }
            } else if let Some(cfg) = &self.config.guest_resume {
                if let Some(id) = self.guests.detach(session_id, Instant::now(), cfg.grace) {
                    let _ = self.event_tx.send(GameEvent::GuestSuspended(id));
                }
            }
        } else if self.can_exchange_game_messages(&state) {
            // The game never heard of the others.
            let _ = self
                .event_tx
                .send(GameEvent::PlayerDisconnected(session_id));
        }
    }

    /// Revoke a guest and erase its credential/cache even when detached.
    pub async fn revoke_guest(&mut self, player_id: PlayerId) -> Result<(), ServerError> {
        if !self.guests.contains(player_id) {
            return Ok(());
        }
        let owner = self
            .guests
            .remove(player_id, ResumeError::Revoked, Instant::now());
        let _ = self.event_tx.send(GameEvent::GuestEnded(player_id));
        if let Some(session_id) = owner {
            self.sessions.remove(&session_id);
            self.close_session(
                session_id,
                DisconnectReason::ClientRequested,
                "Guest revoked".into(),
                true,
            );
        }
        self.flush().await
    }

    /// Supply a freshly encoded authoritative snapshot for the current owner.
    /// The app must first process GuestCreated/SnapshotRequired in event order.
    pub async fn supply_resume_snapshot(
        &mut self,
        player_id: PlayerId,
        session_id: SessionId,
        snapshot: ResumeSnapshot,
    ) -> Result<(), ServerError> {
        if snapshot.payload.len() > MAX_RESUME_SNAPSHOT_BYTES
            || snapshot.route_id < GAME_MESSAGES_START
        {
            return Err(ServerError::InvalidMessage(
                "Invalid resume snapshot size or game route".into(),
            ));
        }
        let encoded = self
            .control_codec
            .encode(&snapshot)
            .map_err(|e| ServerError::CodecError(e.to_string()))?;
        if encoded.len() > 65_000 {
            return Err(ServerError::InvalidMessage(
                "Resume snapshot exceeds UDP bound".into(),
            ));
        }
        if self.guests.player(session_id) != Some(player_id) {
            return Err(ServerError::InvalidMessage(
                "Obsolete snapshot owner".into(),
            ));
        }
        let Some(session) = self.guests.set_snapshot(player_id, snapshot.snapshot_id) else {
            return Err(ServerError::InvalidMessage(
                "No synchronizing owner for snapshot".into(),
            ));
        };
        self.send_reliable_control_message(session, routes::RESUME_SNAPSHOT, &snapshot)?;
        self.flush().await
    }

    /// End this attempt without revoking a guest that can still be resumed.
    fn reject_resume(&mut self, session: SessionId, error: ResumeError) -> Result<(), ServerError> {
        self.send_reliable_control_message(session, routes::RESUME_ERROR, &error)?;
        self.close_session(
            session,
            DisconnectReason::ProtocolError,
            format!("Guest resume rejected: {error:?}"),
            false,
        );
        Ok(())
    }

    fn handle_resume_request(
        &mut self,
        session: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        let state = &self.sessions[&session];
        if !state.guest_resume
            || !state.protected
            || !state.state.is_connected()
            || state.reliability != ReliabilitySupport::On
        {
            return self.reject_resume(session, ResumeError::Unsupported);
        }
        let request: ResumeRequest = match self.control_codec.decode(&envelope.payload) {
            Ok(request) => request,
            Err(_) => return self.reject_resume(session, ResumeError::InvalidToken),
        };
        let existed = request.player_id.is_some();
        let created_before = self.guests.len();
        let max_guests = self
            .config
            .max_concurrent_sessions
            .saturating_sub(self.sessions.values().filter(|s| !s.guest_resume).count());
        match self
            .guests
            .bind(session, state.ordinal, request, max_guests, Instant::now())
        {
            Err(error) => self.reject_resume(session, error),
            Ok((reply, previous, snapshot_needed)) => {
                let id = reply.player_id;
                if let Some(old) = previous {
                    // Remove only transport state. The registry already belongs to the new owner.
                    self.close_session(
                        old,
                        DisconnectReason::Replaced,
                        "Transport replaced".into(),
                        false,
                    );
                }
                self.send_reliable_control_message(session, routes::RESUME_ACCEPTED, &reply)?;
                if !existed && self.guests.len() > created_before {
                    let _ = self.event_tx.send(GameEvent::GuestCreated(id));
                }
                if snapshot_needed {
                    let _ = self.event_tx.send(GameEvent::SnapshotRequired {
                        player_id: id,
                        session_id: session,
                    });
                }
                Ok(())
            }
        }
    }

    fn handle_snapshot_applied(
        &mut self,
        session: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        let applied: SnapshotApplied = match self.control_codec.decode(&envelope.payload) {
            Ok(applied) => applied,
            Err(_) => return Ok(()),
        };
        if let Some((player_id, newly_ready)) = self.guests.confirm(session, applied.snapshot_id) {
            self.send_reliable_control_message(session, routes::RESUME_READY, &applied)?;
            if newly_ready {
                let _ = self.event_tx.send(GameEvent::GuestResumed {
                    player_id,
                    session_id: session,
                });
            }
        }
        Ok(())
    }

    /// Gracefully disconnects a specific client session
    ///
    /// # Arguments
    ///
    /// * `session_id` - The session ID of the client to disconnect
    /// * `reason` - Reason for disconnection
    /// * `message` - Human-readable disconnect message
    pub async fn disconnect_session(
        &mut self,
        session_id: SessionId,
        reason: DisconnectReason,
        message: String,
    ) -> Result<(), ServerError> {
        tracing::info!(
            session = %session_id,
            reason = ?reason,
            message = %message,
            "Disconnecting client session"
        );

        self.close_session(session_id, reason, message, true);
        self.flush().await
    }

    /// Returns the RTT for a specific client session
    ///
    /// # Arguments
    ///
    /// * `session_id` - The session ID to query
    ///
    /// # Returns
    ///
    /// `Some(Duration)` if RTT has been measured for this session, `None` otherwise
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use kudel_server::Server;
    /// # use kudel_protocol::SessionId;
    /// # use tokio::sync::mpsc;
    /// # #[tokio::main]
    /// # async fn main() {
    /// # let (_incoming_tx, incoming_rx) = mpsc::channel(100);
    /// # let (outgoing_tx, _outgoing_rx) = mpsc::channel(100);
    /// # let server = Server::new(incoming_rx, outgoing_tx);
    /// # let session_id = SessionId::new_v4();
    /// if let Some(rtt) = server.get_session_rtt(session_id) {
    ///     println!("Client RTT: {}ms", rtt.as_millis());
    /// }
    /// # }
    /// ```
    pub fn get_session_rtt(&self, session_id: SessionId) -> Option<Duration> {
        self.sessions.get(&session_id).and_then(|s| s.last_rtt)
    }

    /// Returns a list of all active session IDs
    ///
    /// # Returns
    ///
    /// A vector of SessionId for all currently connected clients
    pub fn get_active_sessions(&self) -> Vec<SessionId> {
        self.sessions.keys().copied().collect()
    }

    /// Returns the number of currently connected clients
    ///
    /// # Returns
    ///
    /// The count of active sessions
    pub fn client_count(&self) -> usize {
        self.sessions.len()
    }

    /// Returns the connection state for a specific session
    ///
    /// # Arguments
    ///
    /// * `session_id` - The session ID to query
    ///
    /// # Returns
    ///
    /// `Some(ConnectionState)` if session exists, `None` otherwise
    pub fn get_session_state(&self, session_id: SessionId) -> Option<ConnectionState> {
        self.sessions.get(&session_id).map(|s| s.state)
    }

    /// Processes a single event (non-blocking)
    ///
    /// This method processes ONE envelope from the transport layer or ONE periodic task,
    /// and returns game events (connections, disconnections, game messages).
    /// Control messages (HELLO, PING, AUTH, etc.) are handled automatically.
    ///
    /// # Returns
    ///
    /// * `Ok(Some(GameEvent))` - A game event occurred (connection, message, etc.)
    /// * `Ok(None)` - No event available (would block)
    /// * `Err(ServerError)` - The transport is gone and the server cannot continue.
    ///   Invalid messages are not errors here: they disconnect their sender.
    ///
    /// # Cancel safety
    ///
    /// `tick()` can be one of the branches of `tokio::select!`, as in the example.
    /// Dropping it loses neither incoming messages nor replies nor events.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use kudel_server::{Server, GameEvent};
    /// use tokio::sync::mpsc;
    /// use std::time::Duration;
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let (incoming_tx, incoming_rx) = mpsc::channel(100);
    ///     let (outgoing_tx, outgoing_rx) = mpsc::channel(100);
    ///     let mut server = Server::new(incoming_rx, outgoing_tx);
    ///
    ///     let mut game_state = Vec::new();
    ///     let mut interval = tokio::time::interval(Duration::from_millis(16)); // 60 FPS
    ///
    ///     loop {
    ///         tokio::select! {
    ///             _ = interval.tick() => {
    ///                 // Update game state
    ///                 // Broadcast to all clients
    ///             }
    ///
    ///             result = server.tick() => {
    ///                 match result {
    ///                     Ok(Some(GameEvent::PlayerConnected(session_id))) => {
    ///                         game_state.push(session_id);
    ///                     }
    ///                     Ok(Some(GameEvent::GameMessage { session_id: _, envelope: _ })) => {
    ///                         // Handle game message
    ///                     }
    ///                     _ => {}
    ///                 }
    ///             }
    ///         }
    ///     }
    /// }
    /// ```
    pub async fn tick(&mut self) -> Result<Option<GameEvent>, ServerError> {
        if let Ok(event) = self.event_rx.try_recv() {
            return Ok(Some(event));
        }
        self.flush().await?;

        if let Some(event) = self.backlog.pop_front() {
            self.handle_transport_event(event);
            return self.finish_tick().await;
        }

        // Only waiting may be cancelled. Everything below the `select!` either has
        // no `.await` or keeps its progress in `self`.
        tokio::select! {
            event = self.incoming_rx.recv() => match event {
                Some(event) => self.handle_transport_event(event),
                None => return Err(ServerError::TransportClosed),
            },
            Some((session_id, result)) = self.auth_rx.recv() => {
                if let Err(error) = self.finish_auth(session_id, result) {
                    self.handle_session_error(session_id, error);
                }
            }
            _ = self.periodic_interval.tick() => self.handle_periodic_tasks(),
        }
        self.finish_tick().await
    }

    async fn finish_tick(&mut self) -> Result<Option<GameEvent>, ServerError> {
        let flushed = self.flush().await;
        // Even if the transport is gone, the game must learn who left.
        if let Ok(event) = self.event_rx.try_recv() {
            return Ok(Some(event));
        }
        flushed?;
        Ok(None)
    }

    /// Applies one event from the transport.
    fn handle_transport_event(&mut self, event: TransportEvent) {
        match event {
            TransportEvent::Opened {
                session_id,
                identity,
                reliability,
            } => {
                let limit = self
                    .config
                    .max_concurrent_sessions
                    .saturating_mul(2)
                    .saturating_add(512);
                if self.pending.len() >= limit {
                    tracing::warn!(session = %session_id, "Too many connections without HELLO");
                    self.outbox.push_back(TransportCommand::Close(session_id));
                    return;
                }
                if self.sessions.contains_key(&session_id) {
                    return;
                }
                self.pending.insert(
                    session_id,
                    PendingPeer {
                        identity,
                        reliability,
                        opened_at: Instant::now(),
                    },
                );
            }
            TransportEvent::Message(message) => {
                let session_id = message.session_id;
                if let Err(error) = self.handle_session_envelope(message) {
                    self.handle_session_error(session_id, error);
                }
            }
            TransportEvent::Closed { session_id, reason } => {
                tracing::info!(session = %session_id, %reason, "Connection closed");
                self.pending.remove(&session_id);
                self.retire_session(session_id, !reason.may_return());
            }
        }
    }

    /// Broadcasts a message to all connected clients
    ///
    /// # Type Parameters
    ///
    /// * `T` - Must implement `GameMessage` trait (provides route_id and schema_hash)
    ///
    /// # Arguments
    ///
    /// * `message` - The message to broadcast
    ///
    /// # Example
    ///
    /// ```no_run
    /// use kudel_server::Server;
    /// use kudel_protocol::GameMessage;
    /// use serde::{Serialize, Deserialize};
    /// use tokio::sync::mpsc;
    ///
    /// #[derive(Serialize, Deserialize, Clone)]
    /// struct GameState {
    ///     tick: u64,
    /// }
    ///
    /// impl GameMessage for GameState {
    ///     const ROUTE_ID: u16 = 101;
    ///     const SCHEMA_HASH: u64 = 0xABCD;
    /// }
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let (_, incoming_rx) = mpsc::channel(10);
    ///     let (outgoing_tx, _) = mpsc::channel(10);
    ///     let mut server = Server::new(incoming_rx, outgoing_tx);
    ///
    ///     // Broadcast to all connected clients
    ///     server.broadcast(GameState { tick: 123 }).await.unwrap();
    /// }
    /// ```
    pub async fn broadcast<T: kudel_protocol::GameMessage + Clone>(
        &mut self,
        message: T,
    ) -> Result<(), ServerError> {
        // Get all connected/authorized sessions
        let sessions: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|(_, state)| self.can_exchange_game_messages(state))
            .map(|(id, _)| *id)
            .collect();

        // Send to each session
        for session_id in sessions {
            self.send_message(session_id, message.clone()).await?;
        }

        Ok(())
    }

    /// Handles periodic tasks: timeouts and keepalive for all sessions
    fn handle_periodic_tasks(&mut self) {
        let now = Instant::now();
        self.guests.maintenance(now);
        for id in self.guests.expired(now) {
            self.guests.remove(id, ResumeError::Expired, now);
            let _ = self.event_tx.send(GameEvent::GuestEnded(id));
        }
        let mut sessions_to_remove: Vec<(SessionId, String)> = Vec::new();
        let mut sessions_to_ping = Vec::new();

        // Iterate over all sessions to check timeouts
        for (session_id, session_state) in &self.sessions {
            let limit = match session_state.state {
                ConnectionState::Connecting => self.config.hello_timeout,
                _ => self.config.connection_timeout,
            };
            if now.duration_since(session_state.last_received) > limit {
                tracing::error!(session = %session_id, "Connection timeout - no messages received");
                sessions_to_remove.push((
                    *session_id,
                    "Connection timeout - no messages received".to_string(),
                ));
                continue;
            }

            // Check if we need to send keepalive PING
            if now.duration_since(session_state.last_ping_sent) > self.config.keepalive_interval {
                sessions_to_ping.push(*session_id);
            }
        }
        for (session_id, peer) in &self.pending {
            if now.duration_since(peer.opened_at) > self.config.hello_timeout {
                tracing::error!(session = %session_id, "HELLO handshake timeout");
                sessions_to_remove.push((*session_id, "HELLO handshake timeout".to_string()));
            }
        }

        // Send PINGs to sessions that need it
        for session_id in sessions_to_ping {
            if let Err(e) = self.send_ping(session_id) {
                tracing::error!(session = %session_id, error = %e, "Failed to send PING");
                sessions_to_remove.push((session_id, format!("Keepalive PING failed: {e}")));
            }
        }

        for (session_id, message) in sessions_to_remove {
            self.close_session(session_id, DisconnectReason::Timeout, message, false);
        }
    }

    /// Sends a PING message for keepalive to a specific client
    fn send_ping(&mut self, session_id: SessionId) -> Result<(), ServerError> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let ping = Ping { timestamp };
        self.send_control_message(session_id, routes::PING, &ping)?;

        // Update last_ping_sent for this session
        if let Some(session_state) = self.sessions.get_mut(&session_id) {
            session_state.last_ping_sent = Instant::now();
        }

        tracing::debug!(session = %session_id, timestamp, "Sent PING");
        Ok(())
    }

    /// Contains an error caused by one session: a peer that sends garbage loses its
    /// own connection and nothing else.
    fn handle_session_error(&mut self, session_id: SessionId, error: ServerError) {
        tracing::warn!(session = %session_id, %error, "Disconnecting session after invalid message");
        self.close_session(
            session_id,
            DisconnectReason::ProtocolViolation,
            "Invalid message".to_string(),
            true,
        );
    }

    /// Handles a single session envelope
    fn handle_session_envelope(
        &mut self,
        session_envelope: SessionEnvelope,
    ) -> Result<(), ServerError> {
        let session_id = session_envelope.session_id;
        let envelope = session_envelope.envelope;

        // A session starts with HELLO on an open connection. Anything else, such as
        // a late message of a session that is over, is ignored.
        if !self.sessions.contains_key(&session_id) {
            if envelope.route_id == routes::DISCONNECT {
                if self.pending.remove(&session_id).is_some() {
                    self.outbox.push_back(TransportCommand::Close(session_id));
                }
                return Ok(());
            }
            if envelope.route_id != routes::HELLO {
                return Ok(());
            }
            let Some(peer) = self.pending.remove(&session_id) else {
                tracing::debug!(session = %session_id, "Ignoring HELLO without a connection");
                return Ok(());
            };
            // The player's own older sessions are about to make room.
            let replaced = self.same_player(session_id, &peer.identity);
            let others = self.sessions.keys().filter(|id| !replaced.contains(id));
            let at_capacity = if let Some(cfg) = &self.config.guest_resume {
                others.filter(|id| !self.guests.ready(**id)).count()
                    >= cfg
                        .max_pending
                        .unwrap_or(self.config.max_concurrent_sessions)
            } else {
                others.count() >= self.config.max_concurrent_sessions
            };
            if at_capacity {
                return self.reject_session_at_capacity(session_id);
            }

            tracing::info!(session = %session_id, "New client session created");
            self.sessions.insert(
                session_id,
                SessionState::new(peer, self.default_game_codec, self.config.rate_limit_burst),
            );
        }

        if let Some(state) = self.sessions.get_mut(&session_id) {
            state.protected |= session_envelope.protected;
            if state.ordinal == 0 {
                self.next_ordinal += 1;
                state.ordinal = self.next_ordinal;
            }
        }

        // Update last_received timestamp for this session
        if let Some(session_state) = self.sessions.get_mut(&session_id) {
            session_state.last_received = Instant::now();
        }

        // Get session state for logging
        let session_state = self.sessions.get(&session_id).unwrap();

        tracing::debug!(
            session = %session_id,
            route_id = envelope.route_id,
            msg_id = envelope.msg_id,
            payload_len = envelope.payload_len,
            state = ?session_state.state,
            "Server received envelope"
        );

        // Dispatch based on route_id: control messages (<100) vs game messages (>=100)
        if envelope.route_id < GAME_MESSAGES_START {
            self.handle_control_message(session_id, envelope)
        } else {
            self.handle_game_message(session_id, envelope)
        }
    }

    /// Rejects a player because there is no free slot.
    fn reject_session_at_capacity(&mut self, session_id: SessionId) -> Result<(), ServerError> {
        tracing::warn!(
            session = %session_id,
            active_sessions = self.sessions.len(),
            max_concurrent_sessions = self.config.max_concurrent_sessions,
            "Rejecting new session: server is full"
        );
        self.reject_hello(
            session_id,
            &HelloError {
                reason: ErrorReason::ServerFull,
                message: "Server connection limit reached".to_string(),
                expected_schema_hash: 0,
            },
        )
    }

    /// Handles control messages (route_id < 100)
    fn handle_control_message(
        &mut self,
        session_id: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        // Dedup / ordering / ACK live in the link layer (`ReliableServerLink`) now,
        // so the loop just dispatches. `MESSAGE_DROPPED` is injected by that layer.
        if envelope.route_id == routes::MESSAGE_DROPPED {
            return self.handle_message_dropped(session_id, envelope);
        }
        self.dispatch_control(session_id, envelope)
    }

    /// Dispatches a control message to its handler.
    fn dispatch_control(
        &mut self,
        session_id: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        match envelope.route_id {
            routes::HELLO => self.handle_hello(session_id, envelope),
            routes::RESUME_REQUEST => self.handle_resume_request(session_id, envelope),
            routes::SNAPSHOT_APPLIED => self.handle_snapshot_applied(session_id, envelope),
            routes::AUTH_REQUEST => self.handle_auth_request(session_id, envelope),
            routes::DISCONNECT => self.handle_disconnect(session_id, envelope),
            routes::PING => self.handle_ping(session_id, envelope),
            routes::PONG => self.handle_pong(session_id, envelope),
            _ => {
                tracing::warn!(session = %session_id, route_id = envelope.route_id, "Unknown control message");
                Ok(())
            }
        }
    }

    /// Handles a `MESSAGE_DROPPED` notification injected by the reliability link
    /// (a reliable message to this session exhausted its TTL / retry budget).
    fn handle_message_dropped(
        &mut self,
        session_id: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        let dropped: MessageDropped = self
            .control_codec
            .decode(&envelope.payload)
            .map_err(|e| ServerError::InvalidMessage(format!("Failed to parse dropped: {}", e)))?;
        let _ = self.event_tx.send(GameEvent::MessageDropped {
            session_id,
            seq: dropped.seq,
            route_id: dropped.route_id,
        });
        Ok(())
    }

    /// Handles game messages (route_id >= 100).
    ///
    /// Over a reliable link (`ReliableServerLink`), dedup/ordering happened below
    /// the loop and delivered messages are already in-order; the replay window is
    /// bypassed there (`ReliabilitySupport::On`). Over an unreliable/legacy
    /// transport this applies wall-clock TTL + the replay-tolerance window.
    fn handle_game_message(
        &mut self,
        session_id: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        if self
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.guest_resume)
            && !self.guests.ready(session_id)
        {
            return Ok(());
        }
        // With reliability, the layer below already deduped/ordered — skip
        // the security replay window (its retransmits are legitimate duplicates).
        if self.has_reliability(session_id) {
            return self.accept_game_message(session_id, envelope);
        }

        // Legacy path (no reliability): wall-clock TTL + replay protection.
        let session_state = self.sessions.get_mut(&session_id).ok_or_else(|| {
            ServerError::InvalidMessage(format!("Session not found: {}", session_id))
        })?;

        // 1. TTL check: reject messages older than message_ttl
        let now = Instant::now();
        let age = now.duration_since(session_state.last_received);
        if age > self.config.message_ttl {
            tracing::warn!(
                session = %session_id,
                msg_id = envelope.msg_id,
                age_ms = age.as_millis(),
                ttl_ms = self.config.message_ttl.as_millis(),
                "Message too old (TTL expired)"
            );

            let message = format!(
                "Message age {}ms exceeds TTL {}ms",
                age.as_millis(),
                self.config.message_ttl.as_millis()
            );
            self.close_session(session_id, DisconnectReason::MessageTooOld, message, true);
            return Ok(());
        }

        // 2. Replay protection with tolerance window
        let msg_id = envelope.msg_id;
        let last_received = session_state.last_received_msg_id;

        if msg_id > last_received {
            // New message (most common case) - accept immediately
            session_state.last_received_msg_id = msg_id;
            session_state.received_recent_ids.insert(msg_id);
        } else if msg_id >= last_received.saturating_sub(self.config.replay_tolerance_window) {
            // Within tolerance window - check for duplicates
            if session_state.received_recent_ids.contains(&msg_id) {
                tracing::warn!(
                    session = %session_id,
                    msg_id = envelope.msg_id,
                    last_received = last_received,
                    "Replay attack detected: duplicate msg_id within tolerance window"
                );

                let message = format!("Duplicate message ID: {msg_id}");
                self.close_session(session_id, DisconnectReason::ReplayAttack, message, true);
                return Ok(());
            }

            // Out-of-order but not duplicate - accept
            session_state.received_recent_ids.insert(msg_id);
        } else {
            // msg_id too old (beyond tolerance window)
            tracing::warn!(
                session = %session_id,
                msg_id = envelope.msg_id,
                last_received = last_received,
                tolerance_window = self.config.replay_tolerance_window,
                "Message ID too old (beyond tolerance window)"
            );

            let message = format!("Message ID {msg_id} too old (last_received: {last_received})");
            self.close_session(
                session_id,
                DisconnectReason::ProtocolViolation,
                message,
                true,
            );
            return Ok(());
        }

        // 3. Cleanup: remove msg_ids outside tolerance window
        let min_id = session_state
            .last_received_msg_id
            .saturating_sub(self.config.replay_tolerance_window);
        session_state.received_recent_ids.retain(|&id| id >= min_id);

        self.accept_game_message(session_id, envelope)
    }

    /// Applies rate limiting + auth/state checks and queues a delivered game
    /// message as a [`GameEvent::GameMessage`].
    fn accept_game_message(
        &mut self,
        session_id: SessionId,
        mut envelope: Envelope,
    ) -> Result<(), ServerError> {
        // Rate limiting: check if tokens are available
        let session_state = self.sessions.get_mut(&session_id).ok_or_else(|| {
            ServerError::InvalidMessage(format!("Session not found: {}", session_id))
        })?;

        // Refill tokens based on time elapsed since last refill
        let now = Instant::now();
        let elapsed = now
            .duration_since(session_state.last_token_refill)
            .as_secs_f64();
        let tokens_to_add = elapsed * (self.config.max_messages_per_second as f64);
        session_state.rate_limit_tokens = (session_state.rate_limit_tokens + tokens_to_add)
            .min(self.config.rate_limit_burst as f64);
        session_state.last_token_refill = now;

        // Check if we have at least 1 token available
        if session_state.rate_limit_tokens < 1.0 {
            tracing::warn!(
                session = %session_id,
                tokens = session_state.rate_limit_tokens,
                "Rate limit exceeded"
            );

            let message = "Too many messages per second".to_string();
            self.close_session(
                session_id,
                DisconnectReason::RateLimitExceeded,
                message,
                true,
            );
            return Ok(());
        }

        // Consume 1 token for this message
        session_state.rate_limit_tokens -= 1.0;

        // Get session state to check authorization (immutable borrow)
        let session_state = self.sessions.get(&session_id).ok_or_else(|| {
            ServerError::InvalidMessage(format!("Session not found: {}", session_id))
        })?;

        if !self.can_exchange_game_messages(session_state) {
            tracing::debug!(
                session = %session_id,
                route_id = envelope.route_id,
                state = ?session_state.state,
                "Rejecting game message: the player has not joined yet"
            );
            return Ok(());
        }

        // Last, so that only messages that will be delivered cost any CPU time.
        open_payload(&mut envelope, &self.compressor, &self.encryptor).map_err(|e| match e {
            PayloadError::Decompression(_) => ServerError::DecompressionError(e.to_string()),
            _ => ServerError::DecryptionError(e.to_string()),
        })?;

        // Send game message event for application to handle
        tracing::debug!(session = %session_id, route_id = envelope.route_id, "Game message received");

        // Queue the event for tick() to return
        let _ = self.event_tx.send(GameEvent::GameMessage {
            session_id,
            envelope,
        });

        Ok(())
    }

    /// Handles HELLO message from client
    fn handle_hello(
        &mut self,
        session_id: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        // A repeated HELLO must not announce the same player twice or undo AUTH.
        if self
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.state != ConnectionState::Connecting)
        {
            tracing::debug!(session = %session_id, "Ignoring repeated HELLO");
            return Ok(());
        }

        // Parse HELLO message using control codec
        let hello: Hello = self
            .control_codec
            .decode(&envelope.payload)
            .map_err(|e| ServerError::InvalidMessage(format!("Failed to parse HELLO: {}", e)))?;

        tracing::info!(
            session = %session_id,
            version = format!("{:#06x}", hello.protocol_version),
            min_version = format!("{:#06x}", hello.min_protocol_version),
            codec_id = hello.codec_id,
            "HELLO received from client"
        );

        // Settle what the answers depend on, rejections included.
        let state = self.sessions.get_mut(&session_id).unwrap();
        state.client_version = hello.protocol_version;
        let expected = match state.reliability {
            ReliabilitySupport::Off => false,
            ReliabilitySupport::On => true,
            ReliabilitySupport::ClientChoice => hello.reliability,
        };
        if expected && hello.reliability {
            state.reliability = ReliabilitySupport::On;
        }

        // UDP may still be using bootstrap keys during HELLO. Check protection
        // on RESUME_REQUEST, but reject an unsuitable delivery mode right away.
        if hello.guest_resume
            && (!expected
                || !self
                    .config
                    .guest_resume
                    .as_ref()
                    .is_some_and(|cfg| cfg.valid())
                || self.config.auth_required)
        {
            return self.reject_resume(session_id, ResumeError::Unsupported);
        }
        let replaced = self.same_player(session_id, &self.sessions[&session_id].identity);
        if !hello.guest_resume && self.config.guest_resume.is_some() {
            let taken =
                self.guests.len() + self.sessions.values().filter(|s| !s.guest_resume).count();
            let freed = replaced
                .iter()
                .filter(|id| !self.sessions[*id].guest_resume || self.guests.player(**id).is_some())
                .count();
            if taken - freed > self.config.max_concurrent_sessions {
                return self.reject_session_at_capacity(session_id);
            }
        }
        self.sessions.get_mut(&session_id).unwrap().guest_resume = hello.guest_resume;

        // The client must match its transport's reliability — reject on mismatch.
        if hello.reliability != expected {
            tracing::error!(
                session = %session_id,
                client = hello.reliability,
                transport = expected,
                "Reliability mismatch"
            );
            let hello_error = HelloError {
                reason: ErrorReason::ReliabilityMismatch,
                message: format!(
                    "Reliability mismatch: client={}, transport={}",
                    hello.reliability, expected
                ),
                expected_schema_hash: 0,
            };
            return self.reject_hello(session_id, &hello_error);
        }

        // Get session state and update game codec
        let session_state = self.sessions.get_mut(&session_id).ok_or_else(|| {
            ServerError::InvalidMessage(format!("Session not found: {}", session_id))
        })?;

        // Store the client's requested codec for game messages
        session_state.game_codec = CodecType::from_id(hello.codec_id)
            .map_err(|e| ServerError::CodecError(e.to_string()))?;

        // Negotiate version
        match negotiate_version(
            hello.protocol_version,
            hello.min_protocol_version,
            CURRENT_PROTOCOL_VERSION,
            MIN_PROTOCOL_VERSION,
        ) {
            Ok(negotiated_version) => {
                tracing::info!(
                    version = format!("{:#06x}", negotiated_version),
                    "Version negotiated"
                );

                // Schema validation (optional for MVP)
                // If both client and server provide non-zero schema_hash, validate they match
                // This allows incremental adoption - systems without message registry use 0
                let server_schema_hash = self
                    .message_registry
                    .as_ref()
                    .map(|r| r.global_schema_hash())
                    .unwrap_or(0);

                if hello.schema_hash != 0
                    && server_schema_hash != 0
                    && hello.schema_hash != server_schema_hash
                {
                    tracing::error!(
                        client_hash = format!("{:#018x}", hello.schema_hash),
                        server_hash = format!("{:#018x}", server_schema_hash),
                        "Schema mismatch"
                    );

                    let hello_error = HelloError {
                        reason: ErrorReason::SchemaMismatch,
                        message: format!(
                            "Schema mismatch: client={:#018x}, server={:#018x}",
                            hello.schema_hash, server_schema_hash
                        ),
                        expected_schema_hash: server_schema_hash,
                    };

                    return self.reject_hello(session_id, &hello_error);
                }

                tracing::debug!(
                    session = %session_id,
                    client_schema_hash = format!("{:#018x}", hello.schema_hash),
                    server_schema_hash = format!("{:#018x}", server_schema_hash),
                    "Schema validation passed (or skipped)"
                );

                let state = &self.sessions[&session_id];
                if let Some(Err(message)) =
                    self.admission.as_mut().map(|check| check(&state.identity))
                {
                    tracing::info!(session = %session_id, %message, "The game refused a player");
                    let hello_error = HelloError {
                        reason: ErrorReason::Refused,
                        message,
                        expected_schema_hash: 0,
                    };
                    return self.reject_hello(session_id, &hello_error);
                }

                // The same player connected again: the newer connection wins. A guest
                // that asks to resume can still claim the state of the older one.
                for old in replaced {
                    self.close_session(
                        old,
                        DisconnectReason::Replaced,
                        "You joined from another place".to_string(),
                        !hello.guest_resume,
                    );
                }

                // Send HELLO_OK with the session ID
                let available_auth_methods = self
                    .auth_provider
                    .as_ref()
                    .map(|provider| provider.supported_methods())
                    .unwrap_or_default();

                let hello_ok = HelloOk {
                    server_version: negotiated_version,
                    session_id: session_id.to_string(),
                    auth_required: self.config.auth_required,
                    available_auth_methods,
                    reliability: expected,
                };

                self.send_reliable_control_message(session_id, routes::HELLO_OK, &hello_ok)?;

                // Transition to Connected state for this session
                let session_state = self.sessions.get_mut(&session_id).ok_or_else(|| {
                    ServerError::InvalidMessage(format!("Session not found: {}", session_id))
                })?;

                session_state
                    .state
                    .transition_to(ConnectionState::Connected)
                    .map_err(|e| ServerError::InvalidStateTransition(e.to_string()))?;

                tracing::info!(session = %session_id, "Connection established");

                // Notify application of new player connection
                if !hello.guest_resume && !self.config.auth_required {
                    let _ = self.event_tx.send(GameEvent::PlayerConnected(session_id));
                }
            }
            Err(err) => {
                tracing::error!(session = %session_id, error = %err, "Version mismatch");

                // Send HELLO_ERROR
                let hello_error = HelloError {
                    reason: ErrorReason::VersionMismatch,
                    message: err.to_string(),
                    expected_schema_hash: 0, // Not relevant for version mismatch
                };

                return self.reject_hello(session_id, &hello_error);
            }
        }

        Ok(())
    }

    /// Tells a client why it cannot join and frees its slot at once. Waiting for
    /// the HELLO timeout would keep a small server full of outdated clients.
    fn reject_hello(
        &mut self,
        session_id: SessionId,
        error: &HelloError,
    ) -> Result<(), ServerError> {
        let known = HelloError {
            reason: error.reason.for_client(self.client_version(session_id)),
            ..error.clone()
        };
        self.send_control_message(session_id, routes::HELLO_ERROR, &known)?;
        let reason = match error.reason {
            ErrorReason::ServerFull => DisconnectReason::Overloaded,
            _ => DisconnectReason::ProtocolError,
        };
        self.close_session(session_id, reason, error.message.clone(), true);
        Ok(())
    }

    /// Handles AUTH_REQUEST message from client
    fn handle_auth_request(
        &mut self,
        session_id: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        // Get session state
        let session_state = self.sessions.get(&session_id).ok_or_else(|| {
            ServerError::InvalidMessage(format!("Session not found: {}", session_id))
        })?;

        // Auth is only allowed in Connected state
        if !session_state.state.is_connected() {
            tracing::warn!(session = %session_id, state = ?session_state.state, "AUTH_REQUEST received in invalid state");
            return Ok(());
        }

        // Parse AUTH_REQUEST
        let auth_request: AuthRequest =
            self.control_codec.decode(&envelope.payload).map_err(|e| {
                ServerError::InvalidMessage(format!("Failed to parse AUTH_REQUEST: {}", e))
            })?;

        tracing::info!(session = %session_id, method = %auth_request.method, "AUTH_REQUEST received");

        // Check if auth provider is available
        let Some(auth_provider) = self.auth_provider.clone() else {
            tracing::warn!(session = %session_id, "AUTH_REQUEST received but no auth provider configured");
            let auth_response = AuthResponse {
                success: false,
                session_id: None,
                error_message: Some("Authentication not supported".to_string()),
            };
            // The connection stays open, so the answer can be resent until it arrives.
            return self.send_reliable_control_message(
                session_id,
                routes::AUTH_RESPONSE,
                &auth_response,
            );
        };

        // Transition to AuthPending state for this session
        let session_state = self.sessions.get_mut(&session_id).ok_or_else(|| {
            ServerError::InvalidMessage(format!("Session not found: {}", session_id))
        })?;

        session_state
            .state
            .transition_to(ConnectionState::AuthPending)
            .map_err(|e| ServerError::InvalidStateTransition(e.to_string()))?;

        let results = self.auth_tx.clone();
        let started = tokio::time::Instant::now();
        let limit = self.config.auth_timeout;
        let task = tokio::spawn(async move {
            let AuthRequest {
                method,
                credentials,
            } = auth_request;
            let check =
                AssertUnwindSafe(async { auth_provider.authenticate(&method, &credentials).await })
                    .catch_unwind();
            let remaining = limit.saturating_sub(started.elapsed());
            let result = match tokio::time::timeout(remaining, check).await {
                // A provider can finish in a single poll that runs past the deadline.
                Ok(Ok(result)) if started.elapsed() < limit => result,
                Ok(Err(_)) => {
                    tracing::error!(session = %session_id, "Authentication provider panicked");
                    Ok(AuthResult::Failure {
                        error_message: "Authentication service unavailable".into(),
                    })
                }
                _ => Ok(AuthResult::Failure {
                    error_message: "The authentication service does not answer".into(),
                }),
            };
            let _ = results.send((session_id, result));
        });
        session_state.auth = Some(AuthTask(task.abort_handle()));
        Ok(())
    }

    /// Rejects a login and closes the connection. DISCONNECT repeats the reason:
    /// either message can get lost, and nothing is resent after closing.
    fn refuse_auth(&mut self, session_id: SessionId, reason: String) -> Result<(), ServerError> {
        tracing::warn!(session = %session_id, %reason, "Authentication failed");
        let auth_response = AuthResponse {
            success: false,
            session_id: None,
            error_message: Some(reason.clone()),
        };
        self.send_control_message(session_id, routes::AUTH_RESPONSE, &auth_response)?;
        self.close_session(
            session_id,
            DisconnectReason::AuthenticationFailed,
            reason,
            true,
        );
        Ok(())
    }

    /// Completes authentication once the provider has answered.
    fn finish_auth(
        &mut self,
        session_id: SessionId,
        result: kudel_protocol::Result<AuthResult>,
    ) -> Result<(), ServerError> {
        // The client may have left in the meantime, or the answer came too late.
        let Some(auth) = self
            .sessions
            .get_mut(&session_id)
            .and_then(|state| state.auth.take())
        else {
            return Ok(());
        };
        drop(auth);
        match result {
            Ok(auth_result) => {
                match auth_result {
                    AuthResult::Success {
                        session_id: auth_session_id,
                    } => {
                        tracing::info!(session = %session_id, auth_session_id = %auth_session_id, "Authentication successful");

                        // Send success response
                        let auth_response = AuthResponse {
                            success: true,
                            session_id: Some(auth_session_id),
                            error_message: None,
                        };
                        self.send_reliable_control_message(
                            session_id,
                            routes::AUTH_RESPONSE,
                            &auth_response,
                        )?;

                        // Transition to Authorized state for this session
                        let session_state =
                            self.sessions.get_mut(&session_id).ok_or_else(|| {
                                ServerError::InvalidMessage(format!(
                                    "Session not found: {}",
                                    session_id
                                ))
                            })?;

                        session_state
                            .state
                            .transition_to(ConnectionState::Authorized)
                            .map_err(|e| ServerError::InvalidStateTransition(e.to_string()))?;
                        if self.config.auth_required {
                            let _ = self.event_tx.send(GameEvent::PlayerConnected(session_id));
                        }
                    }
                    AuthResult::Failure { error_message } => {
                        self.refuse_auth(session_id, error_message)?;
                    }
                }
            }
            Err(e) => self.refuse_auth(session_id, format!("Authentication error: {e}"))?,
        }

        Ok(())
    }

    /// Handles DISCONNECT message from client
    fn handle_disconnect(
        &mut self,
        session_id: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        let disconnect: Disconnect = self.control_codec.decode(&envelope.payload).map_err(|e| {
            ServerError::InvalidMessage(format!("Failed to parse DISCONNECT: {}", e))
        })?;

        tracing::info!(
            session = %session_id,
            reason = ?disconnect.reason,
            message = %disconnect.message,
            "DISCONNECT received from client"
        );

        self.outbox.push_back(TransportCommand::Close(session_id));
        self.retire_session(session_id, disconnect.reason != DisconnectReason::Timeout);

        Ok(())
    }

    /// Handles PING message from client
    fn handle_ping(
        &mut self,
        session_id: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        let ping: Ping = self
            .control_codec
            .decode(&envelope.payload)
            .map_err(|e| ServerError::InvalidMessage(format!("Failed to parse PING: {}", e)))?;

        tracing::debug!(session = %session_id, timestamp = ping.timestamp, "PING received, sending PONG");

        // Send PONG with the same timestamp
        let pong = Pong {
            timestamp: ping.timestamp,
        };
        self.send_control_message(session_id, routes::PONG, &pong)?;

        Ok(())
    }

    /// Handles PONG message from client
    fn handle_pong(
        &mut self,
        session_id: SessionId,
        envelope: Envelope,
    ) -> Result<(), ServerError> {
        let pong: Pong = self
            .control_codec
            .decode(&envelope.payload)
            .map_err(|e| ServerError::InvalidMessage(format!("Failed to parse PONG: {}", e)))?;

        // Calculate round-trip time
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let rtt_ms = now.saturating_sub(pong.timestamp);

        // Store RTT for this session
        if let Some(session_state) = self.sessions.get_mut(&session_id) {
            session_state.last_rtt = Some(Duration::from_millis(rtt_ms));
        }

        tracing::debug!(session = %session_id, timestamp = pong.timestamp, rtt_ms, "PONG received");

        Ok(())
    }

    /// Sends a control message to a specific client
    fn send_control_message<T: serde::Serialize>(
        &mut self,
        session_id: SessionId,
        route_id: u16,
        message: &T,
    ) -> Result<(), ServerError> {
        let payload_bytes = self
            .control_codec
            .encode(message)
            .map_err(|e| ServerError::InvalidMessage(format!("Failed to serialize: {}", e)))?;

        let envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            self.control_codec.id(),
            0,
            route_id,
            0, // msg_id (control messages don't need unique IDs)
            EnvelopeFlags::RELIABLE,
            payload_bytes,
        );

        self.outbox
            .push_back(TransportCommand::Send(SessionEnvelope::new(
                session_id, envelope,
            )));

        Ok(())
    }

    /// Sends a type-safe game message to a specific client
    ///
    /// This method provides a type-safe API for sending game messages with
    /// automatic route ID and schema hash handling.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use kudel_server::Server;
    /// use kudel_protocol::{GameMessage, SessionId};
    /// use serde::{Serialize, Deserialize};
    /// use tokio::sync::mpsc;
    ///
    /// #[derive(Serialize, Deserialize)]
    /// struct PlayerState {
    ///     x: f32,
    ///     y: f32,
    ///     health: u32,
    /// }
    ///
    /// impl GameMessage for PlayerState {
    ///     const ROUTE_ID: u16 = 101;
    ///     const SCHEMA_HASH: u64 = 0xFEDC_BA98_7654_3210;
    /// }
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let (_, incoming_rx) = mpsc::channel(10);
    ///     let (outgoing_tx, _) = mpsc::channel(10);
    ///     let mut server = Server::new(incoming_rx, outgoing_tx);
    ///
    ///     let session_id = SessionId::new_v4();
    ///     // Type-safe send - route_id and schema_hash are automatic!
    ///     server.send_message(session_id, PlayerState { x: 10.0, y: 20.0, health: 100 })
    ///         .await
    ///         .unwrap();
    /// }
    /// ```
    ///
    /// # Type Safety
    ///
    /// This method ensures compile-time correctness:
    /// - Route ID is automatically set from `T::ROUTE_ID`
    /// - Schema hash is automatically set from `T::SCHEMA_HASH`
    /// - Message is serialized with the correct game codec
    /// - Message ID is auto-incremented
    pub async fn send_message<T: kudel_protocol::GameMessage>(
        &mut self,
        session_id: SessionId,
        message: T,
    ) -> Result<(), ServerError> {
        // Default to ordered reliable delivery when reliability is enabled;
        // otherwise keep the legacy bare-RELIABLE flag behavior.
        let mode = if self.has_reliability(session_id) {
            ReliabilityMode::ReliableOrdered
        } else {
            ReliabilityMode::Reliable
        };
        self.send_game(session_id, message, mode, None).await
    }

    /// Sends a game message with an explicit reliability mode and TTL.
    ///
    /// The mode is encoded into the envelope flags. For reliable modes, when the
    /// connection has reliability, the message is tracked for retransmission
    /// until acknowledged. [`ReliabilityMode::Reliable`] gives up (then
    /// [`GameEvent::MessageDropped`]) once `ttl` elapses or
    /// [`max_retries`](kudel_protocol::ReliabilityConfig::max_retries) is used up,
    /// whichever comes first; other modes ignore both. QUIC has its own limit,
    /// `QuicConfig::reliable_ttl`.
    ///
    /// # Errors
    /// [`ServerError::NotJoined`] before [`GameEvent::PlayerConnected`].
    pub async fn send_message_with<T: kudel_protocol::GameMessage>(
        &mut self,
        session_id: SessionId,
        message: T,
        mode: ReliabilityMode,
        ttl: Duration,
    ) -> Result<(), ServerError> {
        self.send_game(session_id, message, mode, Some(ttl)).await
    }

    /// `ttl: None` leaves the choice to the reliability layer's configuration.
    async fn send_game<T: kudel_protocol::GameMessage>(
        &mut self,
        session_id: SessionId,
        message: T,
        mode: ReliabilityMode,
        ttl: Option<Duration>,
    ) -> Result<(), ServerError> {
        if self
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.guest_resume)
            && !self.guests.ready(session_id)
        {
            return Ok(());
        }

        // Get session state for codec and sequencing
        let session_state = self.sessions.get(&session_id).ok_or_else(|| {
            ServerError::InvalidMessage(format!("Session not found: {}", session_id))
        })?;
        if !self.can_exchange_game_messages(session_state) {
            return Err(ServerError::NotJoined(session_id));
        }

        // Serialize message using this session's game codec
        let payload_bytes = session_state.game_codec.encode(&message).map_err(|e| {
            ServerError::CodecError(format!("Failed to serialize game message: {}", e))
        })?;

        // Apply compression (zero-cost: NoCompressor inlines to no-op)
        let payload_bytes = self.compressor.compress(&payload_bytes).map_err(|e| {
            ServerError::CompressionError(format!("Failed to compress payload: {}", e))
        })?;

        // Apply encryption (zero-cost: NoEncryptor inlines to no-op)
        let payload_bytes = self.encryptor.encrypt(&payload_bytes).map_err(|e| {
            ServerError::EncryptionError(format!("Failed to encrypt payload: {}", e))
        })?;

        // Reliability mode bits + compression/encryption bits.
        let mut flags = mode.to_flags();
        if !matches!(self.compressor.compression_type(), CompressionType::None) {
            flags |= EnvelopeFlags::COMPRESSED;
        }
        if !matches!(self.encryptor.encryption_type(), EncryptionType::None) {
            flags |= EnvelopeFlags::ENCRYPTED;
        }

        // Assign a monotonic msg_id (legacy/unwrapped path); over a reliable link
        // the `ReliableServerLink` decorator reassigns the sequence number.
        let session_state = self.sessions.get_mut(&session_id).unwrap();
        let codec_id = session_state.game_codec.id();
        let msg_id = session_state.msg_id_counter;
        session_state.msg_id_counter = session_state.msg_id_counter.wrapping_add(1);

        let mut envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            codec_id,
            T::SCHEMA_HASH, // Automatic from GameMessage trait
            T::ROUTE_ID,    // Automatic from GameMessage trait
            msg_id,
            flags, // Include COMPRESSED and ENCRYPTED flags if applied
            payload_bytes,
        );
        envelope.ttl = ttl;

        self.outbox
            .push_back(TransportCommand::Send(SessionEnvelope::new(
                session_id, envelope,
            )));
        self.flush().await?;

        tracing::debug!(
            route_id = T::ROUTE_ID,
            schema_hash = format!("{:#018x}", T::SCHEMA_HASH),
            msg_id,
            session = %session_id,
            mode = ?mode,
            compressed = flags.contains(EnvelopeFlags::COMPRESSED),
            encrypted = flags.contains(EnvelopeFlags::ENCRYPTED),
            "Sent game message"
        );

        Ok(())
    }

    /// Sends a game message with guaranteed, ordered delivery (default TTL).
    pub async fn send_reliable<T: kudel_protocol::GameMessage>(
        &mut self,
        session_id: SessionId,
        message: T,
    ) -> Result<(), ServerError> {
        self.send_game(session_id, message, ReliabilityMode::ReliableOrdered, None)
            .await
    }

    /// Sends a game message fire-and-forget (no ACK, may be lost).
    pub async fn send_unreliable<T: kudel_protocol::GameMessage>(
        &mut self,
        session_id: SessionId,
        message: T,
    ) -> Result<(), ServerError> {
        self.send_game(session_id, message, ReliabilityMode::Unreliable, None)
            .await
    }

    /// Broadcasts a message to all connected clients with an explicit mode + TTL.
    pub async fn broadcast_with<T: kudel_protocol::GameMessage + Clone>(
        &mut self,
        message: T,
        mode: ReliabilityMode,
        ttl: Duration,
    ) -> Result<(), ServerError> {
        let sessions: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|(_, state)| self.can_exchange_game_messages(state))
            .map(|(id, _)| *id)
            .collect();
        for session_id in sessions {
            self.send_message_with(session_id, message.clone(), mode, ttl)
                .await?;
        }
        Ok(())
    }

    /// Sends a control message (HELLO_OK / AUTH_RESPONSE). Over a reliable link it
    /// is sent `ReliableOrdered` (the `ReliableServerLink` decorator assigns the
    /// control sequence number, tracks + ACKs it); otherwise a bare `RELIABLE` bit
    /// with `msg_id` 0 (the transport itself — TCP — guarantees delivery).
    fn send_reliable_control_message<T: serde::Serialize>(
        &mut self,
        session_id: SessionId,
        route_id: u16,
        message: &T,
    ) -> Result<(), ServerError> {
        let payload_bytes = self
            .control_codec
            .encode(message)
            .map_err(|e| ServerError::InvalidMessage(format!("Failed to serialize: {}", e)))?;

        let flags = if self.has_reliability(session_id) {
            ReliabilityMode::ReliableOrdered.to_flags()
        } else {
            EnvelopeFlags::RELIABLE
        };

        let envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            self.control_codec.id(),
            0,
            route_id,
            0, // control seq assigned by the ReliableServerLink decorator when present
            flags,
            payload_bytes,
        );

        self.outbox
            .push_back(TransportCommand::Send(SessionEnvelope::new(
                session_id, envelope,
            )));

        Ok(())
    }
}

/// Server errors
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("Failed to send envelope through channel")]
    ChannelSendError,

    #[error("The transport stopped")]
    TransportClosed,

    #[error("Invalid message: {0}")]
    InvalidMessage(String),

    /// The player has not finished connecting or, if required, logging in.
    #[error("Player {0} has not joined yet")]
    NotJoined(SessionId),

    #[error("Invalid state transition: {0}")]
    InvalidStateTransition(String),

    #[error("Codec error: {0}")]
    CodecError(String),

    #[error("Compression error: {0}")]
    CompressionError(String),

    #[error("Encryption error: {0}")]
    EncryptionError(String),

    #[error("Decompression error: {0}")]
    DecompressionError(String),

    #[error("Decryption error: {0}")]
    DecryptionError(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{commands, events, Commands, Events};
    use bytes::Bytes;
    use kudel_protocol::CloseReason;
    use kudel_protocol::{messages::routes, ConnectionState, Envelope, EnvelopeFlags};
    use std::time::Duration;

    impl Server {
        /// Ticks until there is an event or nothing is left to process.
        async fn turn(&mut self) -> Result<Option<GameEvent>, ServerError> {
            loop {
                let event = self.tick().await?;
                if event.is_some() || self.incoming_rx.is_empty() {
                    return Ok(event);
                }
            }
        }
    }

    /// Helper: Creates a test server with default config
    fn create_test_server() -> (Server<NoCompressor, NoEncryptor>, Events, Commands) {
        let (incoming_tx, incoming_rx) = events(10);
        let (outgoing_tx, outgoing_rx) = commands(10);
        let server = Server::new(incoming_rx, outgoing_tx);
        (server, incoming_tx, outgoing_rx)
    }

    /// Helper: Creates a reliability-enabled test server.
    fn create_reliable_test_server() -> (Server<NoCompressor, NoEncryptor>, Events, Commands) {
        let (incoming_tx, incoming_rx) = events(50);
        let (outgoing_tx, outgoing_rx) = commands(50);
        let config = ServerConfig {
            ..Default::default()
        };
        let server = Server::with_full_config(
            incoming_rx,
            outgoing_tx,
            CodecType::from_id(1).unwrap(),
            CodecType::from_id(1).unwrap(),
            config,
            None,
            None,
            NoCompressor,
            NoEncryptor,
        );
        (server, incoming_tx, outgoing_rx)
    }

    /// Helper: Creates a reliable (sequenced) HELLO envelope with the given reliability flag.
    fn create_hello_envelope_reliable(session_id: SessionId, reliability: bool) -> SessionEnvelope {
        use kudel_protocol::messages::Hello;
        use kudel_protocol::CURRENT_PROTOCOL_VERSION;

        let hello = Hello {
            guest_resume: false,
            protocol_version: CURRENT_PROTOCOL_VERSION,
            min_protocol_version: 1,
            codec_id: 1,
            schema_hash: 0,
            reliability,
        };
        let payload = serde_json::to_vec(&hello).unwrap();
        let envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1,
            0,
            routes::HELLO,
            1, // control seq
            ReliabilityMode::ReliableOrdered.to_flags(),
            Bytes::from(payload),
        );
        SessionEnvelope::new(session_id, envelope)
    }

    /// Helper: Creates a HELLO envelope
    fn create_hello_envelope(session_id: SessionId) -> SessionEnvelope {
        use kudel_protocol::messages::Hello;
        use kudel_protocol::CURRENT_PROTOCOL_VERSION;

        let hello = Hello {
            guest_resume: false,
            protocol_version: CURRENT_PROTOCOL_VERSION,
            min_protocol_version: 1,
            codec_id: 1, // JSON
            schema_hash: 0,
            reliability: false,
        };

        let payload = serde_json::to_vec(&hello).unwrap();
        let envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1, // JSON codec
            0,
            routes::HELLO,
            0,
            EnvelopeFlags::RELIABLE,
            Bytes::from(payload),
        );

        SessionEnvelope::new(session_id, envelope)
    }

    fn create_disconnect_envelope(session_id: SessionId) -> SessionEnvelope {
        let disconnect = Disconnect {
            reason: DisconnectReason::ClientRequested,
            message: "test disconnect".to_string(),
        };
        let payload = serde_json::to_vec(&disconnect).unwrap();
        let envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1,
            0,
            routes::DISCONNECT,
            0,
            EnvelopeFlags::RELIABLE,
            Bytes::from(payload),
        );
        SessionEnvelope::new(session_id, envelope)
    }

    #[tokio::test]
    async fn test_server_new() {
        let (_incoming_tx, incoming_rx) = events(10);
        let (outgoing_tx, _outgoing_rx) = commands(10);

        let server = Server::new(incoming_rx, outgoing_tx);

        // Server should start with no connected clients
        assert_eq!(server.client_count(), 0);
        assert!(server.get_active_sessions().is_empty());
    }

    #[test]
    fn default_session_limit_is_bounded() {
        assert_eq!(ServerConfig::default().max_concurrent_sessions, 1024);
    }

    #[tokio::test]
    async fn test_server_client_count() {
        let (mut server, incoming_tx, _outgoing_rx) = create_test_server();

        assert_eq!(server.client_count(), 0);

        // Simulate a client connecting via HELLO
        let session_id = SessionId::new_v4();
        let hello_envelope = create_hello_envelope(session_id);
        incoming_tx.send(hello_envelope).await.unwrap();

        // Process HELLO message
        let event = server.turn().await.unwrap();

        // Should emit PlayerConnected event
        assert!(matches!(event, Some(GameEvent::PlayerConnected(_))));
        assert_eq!(server.client_count(), 1);
    }

    #[tokio::test]
    async fn session_limit_rejects_new_client_and_reuses_released_slot() {
        let (incoming_tx, incoming_rx) = events(10);
        let (outgoing_tx, mut outgoing_rx) = commands(10);
        let config = ServerConfig {
            max_concurrent_sessions: 1,
            ..Default::default()
        };
        let mut server = Server::with_full_config(
            incoming_rx,
            outgoing_tx,
            CodecType::from_id(1).unwrap(),
            CodecType::from_id(1).unwrap(),
            config,
            None,
            None,
            NoCompressor,
            NoEncryptor,
        );

        let first = SessionId::new_v4();
        incoming_tx
            .send(create_hello_envelope(first))
            .await
            .unwrap();
        assert!(matches!(
            server.turn().await.unwrap(),
            Some(GameEvent::PlayerConnected(session_id)) if session_id == first
        ));
        assert_eq!(
            outgoing_rx.recv().await.unwrap().envelope.route_id,
            routes::HELLO_OK
        );

        let rejected = SessionId::new_v4();
        incoming_tx
            .send(create_hello_envelope(rejected))
            .await
            .unwrap();
        assert!(server.turn().await.unwrap().is_none());

        let hello_error = outgoing_rx.recv().await.unwrap();
        assert_eq!(hello_error.session_id, rejected);
        assert_eq!(hello_error.envelope.route_id, routes::HELLO_ERROR);
        let hello_error: HelloError = CodecType::from_id(1)
            .unwrap()
            .decode(&hello_error.envelope.payload)
            .unwrap();
        assert_eq!(hello_error.reason, ErrorReason::ServerFull);

        let disconnect = outgoing_rx.recv().await.unwrap();
        assert_eq!(disconnect.session_id, rejected);
        assert_eq!(disconnect.envelope.route_id, routes::DISCONNECT);
        let disconnect: Disconnect = CodecType::from_id(1)
            .unwrap()
            .decode(&disconnect.envelope.payload)
            .unwrap();
        assert_eq!(disconnect.reason, DisconnectReason::Overloaded);
        assert_eq!(server.client_count(), 1);
        assert!(server.get_session_state(rejected).is_none());

        incoming_tx
            .send(create_disconnect_envelope(first))
            .await
            .unwrap();
        assert!(matches!(
            server.turn().await.unwrap(),
            Some(GameEvent::PlayerDisconnected(session_id)) if session_id == first
        ));
        assert_eq!(server.client_count(), 0);

        incoming_tx
            .send(create_hello_envelope(rejected))
            .await
            .unwrap();
        assert!(matches!(
            server.turn().await.unwrap(),
            Some(GameEvent::PlayerConnected(session_id)) if session_id == rejected
        ));
        assert_eq!(server.client_count(), 1);
    }

    fn small_server(max_concurrent_sessions: usize) -> (Server, Events, Commands) {
        let (mut server, tx, rx) = create_test_server();
        server.config.max_concurrent_sessions = max_concurrent_sessions;
        (server, tx, rx)
    }

    #[tokio::test]
    async fn connection_without_hello_does_not_take_a_slot() {
        let (mut server, tx, mut rx) = small_server(1);
        let silent = SessionId::new_v4();
        tx.open(silent, PeerIdentity::Anonymous).await;
        let player = SessionId::new_v4();
        let event = tick_with(&mut server, &tx, create_hello_envelope(player)).await;
        assert!(matches!(event, Some(GameEvent::PlayerConnected(id)) if id == player));

        // A connection that leaves before HELLO is closed without further ado.
        while rx.0.try_recv().is_ok() {}
        tick_with(&mut server, &tx, create_disconnect_envelope(silent)).await;
        assert!(matches!(rx.0.try_recv(), Ok(TransportCommand::Close(id)) if id == silent));
        assert!(server.pending.is_empty());
    }

    #[tokio::test]
    async fn closed_connection_ends_the_session_once_and_for_good() {
        let (mut server, tx, mut rx) = create_test_server();
        let session = SessionId::new_v4();
        tick_with(&mut server, &tx, create_hello_envelope(session)).await;
        while rx.0.try_recv().is_ok() {}

        for reason in [CloseReason::TimedOut, CloseReason::PeerLeft] {
            let closed = TransportEvent::Closed {
                session_id: session,
                reason,
            };
            tx.0.send(closed).await.unwrap();
        }
        // Late messages, HELLO included, must not bring the session back.
        for late in [
            create_disconnect_envelope(session),
            create_hello_envelope(session),
        ] {
            tx.0.send(TransportEvent::Message(late)).await.unwrap();
        }
        let event = server.turn().await.unwrap();
        assert!(matches!(event, Some(GameEvent::PlayerDisconnected(id)) if id == session));
        assert!(server.turn().await.unwrap().is_none());
        assert_eq!(server.client_count(), 0);
        assert!(rx.0.try_recv().is_err(), "nobody is left to talk to");
    }

    #[tokio::test]
    async fn every_ended_session_is_closed_in_the_transport() {
        let (mut server, tx, mut rx) = create_test_server();
        let leaving = SessionId::new_v4();
        tick_with(&mut server, &tx, create_hello_envelope(leaving)).await;
        tick_with(&mut server, &tx, create_disconnect_envelope(leaving)).await;
        let kicked = SessionId::new_v4();
        tick_with(&mut server, &tx, create_hello_envelope(kicked)).await;
        server
            .disconnect_session(kicked, DisconnectReason::ClientRequested, "bye".into())
            .await
            .unwrap();

        let mut closed = Vec::new();
        while let Ok(command) = rx.0.try_recv() {
            match command {
                TransportCommand::Close(id) => closed.push(id),
                TransportCommand::Send(message) => assert!(!closed.contains(&message.session_id)),
            }
        }
        assert_eq!(closed, vec![leaving, kicked]);
    }

    #[tokio::test]
    async fn same_verified_player_replaces_the_old_session_even_when_full() {
        let (mut server, tx, mut rx) = small_server(1);
        let alice = PeerIdentity::verified("steam", "1");
        let (old, new) = (SessionId::new_v4(), SessionId::new_v4());
        for id in [old, new] {
            tx.open(id, alice.clone()).await;
            let hello = TransportEvent::Message(create_hello_envelope(id));
            tx.0.send(hello).await.unwrap();
        }
        let mut events = Vec::new();
        while let Some(event) = server.turn().await.unwrap() {
            events.push(event);
        }
        assert!(
            matches!(events[..], [
                GameEvent::PlayerConnected(a),
                GameEvent::PlayerDisconnected(b),
                GameEvent::PlayerConnected(c),
            ] if (a, b, c) == (old, old, new)),
            "{events:?}"
        );
        assert_eq!(server.peer_identity(new), Some(&alice));
        assert_eq!(server.peer_identity(old), None);

        let mut reasons = Vec::new();
        while let Ok(message) = rx.try_recv() {
            if message.envelope.route_id == routes::DISCONNECT {
                let text: Disconnect = serde_json::from_slice(&message.envelope.payload).unwrap();
                reasons.push((message.session_id, text.reason));
            }
        }
        assert_eq!(reasons, vec![(old, DisconnectReason::Replaced)]);

        // Somebody else still does not fit in.
        let bob = SessionId::new_v4();
        tx.open(bob, PeerIdentity::verified("steam", "2")).await;
        let hello = TransportEvent::Message(create_hello_envelope(bob));
        tx.0.send(hello).await.unwrap();
        assert!(server.turn().await.unwrap().is_none());
        assert_eq!(server.get_active_sessions(), vec![new]);
    }

    #[tokio::test]
    async fn outdated_client_cannot_kick_the_same_player() {
        let (mut server, tx, _rx) = small_server(1);
        let alice = PeerIdentity::verified("steam", "1");
        let (playing, outdated) = (SessionId::new_v4(), SessionId::new_v4());
        tx.open(playing, alice.clone()).await;
        let hello = TransportEvent::Message(create_hello_envelope(playing));
        tx.0.send(hello).await.unwrap();
        server.turn().await.unwrap();

        let mut message = create_hello_envelope(outdated);
        let mut hello: Hello = serde_json::from_slice(&message.envelope.payload).unwrap();
        (hello.protocol_version, hello.min_protocol_version) = (0x0100, 0x0100);
        message.envelope.payload = serde_json::to_vec(&hello).unwrap().into();
        tx.open(outdated, alice).await;
        tx.0.send(TransportEvent::Message(message)).await.unwrap();
        assert!(server.turn().await.unwrap().is_none());
        assert_eq!(server.get_active_sessions(), vec![playing]);
    }

    #[tokio::test]
    async fn anonymous_players_never_replace_each_other() {
        let (mut server, tx, _rx) = create_test_server();
        for _ in 0..2 {
            tick_with(&mut server, &tx, create_hello_envelope(SessionId::new_v4())).await;
        }
        assert_eq!(server.client_count(), 2);
    }

    #[tokio::test]
    async fn game_decides_who_may_join() {
        let (mut server, tx, mut rx) = create_test_server();
        server.set_admission(|player| match player {
            PeerIdentity::Verified { .. } => Ok(()),
            _ => Err("Friends only".into()),
        });
        let stranger = SessionId::new_v4();
        assert!(tick_with(&mut server, &tx, create_hello_envelope(stranger))
            .await
            .is_none());
        assert_eq!(server.client_count(), 0);
        let answer = rx.try_recv().unwrap();
        let error: HelloError = serde_json::from_slice(&answer.envelope.payload).unwrap();
        assert_eq!(error.reason, ErrorReason::Refused);
        assert_eq!(error.message, "Friends only");
    }

    /// Answers only when told to, and rejects everybody.
    struct SlowAuth(Arc<tokio::sync::Notify>);

    #[async_trait::async_trait]
    impl AuthProvider for SlowAuth {
        async fn authenticate(&self, _: &str, _: &[u8]) -> kudel_protocol::Result<AuthResult> {
            self.0.notified().await;
            Ok(AuthResult::Failure {
                error_message: "no".into(),
            })
        }
        fn supported_methods(&self) -> Vec<String> {
            vec!["slow".into()]
        }
    }

    #[tokio::test]
    async fn slow_authentication_does_not_hold_up_others() {
        let (mut server, tx, mut rx) = create_test_server();
        let answer = Arc::new(tokio::sync::Notify::new());
        server.auth_provider = Some(Arc::new(SlowAuth(answer.clone())));
        server.config.auth_required = true;

        let slow = SessionId::new_v4();
        tick_with(&mut server, &tx, create_hello_envelope(slow)).await;
        let mut request = create_hello_envelope(slow);
        request.envelope.route_id = routes::AUTH_REQUEST;
        let body = AuthRequest {
            method: "slow".into(),
            credentials: vec![],
        };
        request.envelope.payload = serde_json::to_vec(&body).unwrap().into();
        tick_with(&mut server, &tx, request).await;

        let other = SessionId::new_v4();
        tick_with(&mut server, &tx, create_hello_envelope(other)).await;
        assert!(server.sessions[&other].state.is_connected());

        while rx.0.try_recv().is_ok() {}
        answer.notify_one();
        while server.client_count() == 2 {
            server.tick().await.unwrap();
        }
        let answer = rx.try_recv().unwrap().envelope;
        assert_eq!(answer.route_id, routes::AUTH_RESPONSE);
        // Either of the two can get lost, so both have the reason.
        let end = rx.try_recv().unwrap().envelope;
        assert_eq!(end.route_id, routes::DISCONNECT);
        let end: Disconnect = serde_json::from_slice(&end.payload).unwrap();
        assert_eq!(end.reason, DisconnectReason::AuthenticationFailed);
        assert_eq!(end.message, "no");
        assert!(matches!(rx.0.try_recv(), Ok(TransportCommand::Close(id)) if id == slow));
    }

    fn auth_request(session: SessionId) -> SessionEnvelope {
        let body = AuthRequest {
            method: "mock".into(),
            credentials: vec![],
        };
        let mut request = create_hello_envelope(session);
        request.envelope.route_id = routes::AUTH_REQUEST;
        request.envelope.payload = serde_json::to_vec(&body).unwrap().into();
        request
    }

    fn game_message(session: SessionId) -> SessionEnvelope {
        let mut message = create_hello_envelope(session);
        message.envelope.route_id = 100;
        message.envelope.msg_id = 1;
        message
    }

    #[derive(Clone, serde::Serialize, serde::Deserialize)]
    struct Hi;

    impl kudel_protocol::GameMessage for Hi {
        const ROUTE_ID: u16 = 100;
        const SCHEMA_HASH: u64 = 1;
    }

    /// Game messages the server has sent so far.
    fn game_messages_sent(rx: &mut Commands) -> usize {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|m| m.envelope.route_id == 100)
            .count()
    }

    #[tokio::test]
    async fn player_joins_only_after_a_required_login() {
        use kudel_protocol::auth::MockAuthProvider;
        let (mut server, tx, mut rx) = create_test_server();
        server.auth_provider = Some(Arc::new(MockAuthProvider));
        server.config.auth_required = true;
        let ttl = Duration::from_secs(1);

        let session = SessionId::new_v4();
        let event = tick_with(&mut server, &tx, create_hello_envelope(session)).await;
        assert!(event.is_none(), "{event:?}");
        let event = tick_with(&mut server, &tx, game_message(session)).await;
        assert!(event.is_none(), "{event:?}");
        server.broadcast(Hi).await.unwrap();
        let mode = ReliabilityMode::Reliable;
        server.broadcast_with(Hi, mode, ttl).await.unwrap();
        for sent in [
            server.send_message(session, Hi).await,
            server.send_reliable(session, Hi).await,
            server.send_unreliable(session, Hi).await,
            server.send_message_with(session, Hi, mode, ttl).await,
        ] {
            assert!(matches!(sent, Err(ServerError::NotJoined(id)) if id == session));
        }
        assert_eq!(game_messages_sent(&mut rx), 0);

        tx.send(auth_request(session)).await.unwrap();
        let event = loop {
            if let Some(event) = server.tick().await.unwrap() {
                break event;
            }
        };
        assert!(matches!(event, GameEvent::PlayerConnected(id) if id == session));
        server.broadcast(Hi).await.unwrap();
        server.send_message(session, Hi).await.unwrap();
        assert_eq!(game_messages_sent(&mut rx), 2);
        let event = tick_with(&mut server, &tx, create_disconnect_envelope(session)).await;
        assert!(matches!(event, Some(GameEvent::PlayerDisconnected(id)) if id == session));

        // Someone who leaves without logging in was never there for the game.
        let stranger = SessionId::new_v4();
        tick_with(&mut server, &tx, create_hello_envelope(stranger)).await;
        let event = tick_with(&mut server, &tx, create_disconnect_envelope(stranger)).await;
        assert!(event.is_none(), "{event:?}");
        assert_eq!(server.client_count(), 0);
    }

    #[tokio::test]
    async fn optional_login_does_not_interrupt_the_game() {
        let (mut server, tx, mut rx) = create_test_server();
        server.auth_provider = Some(Arc::new(HangingAuth(Arc::new(()))));
        let session = SessionId::new_v4();
        let event = tick_with(&mut server, &tx, create_hello_envelope(session)).await;
        assert!(matches!(event, Some(GameEvent::PlayerConnected(_))));
        tick_with(&mut server, &tx, auth_request(session)).await;
        assert_eq!(
            server.sessions[&session].state,
            ConnectionState::AuthPending
        );

        let event = tick_with(&mut server, &tx, game_message(session)).await;
        assert!(matches!(event, Some(GameEvent::GameMessage { .. })));
        server.broadcast(Hi).await.unwrap();
        server.send_message(session, Hi).await.unwrap();
        assert_eq!(game_messages_sent(&mut rx), 2);
        let event = tick_with(&mut server, &tx, create_disconnect_envelope(session)).await;
        assert!(matches!(event, Some(GameEvent::PlayerDisconnected(_))));
    }

    /// Without a provider the connection stays open, so the answer must not get lost.
    #[tokio::test]
    async fn unsupported_login_is_answered_reliably() {
        let (mut server, tx, mut rx) = create_test_server();
        let session = SessionId::new_v4();
        tx.open(session, PeerIdentity::Anonymous).await;
        server.turn().await.unwrap();
        tick_with(&mut server, &tx, create_hello_envelope(session)).await;
        server.sessions.get_mut(&session).unwrap().reliability = ReliabilitySupport::On;
        while rx.try_recv().is_ok() {}
        tick_with(&mut server, &tx, auth_request(session)).await;
        let answer = rx.try_recv().unwrap().envelope;
        assert_eq!(answer.route_id, routes::AUTH_RESPONSE);
        assert_eq!(
            ReliabilityMode::from_flags(answer.flags),
            ReliabilityMode::ReliableOrdered
        );
    }

    /// Never answers. The counter shows how many calls are still running.
    struct HangingAuth(Arc<()>);

    #[async_trait::async_trait]
    impl AuthProvider for HangingAuth {
        async fn authenticate(&self, _: &str, _: &[u8]) -> kudel_protocol::Result<AuthResult> {
            let _running = self.0.clone();
            std::future::pending().await
        }
        fn supported_methods(&self) -> Vec<String> {
            vec!["hanging".into()]
        }
    }

    /// A server with a player whose authentication hangs.
    async fn hanging_auth(timeout: Duration) -> (Server, Events, Commands, SessionId, Arc<()>) {
        let (mut server, tx, rx) = create_test_server();
        let calls = Arc::new(());
        server.auth_provider = Some(Arc::new(HangingAuth(calls.clone())));
        server.config.auth_required = true;
        server.config.auth_timeout = timeout;
        let session = SessionId::new_v4();
        tick_with(&mut server, &tx, create_hello_envelope(session)).await;
        let mut request = create_hello_envelope(session);
        request.envelope.route_id = routes::AUTH_REQUEST;
        let body = AuthRequest {
            method: "hanging".into(),
            credentials: vec![],
        };
        request.envelope.payload = serde_json::to_vec(&body).unwrap().into();
        tick_with(&mut server, &tx, request).await;
        // One for the test, one for the provider, one for the call.
        while Arc::strong_count(&calls) < 3 {
            tokio::task::yield_now().await;
        }
        (server, tx, rx, session, calls)
    }

    async fn no_calls_left(calls: &Arc<()>, expected: usize) {
        let stopped = async {
            while Arc::strong_count(calls) > expected {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), stopped)
            .await
            .expect("the authentication task is still running");
    }

    #[tokio::test]
    async fn authentication_ends_with_its_session_and_with_the_server() {
        let minute = Duration::from_secs(60);
        let (mut server, tx, _rx, session, calls) = hanging_auth(minute).await;
        tick_with(&mut server, &tx, create_disconnect_envelope(session)).await;
        no_calls_left(&calls, 2).await;

        let (server, _tx, _rx, _, calls) = hanging_auth(minute).await;
        drop(server);
        no_calls_left(&calls, 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_authentication_frees_the_slot_in_time() {
        let (mut server, _tx, mut rx, session, calls) =
            hanging_auth(Duration::from_millis(10)).await;
        while rx.0.try_recv().is_ok() {}
        let rejected = async {
            while server.client_count() > 0 {
                server.tick().await.unwrap();
            }
        };
        tokio::time::timeout(Duration::from_millis(50), rejected)
            .await
            .unwrap();
        assert_eq!(
            rx.try_recv().unwrap().envelope.route_id,
            routes::AUTH_RESPONSE
        );
        let disconnect: Disconnect =
            serde_json::from_slice(&rx.try_recv().unwrap().envelope.payload).unwrap();
        assert_eq!(disconnect.reason, DisconnectReason::AuthenticationFailed);
        assert!(matches!(rx.0.try_recv(), Ok(TransportCommand::Close(id)) if id == session));
        no_calls_left(&calls, 2).await;
    }

    struct LateSuccess;

    #[async_trait::async_trait]
    impl AuthProvider for LateSuccess {
        async fn authenticate(&self, _: &str, _: &[u8]) -> kudel_protocol::Result<AuthResult> {
            tokio::time::sleep(Duration::from_millis(75)).await;
            Ok(AuthResult::Success {
                session_id: "late".into(),
            })
        }

        fn supported_methods(&self) -> Vec<String> {
            vec!["slow".into()]
        }
    }

    #[tokio::test(start_paused = true)]
    async fn late_auth_success_cannot_authorize_before_the_next_periodic_tick() {
        let (mut server, tx, mut rx) = create_test_server();
        server.auth_provider = Some(Arc::new(LateSuccess));
        server.config.auth_required = true;
        server.config.auth_timeout = Duration::from_millis(10);
        let session = SessionId::new_v4();
        tick_with(&mut server, &tx, create_hello_envelope(session)).await;
        assert_eq!(rx.try_recv().unwrap().envelope.route_id, routes::HELLO_OK);
        let mut request = create_hello_envelope(session);
        request.envelope.route_id = routes::AUTH_REQUEST;
        request.envelope.payload = server
            .control_codec
            .encode(&AuthRequest {
                method: "slow".into(),
                credentials: vec![],
            })
            .unwrap();
        tick_with(&mut server, &tx, request).await;
        while rx.0.is_empty() {
            server.tick().await.unwrap();
        }
        let reply = rx.try_recv().unwrap().envelope;
        assert_eq!(reply.route_id, routes::AUTH_RESPONSE);
        assert!(
            !server
                .control_codec
                .decode::<AuthResponse>(&reply.payload)
                .unwrap()
                .success
        );
        assert_eq!(server.client_count(), 0);
        assert_eq!(rx.try_recv().unwrap().envelope.route_id, routes::DISCONNECT);
        assert!(matches!(rx.0.try_recv(), Ok(TransportCommand::Close(id)) if id == session));
    }

    #[tokio::test]
    async fn refused_resume_leaves_no_session_behind() {
        let (mut server, tx, mut rx) = small_server(1);
        let alice = PeerIdentity::verified("steam", "1");
        for _ in 0..3 {
            let session = SessionId::new_v4();
            let mut message = create_hello_envelope(session);
            let mut hello: Hello = serde_json::from_slice(&message.envelope.payload).unwrap();
            hello.guest_resume = true;
            message.envelope.payload = serde_json::to_vec(&hello).unwrap().into();
            tx.open(session, alice.clone()).await;
            tx.0.send(TransportEvent::Message(message)).await.unwrap();
            assert!(server.turn().await.unwrap().is_none());
            assert_eq!(server.client_count(), 0);
            let answer = rx.try_recv().unwrap();
            assert_eq!(answer.envelope.route_id, routes::RESUME_ERROR);
            assert_eq!(rx.try_recv().unwrap().envelope.route_id, routes::DISCONNECT);
            assert!(matches!(rx.0.try_recv(), Ok(TransportCommand::Close(id)) if id == session));
        }
    }

    #[tokio::test]
    async fn each_connection_has_its_own_reliability() {
        let (mut server, tx, mut rx) = create_test_server();
        let cases = [
            (ReliabilitySupport::Off, false, true),
            (ReliabilitySupport::Off, true, false),
            (ReliabilitySupport::On, true, true),
            (ReliabilitySupport::On, false, false),
            (ReliabilitySupport::ClientChoice, false, true),
            (ReliabilitySupport::ClientChoice, true, true),
        ];
        for (support, client, accepted) in cases {
            let session_id = SessionId::new_v4();
            let opened = TransportEvent::Opened {
                session_id,
                identity: PeerIdentity::Anonymous,
                reliability: support,
            };
            tx.0.send(opened).await.unwrap();
            let hello = create_hello_envelope_reliable(session_id, client);
            tx.0.send(TransportEvent::Message(hello)).await.unwrap();
            let joined = server.turn().await.unwrap().is_some();
            assert_eq!(joined, accepted, "{support:?}, client: {client}");
            let answer = rx.try_recv().unwrap().envelope;
            if accepted {
                let hello_ok: HelloOk = serde_json::from_slice(&answer.payload).unwrap();
                assert_eq!(hello_ok.reliability, client);
                let ordered = ReliabilityMode::ReliableOrdered.to_flags();
                assert_eq!(answer.flags == ordered, client);
            } else {
                let error: HelloError = serde_json::from_slice(&answer.payload).unwrap();
                assert_eq!(error.reason, ErrorReason::ReliabilityMismatch);
            }
            while rx.0.try_recv().is_ok() {}
        }
    }

    #[tokio::test]
    async fn old_clients_get_reasons_they_can_read() {
        let old_hello = |session| {
            let mut message = create_hello_envelope(session);
            let mut hello: Hello = serde_json::from_slice(&message.envelope.payload).unwrap();
            (hello.protocol_version, hello.min_protocol_version) = (0x0200, 0x0200);
            message.envelope.payload = serde_json::to_vec(&hello).unwrap().into();
            TransportEvent::Message(message)
        };
        let (mut server, tx, mut rx) = create_test_server();
        for _ in 0..2 {
            let session = SessionId::new_v4();
            tx.open(session, PeerIdentity::verified("steam", "1")).await;
            tx.0.send(old_hello(session)).await.unwrap();
            while server.turn().await.unwrap().is_some() {}
        }
        let mut disconnects = Vec::new();
        while let Ok(message) = rx.try_recv() {
            if message.envelope.route_id == routes::DISCONNECT {
                let text: Disconnect = serde_json::from_slice(&message.envelope.payload).unwrap();
                disconnects.push(text.reason);
            }
        }
        assert_eq!(disconnects, [DisconnectReason::ClientRequested]);

        server.set_admission(|_| Err("Friends only".into()));
        let session = SessionId::new_v4();
        tx.open(session, PeerIdentity::Anonymous).await;
        tx.0.send(old_hello(session)).await.unwrap();
        server.turn().await.unwrap();
        let answer = rx.try_recv().unwrap();
        let error: HelloError = serde_json::from_slice(&answer.envelope.payload).unwrap();
        assert_eq!(error.reason, ErrorReason::VersionMismatch);
        assert_eq!(error.message, "Friends only");
    }

    #[tokio::test]
    async fn cancelled_tick_loses_nothing() {
        let (tx, incoming_rx) = events(10);
        let (outgoing_tx, mut rx) = commands(1);
        let mut server = Server::new(incoming_rx, outgoing_tx.clone());
        // The transport is stuck, so the answer to HELLO has nowhere to go.
        let filler = TransportCommand::Close(SessionId::nil());
        outgoing_tx.send(filler).await.unwrap();
        let session = SessionId::new_v4();
        tx.send(create_hello_envelope(session)).await.unwrap();
        for _ in 0..5 {
            let tick = tokio::time::timeout(Duration::from_millis(20), server.tick());
            assert!(!matches!(tick.await, Ok(Ok(Some(_)))) || server.client_count() == 1);
        }

        assert!(matches!(rx.0.try_recv(), Ok(TransportCommand::Close(_))));
        let mut server = server;
        tokio::spawn(async move {
            loop {
                server.tick().await.unwrap();
            }
        });
        let answer = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert_eq!(answer.unwrap().unwrap().envelope.route_id, routes::HELLO_OK);
    }

    #[tokio::test]
    async fn server_keeps_reading_while_the_transport_is_full() {
        // The transport refuses to take commands until its own events are read.
        let (tx, incoming_rx) = events(1);
        let (outgoing_tx, mut rx) = commands(1);
        let mut server = Server::new(incoming_rx, outgoing_tx);
        let transport = async {
            for _ in 0..50 {
                tx.send(create_hello_envelope(SessionId::new_v4()))
                    .await
                    .unwrap();
            }
            for _ in 0..50 {
                rx.recv().await.unwrap();
            }
        };
        let ticking = async {
            loop {
                server.tick().await.unwrap();
            }
        };
        tokio::select! {
            () = transport => {}
            () = ticking => {}
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("deadlock"),
        }
    }

    #[tokio::test]
    async fn test_server_get_active_sessions() {
        let (mut server, incoming_tx, _outgoing_rx) = create_test_server();

        let session1 = SessionId::new_v4();
        let session2 = SessionId::new_v4();

        // Connect two clients
        incoming_tx
            .send(create_hello_envelope(session1))
            .await
            .unwrap();
        incoming_tx
            .send(create_hello_envelope(session2))
            .await
            .unwrap();

        // Process both HELLO messages
        server.turn().await.unwrap();
        server.turn().await.unwrap();

        let active_sessions = server.get_active_sessions();
        assert_eq!(active_sessions.len(), 2);
        assert!(active_sessions.contains(&session1));
        assert!(active_sessions.contains(&session2));
    }

    #[tokio::test]
    async fn test_server_session_state() {
        let (mut server, incoming_tx, _outgoing_rx) = create_test_server();

        let session_id = SessionId::new_v4();

        // Before HELLO, session doesn't exist
        assert!(server.get_session_state(session_id).is_none());

        // Send HELLO
        incoming_tx
            .send(create_hello_envelope(session_id))
            .await
            .unwrap();
        server.turn().await.unwrap();

        // After HELLO, session should be in Connected state
        let state = server.get_session_state(session_id);
        assert!(state.is_some());
        assert_eq!(state.unwrap(), ConnectionState::Connected);
    }

    #[tokio::test]
    async fn stopped_transport_is_reported() {
        let (mut server, tx, _rx) = create_test_server();
        drop(tx);
        let error = loop {
            if let Err(error) = server.tick().await {
                break error;
            }
        };
        assert!(matches!(error, ServerError::TransportClosed));
    }

    #[tokio::test]
    async fn test_server_hello_flow() {
        let (mut server, incoming_tx, mut outgoing_rx) = create_test_server();

        let session_id = SessionId::new_v4();

        // Send HELLO
        incoming_tx
            .send(create_hello_envelope(session_id))
            .await
            .unwrap();

        // Process HELLO - should return PlayerConnected event
        let event = server.turn().await.unwrap();
        assert!(matches!(
            event,
            Some(GameEvent::PlayerConnected(sid)) if sid == session_id
        ));

        // Server should send HELLO_OK back
        let response = outgoing_rx.try_recv();
        assert!(response.is_ok());
        let response_envelope = response.unwrap();
        assert_eq!(response_envelope.session_id, session_id);
        assert_eq!(response_envelope.envelope.route_id, routes::HELLO_OK);
    }

    /// Sends one control message and returns the event `tick()` produced for it.
    async fn tick_with(
        server: &mut Server,
        tx: &Events,
        message: SessionEnvelope,
    ) -> Option<GameEvent> {
        tx.send(message).await.unwrap();
        loop {
            // Skip the periodic tick, which may win the race.
            let event = server
                .turn()
                .await
                .expect("one session must not stop the server");
            if event.is_some() || tx.is_empty() {
                return event;
            }
        }
    }

    #[tokio::test]
    async fn malformed_control_message_only_disconnects_its_sender() {
        let mut bad_codec = create_hello_envelope(SessionId::nil());
        let mut hello: serde_json::Value =
            serde_json::from_slice(&bad_codec.envelope.payload).unwrap();
        hello["codec_id"] = 200.into();
        bad_codec.envelope.payload = serde_json::to_vec(&hello).unwrap().into();

        let garbage = |route| {
            let mut message = create_hello_envelope(SessionId::nil());
            message.envelope.route_id = route;
            message.envelope.payload = Bytes::from_static(b"garbage");
            message
        };
        // (message, whether it comes after a successful handshake)
        let cases = [
            (garbage(routes::HELLO), false),
            (bad_codec, false),
            (garbage(routes::PING), true),
            (garbage(routes::PONG), true),
            (garbage(routes::AUTH_REQUEST), true),
            (garbage(routes::DISCONNECT), true),
        ];
        for (mut message, connected) in cases {
            let route = message.envelope.route_id;
            let (mut server, tx, mut outgoing_rx) = create_test_server();
            let healthy = SessionId::new_v4();
            tick_with(&mut server, &tx, create_hello_envelope(healthy)).await;

            let bad = SessionId::new_v4();
            if connected {
                tick_with(&mut server, &tx, create_hello_envelope(bad)).await;
            }
            message.session_id = bad;
            let event = tick_with(&mut server, &tx, message).await;

            assert_eq!(
                matches!(event, Some(GameEvent::PlayerDisconnected(id)) if id == bad),
                connected,
                "route {route}"
            );
            assert_eq!(server.get_active_sessions(), vec![healthy], "route {route}");
            let mut last = None;
            while let Ok(message) = outgoing_rx.try_recv() {
                last = Some(message);
            }
            let last = last.unwrap();
            assert_eq!(last.session_id, bad);
            let reason: Disconnect = serde_json::from_slice(&last.envelope.payload).unwrap();
            assert_eq!(reason.reason, DisconnectReason::ProtocolViolation);
        }
    }

    #[tokio::test]
    async fn rejected_hello_frees_its_slot() {
        let old_version = |hello: &mut Hello| {
            hello.protocol_version = 0x0100;
            hello.min_protocol_version = 0x0100;
        };
        let other_schema = |hello: &mut Hello| hello.schema_hash = 1;
        let edits = [
            (old_version as fn(&mut Hello), ErrorReason::VersionMismatch),
            (other_schema, ErrorReason::SchemaMismatch),
        ];
        for (edit, reason) in edits {
            let (mut server, tx, mut outgoing_rx) = create_test_server();
            let mut registry = MessageRegistry::new();
            registry.register::<SchemaProbe>();
            server.message_registry = Some(registry);

            let session = SessionId::new_v4();
            let mut message = create_hello_envelope(session);
            let codec = CodecType::from_id(1).unwrap();
            let mut hello: Hello = codec.decode(&message.envelope.payload).unwrap();
            edit(&mut hello);
            message.envelope.payload = codec.encode(&hello).unwrap();
            assert!(tick_with(&mut server, &tx, message).await.is_none());

            assert_eq!(server.client_count(), 0, "{reason:?} must free the slot");
            let error = outgoing_rx.try_recv().unwrap();
            assert_eq!(error.envelope.route_id, routes::HELLO_ERROR);
            let error: HelloError = codec.decode(&error.envelope.payload).unwrap();
            assert_eq!(error.reason, reason);
            let last = outgoing_rx.try_recv().unwrap();
            assert_eq!(last.envelope.route_id, routes::DISCONNECT);
        }
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct SchemaProbe;
    impl kudel_protocol::GameMessage for SchemaProbe {
        const ROUTE_ID: u16 = 100;
        const SCHEMA_HASH: u64 = 42;
    }

    #[tokio::test]
    async fn repeated_hello_is_ignored() {
        let (mut server, tx, _outgoing_rx) = create_test_server();
        let session = SessionId::new_v4();
        let first = tick_with(&mut server, &tx, create_hello_envelope(session)).await;
        assert!(matches!(first, Some(GameEvent::PlayerConnected(_))));
        let second = tick_with(&mut server, &tx, create_hello_envelope(session)).await;
        assert!(second.is_none());
        assert_eq!(server.client_count(), 1);
    }

    #[tokio::test]
    async fn dead_transport_is_still_reported() {
        let (mut server, tx, outgoing_rx) = create_test_server();
        drop(outgoing_rx);
        tx.send(create_hello_envelope(SessionId::new_v4()))
            .await
            .unwrap();
        let error = loop {
            if let Err(error) = server.turn().await {
                break error;
            }
        };
        assert!(matches!(error, ServerError::ChannelSendError));
    }

    #[tokio::test]
    async fn test_server_disconnect_session() {
        let (mut server, incoming_tx, mut outgoing_rx) = create_test_server();

        let session_id = SessionId::new_v4();

        // Connect client
        incoming_tx
            .send(create_hello_envelope(session_id))
            .await
            .unwrap();
        server.turn().await.unwrap();

        assert_eq!(server.client_count(), 1);

        // Drain HELLO_OK message from outgoing channel
        let _ = outgoing_rx.try_recv();

        // Disconnect the session
        server
            .disconnect_session(
                session_id,
                DisconnectReason::ServerShutdown,
                "Test disconnect".to_string(),
            )
            .await
            .unwrap();

        // Session should be removed
        assert_eq!(server.client_count(), 0);

        // Server should send DISCONNECT message
        let disconnect_msg = outgoing_rx.try_recv();
        assert!(disconnect_msg.is_ok());
        assert_eq!(
            disconnect_msg.unwrap().envelope.route_id,
            routes::DISCONNECT
        );
    }

    #[tokio::test]
    async fn test_server_game_message_event() {
        let (mut server, incoming_tx, _outgoing_rx) = create_test_server();

        let session_id = SessionId::new_v4();

        // Connect client first
        incoming_tx
            .send(create_hello_envelope(session_id))
            .await
            .unwrap();
        server.turn().await.unwrap();

        // Send a game message (route_id >= 100)
        let game_envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1, // JSON
            0,
            100, // Game message route
            1,   // msg_id
            EnvelopeFlags::RELIABLE,
            Bytes::from_static(b"test game message"),
        );

        incoming_tx
            .send(SessionEnvelope::new(session_id, game_envelope))
            .await
            .unwrap();

        // Process game message
        let event = server.turn().await.unwrap();

        // Should emit GameMessage event
        assert!(matches!(
            event,
            Some(GameEvent::GameMessage { session_id: sid, .. }) if sid == session_id
        ));
    }

    #[tokio::test]
    async fn test_server_hello_timeout() {
        let (incoming_tx, incoming_rx) = events(10);
        let (outgoing_tx, mut outgoing_rx) = commands(10);

        // Create config with very short HELLO timeout
        let config = ServerConfig {
            hello_timeout: Duration::from_millis(10),
            ..Default::default()
        };

        let mut server = Server::with_full_config(
            incoming_rx,
            outgoing_tx,
            CodecType::from_id(1).unwrap(),
            CodecType::from_id(1).unwrap(),
            config,
            None,
            None,
            NoCompressor,
            NoEncryptor,
        );

        let session_id = SessionId::new_v4();
        incoming_tx.open(session_id, PeerIdentity::Anonymous).await;
        server.turn().await.unwrap();
        assert_eq!(server.pending.len(), 1);

        // Wait for timeout + periodic check
        tokio::time::sleep(Duration::from_millis(1100)).await;

        // Process periodic tasks (should remove timed-out session)
        let event = server.turn().await.unwrap();

        assert!(server.pending.is_empty());
        assert!(event.is_none(), "the player never joined: {event:?}");

        // Timeout cleanup must flow down to transport/reliability layers.
        let session_envelope = outgoing_rx.try_recv().expect("timeout DISCONNECT");
        assert_eq!(session_envelope.session_id, session_id);
        assert_eq!(session_envelope.envelope.route_id, routes::DISCONNECT);
        let disconnect: Disconnect = CodecType::from_id(1)
            .unwrap()
            .decode(&session_envelope.envelope.payload)
            .unwrap();
        assert_eq!(disconnect.reason, DisconnectReason::Timeout);
    }

    #[tokio::test]
    async fn test_server_get_session_rtt() {
        let (mut server, incoming_tx, _outgoing_rx) = create_test_server();

        let session_id = SessionId::new_v4();

        // Connect client
        incoming_tx
            .send(create_hello_envelope(session_id))
            .await
            .unwrap();
        server.turn().await.unwrap();

        // Initially no RTT measured
        assert!(server.get_session_rtt(session_id).is_none());

        // Simulate PONG response (sets RTT)
        use kudel_protocol::messages::Pong;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            - 50; // 50ms ago

        let pong = Pong { timestamp };
        let pong_payload = serde_json::to_vec(&pong).unwrap();
        let pong_envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1,
            0,
            routes::PONG,
            0,
            EnvelopeFlags::RELIABLE,
            Bytes::from(pong_payload),
        );

        incoming_tx
            .send(SessionEnvelope::new(session_id, pong_envelope))
            .await
            .unwrap();
        server.turn().await.unwrap();

        // Now RTT should be measured
        let rtt = server.get_session_rtt(session_id);
        assert!(rtt.is_some());
        assert!(rtt.unwrap().as_millis() >= 45); // Approximately 50ms
    }

    // Fix #4: handshake must be rejected when reliability config disagrees.
    #[tokio::test]
    async fn hello_reliability_mismatch_is_rejected() {
        let (mut server, incoming_tx, mut outgoing_rx) = create_reliable_test_server();
        let session_id = SessionId::new_v4();

        // Client claims reliability=false, but its transport provides it.
        let opened = TransportEvent::Opened {
            session_id,
            identity: PeerIdentity::Anonymous,
            reliability: ReliabilitySupport::On,
        };
        incoming_tx.0.send(opened).await.unwrap();
        let hello = create_hello_envelope_reliable(session_id, false);
        incoming_tx
            .0
            .send(TransportEvent::Message(hello))
            .await
            .unwrap();
        server.turn().await.unwrap();

        // Server should reply HELLO_ERROR and drop the session.
        let se = tokio::time::timeout(Duration::from_secs(1), outgoing_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(se.envelope.route_id, routes::HELLO_ERROR);
        let err: HelloError = CodecType::from_id(1)
            .unwrap()
            .decode(&se.envelope.payload)
            .unwrap();
        assert_eq!(err.reason, ErrorReason::ReliabilityMismatch);
        assert_eq!(server.client_count(), 0);
    }

    // Fix #2: best-effort control (PING) must NOT be routed through the reliability
    // receiver, i.e. it must not generate an ACK.
    #[tokio::test]
    async fn ping_does_not_generate_ack() {
        use std::sync::Mutex;

        let (mut server, incoming_tx, mut outgoing_rx) = create_reliable_test_server();
        let session_id = SessionId::new_v4();

        // Complete a matching reliable handshake.
        incoming_tx
            .send(create_hello_envelope_reliable(session_id, true))
            .await
            .unwrap();

        let seen: Arc<Mutex<Vec<u16>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_drain = seen.clone();
        tokio::spawn(async move {
            while let Some(se) = outgoing_rx.recv().await {
                seen_drain.lock().unwrap().push(se.envelope.route_id);
            }
        });
        let server_task = tokio::spawn(async move {
            loop {
                if server.turn().await.is_err() {
                    break;
                }
            }
        });

        // Let the handshake + its (legitimate) HELLO ACK flush, then ignore them.
        tokio::time::sleep(Duration::from_millis(120)).await;
        seen.lock().unwrap().clear();

        // Send a best-effort PING (bare RELIABLE, msg_id 0, not SEQUENCED).
        let ping = Ping { timestamp: 1 };
        let ping_env = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1,
            0,
            routes::PING,
            0,
            EnvelopeFlags::RELIABLE,
            Bytes::from(serde_json::to_vec(&ping).unwrap()),
        );
        incoming_tx
            .send(SessionEnvelope::new(session_id, ping_env))
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(120)).await;
        let routes_seen = seen.lock().unwrap().clone();
        server_task.abort();

        assert!(
            routes_seen.contains(&routes::PONG),
            "server should answer PING with PONG, saw {:?}",
            routes_seen
        );
        assert!(
            !routes_seen.contains(&routes::ACK),
            "best-effort PING must NOT generate an ACK, saw {:?}",
            routes_seen
        );
    }

    // Note: send-window overflow → Overloaded/DISCONNECT now lives in the
    // `ReliableServerLink` decorator (below the loop); it is covered by that
    // module's tests (`transport::reliable::tests`).
}

#[cfg(test)]
mod resume_tests;

/// Compiles the code in the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
