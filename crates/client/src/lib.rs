#![cfg_attr(not(any(feature = "native", feature = "wasm")), allow(dead_code))]

//! # Kudel Client
//!
//! Client-side event loop for Kudel protocol.
//!
//! ## Example
//!
//! ```no_run
//! # #[cfg(feature = "native")]
//! # mod native {
//! use kudel_client::Client;
//! use kudel_client::mpsc;
//!
//! #[tokio::main]
//! async fn main() {
//!     let (incoming_tx, incoming_rx) = mpsc::channel(100);
//!     let (outgoing_tx, outgoing_rx) = mpsc::channel(100);
//!
//!     let client = Client::new(incoming_rx, outgoing_tx);
//!     client.run().await;
//! }
//! # }
//! # fn main() {}
//! ```

mod compat;
#[cfg(all(feature = "native", not(feature = "wasm")))]
pub mod reconnect;
pub mod transport;

// Re-export compat for public API
pub use compat::mpsc;

use futures::channel::oneshot;
#[cfg(not(all(feature = "native", not(feature = "wasm"))))]
use instant::Instant;
#[cfg(any(feature = "native", feature = "wasm"))]
use kudel_protocol::messages::GAME_MESSAGES_START;
use kudel_protocol::{
    compression::{Compressor, NoCompressor},
    encryption::{Encryptor, NoEncryptor},
    messages::{
        routes, AuthRequest, AuthResponse, Disconnect, DisconnectReason, Hello, HelloError,
        HelloOk, Ping, Pong,
    },
    open_payload,
    reliability::{ExpiredMessage, ReliabilityConfig, ReliabilityMode},
    CloseReason, CodecType, ConnectionState, Envelope, EnvelopeFlags, MessageDropped,
    MessageRegistry, CURRENT_PROTOCOL_VERSION, MIN_PROTOCOL_VERSION,
};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(all(feature = "native", not(feature = "wasm")))]
use tokio::time::Instant;

// Import SinkExt whenever compat uses futures channels (WASM or featureless).
#[cfg(not(all(feature = "native", not(feature = "wasm"))))]
use futures::SinkExt;

/// Client configuration
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Timeout for HELLO handshake
    pub hello_timeout: Duration,

    /// Keepalive PING interval
    pub keepalive_interval: Duration,

    /// Connection timeout if no messages received
    pub connection_timeout: Duration,

    /// Reliability layer configuration. `None` (default) disables it — used with
    /// reliable transports (WebSocket). Set to `Some` over UDP to enable ACK +
    /// retransmission. Native-only; the browser/WASM client ignores this.
    pub reliability: Option<ReliabilityConfig>,

    /// How often the retransmission/ACK timer fires when reliability is enabled.
    pub retransmit_tick: Duration,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            hello_timeout: Duration::from_secs(5),
            keepalive_interval: Duration::from_secs(30),
            connection_timeout: Duration::from_secs(60),
            reliability: None,
            retransmit_tick: Duration::from_millis(25),
        }
    }
}

/// Credentials of [`ClientHandle::authenticate`] and the caller waiting for the answer.
#[derive(Debug)]
struct PendingAuth {
    request: AuthRequest,
    reply: oneshot::Sender<Result<Option<String>, ClientError>>,
}

/// A request handed to a running [`Client`] via [`ClientHandle`].
#[derive(Debug)]
enum ClientCommand {
    #[cfg(all(feature = "native", not(feature = "wasm")))]
    Control(Envelope),
    Authenticate(PendingAuth),
    /// Send an already-codec-encoded game payload (route_id >= 100).
    SendGame {
        route_id: u16,
        schema_hash: u64,
        payload: bytes::Bytes,
        mode: ReliabilityMode,
        ttl: Option<Duration>,
    },
    /// Send a best-effort DISCONNECT to the server.
    Disconnect {
        reason: DisconnectReason,
        message: String,
    },
}

/// A cloneable handle for sending through a **running** [`Client`].
///
/// `Client::run` consumes the client, so there is otherwise no way to send once
/// the loop is running. Apps used to work around this by cloning the transport's
/// raw `outgoing_tx` and pushing envelopes directly — which **bypasses the
/// `Client`** and therefore the reliability layer (ACK / retransmit / ordering)
/// as well as sequencing/codec/compression/encryption.
///
/// Obtain a handle with [`Client::handle`] *before* calling `run`, then send via
/// the handle so traffic is routed through the `Client` and reliability engages.
/// Sends are non-blocking (suitable for sync game-loop / UI callbacks).
#[derive(Clone)]
pub struct ClientHandle {
    cmd_tx: mpsc::Sender<ClientCommand>,
}

impl ClientHandle {
    #[cfg(all(feature = "native", not(feature = "wasm")))]
    pub(crate) fn send_control<T: serde::Serialize>(
        &self,
        codec: CodecType,
        route: u16,
        message: &T,
    ) -> Result<(), ClientError> {
        let payload = codec
            .encode(message)
            .map_err(|_| ClientError::InvalidMessage("Cannot encode resume control".into()))?;
        self.cmd_tx
            .try_send(ClientCommand::Control(Envelope::new_simple(
                CURRENT_PROTOCOL_VERSION,
                codec.id(),
                0,
                route,
                0,
                ReliabilityMode::ReliableOrdered.to_flags(),
                payload,
            )))
            .map_err(|_| ClientError::ChannelSendError)
    }

    /// Logs in and waits for the server's answer. May be called right after
    /// [`Client::connect`]: the credentials are sent once the server accepts the
    /// connection. Needs the client to be running at the same time.
    ///
    /// Returns the session id chosen by the server's `AuthProvider`. Send game
    /// messages only after that: a server with `auth_required` ignores earlier ones.
    ///
    /// # Errors
    /// - [`ClientError::AuthenticationFailed`]: the server refused; the client stops.
    /// - [`ClientError::Stopped`]: the client ended before an answer. The result of
    ///   [`Client::run_until_closed`] says why.
    /// - [`ClientError::InvalidStateTransition`]: already logged in or logging in.
    ///
    /// ```
    /// # use kudel_client::{Client, ClientError};
    /// # #[cfg(feature = "native")]
    /// # async fn example(mut client: Client) -> Result<(), ClientError> {
    /// let handle = client.handle();
    /// client.connect().await?;
    /// tokio::spawn(client.run_until_closed());
    /// handle.authenticate("passcode", b"secret").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn authenticate(
        &self,
        method: &str,
        credentials: &[u8],
    ) -> Result<Option<String>, ClientError> {
        let (reply, answer) = oneshot::channel();
        let request = AuthRequest {
            method: method.to_string(),
            credentials: credentials.to_vec(),
        };
        self.cmd_tx
            .clone()
            .try_send(ClientCommand::Authenticate(PendingAuth { request, reply }))
            .map_err(|_| ClientError::ChannelSendError)?;
        answer.await.map_err(|_| ClientError::Stopped)?
    }

    /// Queues an already-codec-encoded game payload (route_id >= 100) for the
    /// running client to send with the given reliability `mode`. `ttl: None`
    /// uses the configured default. Non-blocking; returns `Err` only if the
    /// client loop has stopped or its command queue is full.
    pub fn send_encoded(
        &self,
        route_id: u16,
        schema_hash: u64,
        payload: bytes::Bytes,
        mode: ReliabilityMode,
        ttl: Option<Duration>,
    ) -> Result<(), ClientError> {
        self.cmd_tx
            .clone()
            .try_send(ClientCommand::SendGame {
                route_id,
                schema_hash,
                payload,
                mode,
                ttl,
            })
            .map_err(|_| ClientError::ChannelSendError)
    }

    /// Queues a typed game message, serializing it with `codec` (use the same
    /// codec the client was configured with). See [`send_encoded`](Self::send_encoded).
    pub fn send_message<T: kudel_protocol::GameMessage + serde::Serialize>(
        &self,
        codec: CodecType,
        message: &T,
        mode: ReliabilityMode,
        ttl: Option<Duration>,
    ) -> Result<(), ClientError> {
        let payload = codec
            .encode(message)
            .map_err(|e| ClientError::CodecError(e.to_string()))?;
        self.send_encoded(T::ROUTE_ID, T::SCHEMA_HASH, payload, mode, ttl)
    }

    /// Queues a best-effort DISCONNECT to the server.
    pub fn disconnect(
        &self,
        reason: DisconnectReason,
        message: impl Into<String>,
    ) -> Result<(), ClientError> {
        self.cmd_tx
            .clone()
            .try_send(ClientCommand::Disconnect {
                reason,
                message: message.into(),
            })
            .map_err(|_| ClientError::ChannelSendError)
    }
}

/// Client event loop handler
///
/// The client sends envelopes through the outgoing channel and receives
/// responses through the incoming channel.
///
/// Generic parameters:
/// - `C`: Compressor type (NoCompressor, ZstdCompressor, Lz4Compressor)
/// - `E`: Encryptor type (NoEncryptor, ChaCha20Poly1305Encryptor)
pub struct Client<C = NoCompressor, E = NoEncryptor>
where
    C: Compressor,
    E: Encryptor,
{
    /// Channel to receive envelopes from transport layer
    incoming_rx: mpsc::Receiver<Envelope>,

    /// Channel to send envelopes to transport layer
    outgoing_tx: mpsc::Sender<Envelope>,

    /// Current connection state
    state: ConnectionState,

    /// Codec to use for control messages (default: JSON)
    control_codec: CodecType,

    /// Codec to use for game messages
    game_codec: CodecType,

    /// Monotonic message-id counter for outgoing messages. Used directly on the
    /// legacy/unwrapped path (server replay protection); when the transport is
    /// wrapped in `ReliableLink`, that decorator reassigns the sequence number.
    msg_id_counter: u64,

    guest_resume: bool,
    hello_started: Option<Instant>,
    /// A login waiting for HELLO_OK or for AUTH_RESPONSE.
    auth: Option<PendingAuth>,
    exit: Option<ClientExit>,
    #[cfg(all(feature = "native", not(feature = "wasm")))]
    connected_tx: Option<tokio::sync::watch::Sender<Option<HelloOk>>>,
    resume_tx: Option<mpsc::Sender<Envelope>>,

    /// Last time a message was received (for connection timeout detection)
    last_received: Instant,

    /// Last time a PING was sent (for keepalive)
    last_ping_sent: Instant,

    /// Last measured round-trip time (RTT) from PING/PONG
    last_rtt: Option<Duration>,

    /// Client configuration (timeouts, intervals)
    config: ClientConfig,

    /// Optional message registry for schema validation
    message_registry: Option<MessageRegistry>,

    /// Compressor for game messages (zero-cost via generics)
    compressor: C,

    /// Encryptor for game messages (zero-cost via generics)
    encryptor: E,

    /// Optional channel to forward received game messages to application
    game_messages_tx: Option<mpsc::Sender<Envelope>>,

    /// Optional channel notified when a reliable message is dropped (TTL/retry exhausted)
    dropped_tx: Option<mpsc::Sender<ExpiredMessage>>,

    /// Sender kept so [`Client::handle`] can mint cloneable [`ClientHandle`]s.
    cmd_tx: mpsc::Sender<ClientCommand>,

    /// Receiver drained by [`Client::run`]: app sends arriving via a `ClientHandle`.
    cmd_rx: mpsc::Receiver<ClientCommand>,
}

// Default implementation (no compression, no encryption)
impl Client<NoCompressor, NoEncryptor> {
    /// Creates a new client with the given channels and default codecs
    ///
    /// Uses JSON codec (ID=1) for both control and game messages.
    /// No compression or encryption.
    pub fn new(incoming_rx: mpsc::Receiver<Envelope>, outgoing_tx: mpsc::Sender<Envelope>) -> Self {
        Self::with_game_messages(incoming_rx, outgoing_tx, None)
    }

    /// Creates a new client with a channel for receiving game messages
    ///
    /// Uses JSON codec (ID=1) for both control and game messages.
    /// No compression or encryption.
    ///
    /// # Arguments
    /// * `incoming_rx` - Channel to receive envelopes from transport
    /// * `outgoing_tx` - Channel to send envelopes to transport
    /// * `game_messages_tx` - Optional channel to receive game messages (route_id >= 100)
    pub fn with_game_messages(
        incoming_rx: mpsc::Receiver<Envelope>,
        outgoing_tx: mpsc::Sender<Envelope>,
        game_messages_tx: Option<mpsc::Sender<Envelope>>,
    ) -> Self {
        Self::with_compression_encryption(
            incoming_rx,
            outgoing_tx,
            1, // JSON for control messages
            1, // JSON for game messages
            NoCompressor,
            NoEncryptor,
            game_messages_tx,
        )
    }
}

// Generic implementation for all compressor/encryptor combinations
impl<C, E> Client<C, E>
where
    C: Compressor,
    E: Encryptor,
{
    /// Creates a new client with custom compressor and encryptor
    pub fn with_compression_encryption(
        incoming_rx: mpsc::Receiver<Envelope>,
        outgoing_tx: mpsc::Sender<Envelope>,
        control_codec_id: u8,
        game_codec_id: u8,
        compressor: C,
        encryptor: E,
        game_messages_tx: Option<mpsc::Sender<Envelope>>,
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
            ClientConfig::default(),
            None,
            compressor,
            encryptor,
            game_messages_tx,
        )
    }

    /// Creates a new client with full configuration
    ///
    /// # Arguments
    ///
    /// * `incoming_rx` - Channel to receive envelopes from transport
    /// * `outgoing_tx` - Channel to send envelopes to transport
    /// * `control_codec` - Codec for control messages (typically JSON)
    /// * `game_codec` - Codec for game messages (JSON, Postcard, or Raw)
    /// * `config` - Client configuration (timeouts, intervals)
    /// * `message_registry` - Optional message registry for schema validation
    /// * `compressor` - Compressor instance (NoCompressor, ZstdCompressor, etc.)
    /// * `encryptor` - Encryptor instance (NoEncryptor, ChaCha20Poly1305Encryptor, etc.)
    /// * `game_messages_tx` - Optional channel to receive game messages (route_id >= 100)
    #[allow(clippy::too_many_arguments)]
    pub fn with_full_config(
        incoming_rx: mpsc::Receiver<Envelope>,
        outgoing_tx: mpsc::Sender<Envelope>,
        control_codec: CodecType,
        game_codec: CodecType,
        config: ClientConfig,
        message_registry: Option<MessageRegistry>,
        compressor: C,
        encryptor: E,
        game_messages_tx: Option<mpsc::Sender<Envelope>>,
    ) -> Self {
        let now = Instant::now();
        let (cmd_tx, cmd_rx) = mpsc::channel(100);

        Self {
            incoming_rx,
            outgoing_tx,
            state: ConnectionState::Closed,
            control_codec,
            game_codec,
            msg_id_counter: 1,
            guest_resume: false,
            hello_started: None,
            auth: None,
            exit: None,
            resume_tx: None,
            #[cfg(all(feature = "native", not(feature = "wasm")))]
            connected_tx: None,
            last_received: now,
            last_ping_sent: now,
            last_rtt: None,
            config,
            message_registry,
            compressor,
            encryptor,
            game_messages_tx,
            dropped_tx: None,
            cmd_tx,
            cmd_rx,
        }
    }

    /// Observes accepted HELLO responses. `None` means no accepted handshake yet.
    #[cfg(all(feature = "native", not(feature = "wasm")))]
    pub fn subscribe_connected(&mut self) -> tokio::sync::watch::Receiver<Option<HelloOk>> {
        let (tx, rx) = tokio::sync::watch::channel(None);
        self.connected_tx = Some(tx);
        rx
    }

    /// Sets a channel that receives notifications about reliable messages that
    /// were dropped after exhausting their TTL / retry budget.
    pub fn set_dropped_channel(&mut self, tx: mpsc::Sender<ExpiredMessage>) {
        self.dropped_tx = Some(tx);
    }

    /// Returns a cloneable [`ClientHandle`] for sending through this client while
    /// it runs. Obtain it **before** calling [`run`](Self::run) (which consumes
    /// the client); sends made through the handle are routed via the `Client`, so
    /// the reliability layer engages (unlike pushing onto the raw transport
    /// channel).
    pub fn handle(&self) -> ClientHandle {
        ClientHandle {
            cmd_tx: self.cmd_tx.clone(),
        }
    }

    /// Executes a command received from a [`ClientHandle`] on the event loop.
    async fn process_command(&mut self, cmd: ClientCommand) {
        match cmd {
            #[cfg(all(feature = "native", not(feature = "wasm")))]
            ClientCommand::Control(envelope) => {
                let _ = self.send(envelope).await;
            }
            ClientCommand::Authenticate(auth) => self.start_auth(auth).await,
            ClientCommand::SendGame {
                route_id,
                schema_hash,
                payload,
                mode,
                ttl,
            } => {
                if let Err(e) = self
                    .send_encoded(route_id, schema_hash, payload, mode, ttl)
                    .await
                {
                    tracing::warn!(route_id, error = %e, "Failed to send game message via handle");
                }
            }
            ClientCommand::Disconnect { reason, message } => {
                if let Err(e) = self.disconnect(reason, message).await {
                    tracing::warn!(error = %e, "Failed to send DISCONNECT via handle");
                }
            }
        }
    }

    /// Initiates connection by sending HELLO message
    pub async fn connect(&mut self) -> Result<(), ClientError> {
        tracing::info!("Sending HELLO");
        self.hello_started = Some(Instant::now());

        // Transition from Closed to Connecting
        self.state
            .transition_to(ConnectionState::Connecting)
            .map_err(|e| ClientError::InvalidStateTransition(e.to_string()))?;

        // Calculate schema hash from message registry (or 0 if not set)
        let schema_hash = self
            .message_registry
            .as_ref()
            .map(|r| r.global_schema_hash())
            .unwrap_or(0);

        let hello = Hello {
            guest_resume: self.guest_resume,
            protocol_version: CURRENT_PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            codec_id: self.game_codec.id(),
            schema_hash,
            reliability: self.config.reliability.is_some(),
        };

        self.send_reliable_control_message(routes::HELLO, &hello)
            .await?;

        // Transition from Connecting to HelloSent
        self.state
            .transition_to(ConnectionState::HelloSent)
            .map_err(|e| ClientError::InvalidStateTransition(e.to_string()))?;

        Ok(())
    }

    /// Gracefully disconnects from the server
    pub async fn disconnect(
        &mut self,
        reason: DisconnectReason,
        message: String,
    ) -> Result<(), ClientError> {
        tracing::info!(reason = ?reason, message = %message, "Disconnecting");

        self.exit = Some(ClientExit::LocalDisconnect);
        let disconnect = Disconnect { reason, message };
        self.send_control_message(routes::DISCONNECT, &disconnect)
            .await?;

        // Transition to Closed state
        self.state
            .transition_to(ConnectionState::Closed)
            .map_err(|e| ClientError::InvalidStateTransition(e.to_string()))?;

        Ok(())
    }

    /// Returns the last measured round-trip time (RTT) from PING/PONG exchange
    ///
    /// Returns `None` if no PONG has been received yet.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # #[cfg(feature = "native")]
    /// # mod native {
    /// # use kudel_client::{Client, mpsc};
    /// # #[tokio::main]
    /// # async fn main() {
    /// # let (_incoming_tx, incoming_rx) = mpsc::channel(100);
    /// # let (outgoing_tx, _outgoing_rx) = mpsc::channel(100);
    /// # let client = Client::new(incoming_rx, outgoing_tx);
    /// if let Some(rtt) = client.get_last_rtt() {
    ///     println!("Current RTT: {}ms", rtt.as_millis());
    /// }
    /// # }
    /// # }
    /// # fn main() {}
    /// ```
    pub fn get_last_rtt(&self) -> Option<Duration> {
        self.last_rtt
    }

    /// Sends the credentials, or keeps them until the server accepts the connection.
    async fn start_auth(&mut self, auth: PendingAuth) {
        let waiting = matches!(
            self.state,
            ConnectionState::Closed | ConnectionState::Connecting | ConnectionState::HelloSent
        );
        if self.auth.is_some() || !(waiting || self.state.is_connected()) {
            let _ = auth
                .reply
                .send(Err(ClientError::InvalidStateTransition(format!(
                    "Cannot authenticate in state: {}",
                    self.state
                ))));
            return;
        }
        if !waiting {
            tracing::info!(method = %auth.request.method, "Sending AUTH_REQUEST");
            let sent = self
                .send_reliable_control_message(routes::AUTH_REQUEST, &auth.request)
                .await;
            if let Err(error) = sent {
                let _ = auth.reply.send(Err(error));
                return;
            }
            self.state = ConnectionState::AuthPending;
        }
        self.auth = Some(auth);
    }

    /// Runs the event loop, logging its terminal error for compatibility.
    #[cfg(all(feature = "native", not(feature = "wasm")))]
    pub async fn run(self) {
        if let Err(error) = self.run_until_closed().await {
            tracing::error!(%error, "Client stopped");
        }
    }

    /// Runs until disconnect, channel closure, or a terminal protocol/timeout error.
    /// Malformed inbound packets are logged and discarded.
    #[cfg(all(feature = "native", not(feature = "wasm")))]
    pub async fn run_until_closed(mut self) -> Result<ClientExit, ClientError> {
        let tick = Duration::from_secs(1)
            .min(self.config.keepalive_interval)
            .min(self.config.hello_timeout)
            .min(self.config.connection_timeout)
            .max(Duration::from_millis(1));
        let mut interval = crate::compat::time::interval(tick);
        loop {
            if let Some(exit) = self.exit.take() {
                return Ok(exit);
            }
            tokio::select! {
                result = self.incoming_rx.recv() => {
                    let Some(envelope) = result else {
                        return Ok(ClientExit::IncomingClosed);
                    };
                    self.last_received = Instant::now();
                    if envelope.route_id < GAME_MESSAGES_START {
                        if let Err(error) = self.handle_control_message(envelope).await {
                            match error {
                                ClientError::InvalidMessage(_) => {
                                    tracing::warn!(%error, "Discarding malformed control message");
                                }
                                _ => return Err(error),
                            }
                        }
                    } else {
                        self.handle_game_message(envelope).await;
                    }
                }
                _ = interval.tick() => self.handle_periodic_tasks().await?,
                Some(cmd) = self.cmd_rx.recv() => self.process_command(cmd).await,
            }
        }
    }

    /// Runs the client together with its transport and reports why the connection
    /// ended, including errors of the transport. Pass the transport's ends of the
    /// channels the client was created with. Call [`Client::connect`] first.
    ///
    /// ```
    /// # use kudel_client::{transport::memory::MemoryTransport, Client, ClientExit};
    /// # use tokio::sync::mpsc;
    /// # async fn example(transport: MemoryTransport) -> Result<(), Box<dyn std::error::Error>> {
    /// let (incoming_tx, incoming_rx) = mpsc::channel(100);
    /// let (outgoing_tx, outgoing_rx) = mpsc::channel(100);
    /// let mut client = Client::new(incoming_rx, outgoing_tx);
    /// client.connect().await?;
    /// match client.run_with(transport, incoming_tx, outgoing_rx).await? {
    ///     ClientExit::TransportClosed(reason) => println!("Cannot play: {reason}"),
    ///     exit => println!("Finished: {exit:?}"),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(all(feature = "native", not(feature = "wasm")))]
    pub async fn run_with<T: kudel_protocol::Transport>(
        self,
        transport: T,
        incoming_tx: mpsc::Sender<Envelope>,
        outgoing_rx: mpsc::Receiver<Envelope>,
    ) -> Result<ClientExit, ClientError> {
        /// Time the transport has to send the last messages of the client.
        const CLOSE_GRACE: Duration = Duration::from_secs(3);

        let network = transport.run(incoming_tx, outgoing_rx);
        let client = self.run_until_closed();
        tokio::pin!(network, client);
        let result = tokio::select! {
            exit = &mut client => {
                let _ = tokio::time::timeout(CLOSE_GRACE, network).await;
                return exit;
            }
            result = &mut network => result,
        };
        // The client still has to read what arrived before the end, such as a
        // DISCONNECT that explains it.
        let exit = client.await;
        match (exit, result) {
            (Ok(ClientExit::IncomingClosed) | Err(ClientError::ChannelSendError), Err(error)) => {
                Ok(ClientExit::TransportClosed(T::close_reason(&error)))
            }
            (exit, _) => exit,
        }
    }

    /// Runs the main event loop (WASM version)
    ///
    /// This method will block until the incoming channel is closed.
    /// For WASM, we use futures::select! and manual periodic task tracking.
    #[cfg(feature = "wasm")]
    pub async fn run(mut self) {
        use futures::StreamExt;

        // Track last periodic task time
        let mut last_periodic_check = Instant::now();
        let periodic_interval = Duration::from_secs(1);

        loop {
            futures::select! {
                envelope = self.incoming_rx.next() => {
                    match envelope {
                        Some(envelope) => {
                            // Update last received time
                            self.last_received = Instant::now();
                            self.handle_envelope(envelope).await;
                        }
                        None => {
                            tracing::info!("Client shutting down: incoming channel closed");
                            break;
                        }
                    }
                }

                // App sends arriving via a ClientHandle (routed through the client
                // so codec/compression/encryption are applied consistently).
                cmd = self.cmd_rx.next() => {
                    if let Some(cmd) = cmd {
                        self.process_command(cmd).await;
                    }
                }

                complete => {
                    // Check if it's time for periodic tasks
                    let now = Instant::now();
                    if now.duration_since(last_periodic_check) >= periodic_interval {
                        last_periodic_check = now;
                        if let Err(e) = self.handle_periodic_tasks().await {
                            tracing::error!(error = %e, "Periodic task error");
                            break;
                        }
                    }
                }
            }
        }
    }

    /// Handles periodic tasks: timeouts and keepalive
    async fn handle_periodic_tasks(&mut self) -> Result<(), ClientError> {
        let now = Instant::now();

        // Check HELLO timeout
        if self.state == ConnectionState::HelloSent
            && self
                .hello_started
                .is_some_and(|started| now.duration_since(started) >= self.config.hello_timeout)
        {
            tracing::error!("HELLO handshake timeout");
            return Err(ClientError::HelloTimeout);
        }

        // Check connection timeout (only after the handshake)
        if matches!(
            self.state,
            ConnectionState::Connected | ConnectionState::AuthPending | ConnectionState::Authorized
        ) {
            if now.duration_since(self.last_received) >= self.config.connection_timeout {
                tracing::error!("Connection timeout - no messages received");
                return Err(ClientError::ConnectionTimeout);
            }

            // Send keepalive PING
            if now.duration_since(self.last_ping_sent) > self.config.keepalive_interval {
                self.send_ping().await?;
            }
        }

        Ok(())
    }

    /// Sends a PING message for keepalive
    async fn send_ping(&mut self) -> Result<(), ClientError> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let ping = Ping { timestamp };
        self.send_control_message(routes::PING, &ping).await?;
        self.last_ping_sent = Instant::now();

        tracing::debug!(timestamp, "Sent PING");
        Ok(())
    }

    /// Handles a single incoming envelope
    #[cfg(feature = "wasm")]
    async fn handle_envelope(&mut self, envelope: Envelope) {
        tracing::debug!(
            route_id = envelope.route_id,
            msg_id = envelope.msg_id,
            payload_len = envelope.payload_len,
            state = ?self.state,
            "Client received envelope"
        );

        // Dispatch based on route_id: control messages (<100) vs game messages (>=100)
        if envelope.route_id < GAME_MESSAGES_START {
            if let Err(e) = self.handle_control_message(envelope).await {
                tracing::error!(error = %e, "Error handling control message");
            }
        } else {
            self.handle_game_message(envelope).await;
        }
    }

    /// Handles control messages (route_id < 100).
    ///
    /// Dedup / ordering / ACK live in the link layer (`ReliableLink`) now, so the
    /// loop just dispatches. `MESSAGE_DROPPED` is injected by that layer.
    async fn handle_control_message(&mut self, envelope: Envelope) -> Result<(), ClientError> {
        if envelope.route_id == routes::MESSAGE_DROPPED {
            return self.handle_message_dropped(envelope).await;
        }
        self.dispatch_control(envelope).await
    }

    /// Dispatches a control message to its handler.
    async fn dispatch_control(&mut self, envelope: Envelope) -> Result<(), ClientError> {
        match envelope.route_id {
            routes::RESUME_ACCEPTED
            | routes::RESUME_ERROR
            | routes::RESUME_SNAPSHOT
            | routes::RESUME_READY => {
                if let Some(tx) = &mut self.resume_tx {
                    let _ = tx.send(envelope).await;
                }
                Ok(())
            }
            routes::HELLO_OK => self.handle_hello_ok(envelope).await,
            routes::HELLO_ERROR => self.handle_hello_error(envelope).await,
            routes::AUTH_RESPONSE => self.handle_auth_response(envelope).await,
            routes::DISCONNECT => self.handle_disconnect(envelope).await,
            routes::PING => self.handle_ping(envelope).await,
            routes::PONG => self.handle_pong(envelope).await,
            _ => {
                tracing::warn!(route_id = envelope.route_id, "Unknown control message");
                Ok(())
            }
        }
    }

    /// Handles a `MESSAGE_DROPPED` notification injected by the reliability link
    /// (a reliable message exhausted its TTL / retry budget). Forwards it to the
    /// app's `dropped_tx`, if set.
    async fn handle_message_dropped(&mut self, envelope: Envelope) -> Result<(), ClientError> {
        let dropped: MessageDropped = self
            .control_codec
            .decode(&envelope.payload)
            .map_err(|e| ClientError::InvalidMessage(format!("Failed to parse dropped: {}", e)))?;
        if let Some(tx) = &mut self.dropped_tx {
            let _ = tx
                .send(ExpiredMessage {
                    seq: dropped.seq,
                    route_id: dropped.route_id,
                    correlation_id: 0,
                })
                .await;
        }
        Ok(())
    }

    /// Handles game messages (route_id >= 100). Dedup/reorder happen in the link
    /// layer; the loop just forwards delivered messages to the app.
    async fn handle_game_message(&mut self, mut envelope: Envelope) {
        tracing::debug!(route_id = envelope.route_id, "Received game message");
        if let Err(error) = open_payload(&mut envelope, &self.compressor, &self.encryptor) {
            tracing::error!(route_id = envelope.route_id, %error, "Discarding game message");
            return;
        }
        self.forward_game_message(envelope).await;
    }

    /// Forwards a delivered game message to the application channel.
    async fn forward_game_message(&mut self, envelope: Envelope) {
        if let Some(tx) = &mut self.game_messages_tx {
            if let Err(e) = tx.send(envelope).await {
                tracing::error!(error = %e, "Failed to forward game message to application");
            }
        }
    }

    /// Handles HELLO_OK message from server
    async fn handle_hello_ok(&mut self, envelope: Envelope) -> Result<(), ClientError> {
        let hello_ok: HelloOk = self
            .control_codec
            .decode(&envelope.payload)
            .map_err(|e| ClientError::InvalidMessage(format!("Failed to parse HELLO_OK: {}", e)))?;

        tracing::info!(
            version = format!("{:#06x}", hello_ok.server_version),
            "HELLO_OK received"
        );

        if self.state != ConnectionState::HelloSent {
            return Ok(());
        }
        // Both ends must agree on the reliability layer.
        if hello_ok.reliability != self.config.reliability.is_some() {
            return Err(ClientError::ReliabilityMismatch);
        }

        // Transition to Connected state
        self.state
            .transition_to(ConnectionState::Connected)
            .map_err(|e| ClientError::InvalidStateTransition(e.to_string()))?;
        #[cfg(all(feature = "native", not(feature = "wasm")))]
        if let Some(tx) = &self.connected_tx {
            tx.send_replace(Some(hello_ok));
        }
        tracing::info!("Connection established");

        if let Some(auth) = self.auth.take() {
            self.start_auth(auth).await;
        }
        Ok(())
    }

    /// Handles HELLO_ERROR message from server
    async fn handle_hello_error(&mut self, envelope: Envelope) -> Result<(), ClientError> {
        let hello_error: HelloError =
            self.control_codec.decode(&envelope.payload).map_err(|e| {
                ClientError::InvalidMessage(format!("Failed to parse HELLO_ERROR: {}", e))
            })?;

        tracing::error!(
            reason = ?hello_error.reason,
            message = %hello_error.message,
            "HELLO_ERROR received"
        );

        Err(ClientError::HelloRejected(hello_error))
    }

    /// Handles DISCONNECT message from server
    async fn handle_disconnect(&mut self, envelope: Envelope) -> Result<(), ClientError> {
        let disconnect: Disconnect = self.control_codec.decode(&envelope.payload).map_err(|e| {
            ClientError::InvalidMessage(format!("Failed to parse DISCONNECT: {}", e))
        })?;

        tracing::info!(
            reason = ?disconnect.reason,
            message = %disconnect.message,
            "DISCONNECT received from server"
        );

        self.exit = Some(ClientExit::ServerDisconnect(disconnect));
        // Transition to Closed state
        self.state
            .transition_to(ConnectionState::Closed)
            .map_err(|e| ClientError::InvalidStateTransition(e.to_string()))?;

        Ok(())
    }

    /// Handles AUTH_RESPONSE message from server
    async fn handle_auth_response(&mut self, envelope: Envelope) -> Result<(), ClientError> {
        // AUTH_RESPONSE only allowed in AuthPending state
        if !self.state.is_auth_pending() {
            tracing::warn!(state = ?self.state, "AUTH_RESPONSE received in invalid state");
            return Ok(());
        }

        // Parse AUTH_RESPONSE
        let auth_response: AuthResponse =
            self.control_codec.decode(&envelope.payload).map_err(|e| {
                ClientError::InvalidMessage(format!("Failed to parse AUTH_RESPONSE: {}", e))
            })?;

        if auth_response.success {
            tracing::info!(
                session_id = ?auth_response.session_id,
                "Authentication successful"
            );

            // Transition to Authorized state
            self.state
                .transition_to(ConnectionState::Authorized)
                .map_err(|e| ClientError::InvalidStateTransition(e.to_string()))?;
            if let Some(auth) = self.auth.take() {
                let _ = auth.reply.send(Ok(auth_response.session_id));
            }
        } else {
            tracing::warn!(
                error = ?auth_response.error_message,
                "Authentication failed"
            );

            // Transition to Closed state
            self.state
                .transition_to(ConnectionState::Closed)
                .map_err(|e| ClientError::InvalidStateTransition(e.to_string()))?;

            let reason = auth_response
                .error_message
                .unwrap_or_else(|| "Unknown error".to_string());
            if let Some(auth) = self.auth.take() {
                let _ = auth
                    .reply
                    .send(Err(ClientError::AuthenticationFailed(reason.clone())));
            }
            return Err(ClientError::AuthenticationFailed(reason));
        }

        Ok(())
    }

    /// Handles PING message from server
    async fn handle_ping(&mut self, envelope: Envelope) -> Result<(), ClientError> {
        let ping: Ping = self
            .control_codec
            .decode(&envelope.payload)
            .map_err(|e| ClientError::InvalidMessage(format!("Failed to parse PING: {}", e)))?;

        tracing::debug!(timestamp = ping.timestamp, "PING received, sending PONG");

        // Send PONG with the same timestamp
        let pong = Pong {
            timestamp: ping.timestamp,
        };
        self.send_control_message(routes::PONG, &pong).await?;

        Ok(())
    }

    /// Handles PONG message from server
    async fn handle_pong(&mut self, envelope: Envelope) -> Result<(), ClientError> {
        let pong: Pong = self
            .control_codec
            .decode(&envelope.payload)
            .map_err(|e| ClientError::InvalidMessage(format!("Failed to parse PONG: {}", e)))?;

        // Calculate round-trip time
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let rtt_ms = now.saturating_sub(pong.timestamp);

        // Store RTT for public API access
        self.last_rtt = Some(Duration::from_millis(rtt_ms));

        tracing::debug!(timestamp = pong.timestamp, rtt_ms, "PONG received");

        Ok(())
    }

    /// Sends a control message to the server
    async fn send_control_message<T: serde::Serialize>(
        &mut self,
        route_id: u16,
        message: &T,
    ) -> Result<(), ClientError> {
        let payload_bytes = self
            .control_codec
            .encode(message)
            .map_err(|e| ClientError::InvalidMessage(format!("Failed to serialize: {}", e)))?;

        let envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            self.control_codec.id(),
            0,
            route_id,
            0, // msg_id (control messages don't need unique IDs)
            EnvelopeFlags::RELIABLE,
            payload_bytes,
        );

        self.outgoing_tx
            .send(envelope)
            .await
            .map_err(|_| ClientError::ChannelSendError)?;

        Ok(())
    }

    /// Sends an envelope to the server
    ///
    /// # Deprecation Notice
    ///
    /// **For game messages (route_id >= 100)**, prefer using the type-safe API:
    /// ```ignore
    /// client.send_message(my_message).await?;
    /// ```
    ///
    /// This low-level API should only be used for:
    /// - Control messages (route_id < 100)
    /// - Custom protocol extensions
    /// - Testing and debugging
    pub async fn send(&mut self, envelope: Envelope) -> Result<(), ClientError> {
        self.outgoing_tx
            .send(envelope)
            .await
            .map_err(|_| ClientError::ChannelSendError)
    }

    /// Sends a type-safe game message to the server
    ///
    /// This method provides a type-safe API for sending game messages with
    /// automatic route ID and schema hash handling.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # #[cfg(feature = "native")]
    /// # mod native {
    /// use kudel_client::Client;
    /// use kudel_protocol::GameMessage;
    /// use serde::{Serialize, Deserialize};
    /// use tokio::sync::mpsc;
    ///
    /// #[derive(Serialize, Deserialize)]
    /// struct PlayerInput {
    ///     x: f32,
    ///     y: f32,
    /// }
    ///
    /// impl GameMessage for PlayerInput {
    ///     const ROUTE_ID: u16 = 100;
    ///     const SCHEMA_HASH: u64 = 0x1234_5678_90AB_CDEF;
    /// }
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let (_, incoming_rx) = mpsc::channel(10);
    ///     let (outgoing_tx, _) = mpsc::channel(10);
    ///     let mut client = Client::new(incoming_rx, outgoing_tx);
    ///
    ///     // Type-safe send - route_id and schema_hash are automatic!
    ///     client.send_message(PlayerInput { x: 10.0, y: 20.0 }).await.unwrap();
    /// }
    /// # }
    /// # fn main() {}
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
        message: T,
    ) -> Result<(), ClientError> {
        let mode = if self.config.reliability.is_some() {
            ReliabilityMode::ReliableOrdered
        } else {
            ReliabilityMode::Reliable
        };
        self.send_game(message, mode, None).await
    }

    /// Sends a game message with an explicit reliability mode and TTL.
    ///
    /// For reliable modes (with reliability enabled), the message is tracked for
    /// retransmission until acknowledged. [`ReliabilityMode::Reliable`] gives up once
    /// `ttl` elapses; other modes ignore it.
    pub async fn send_message_with<T: kudel_protocol::GameMessage>(
        &mut self,
        message: T,
        mode: ReliabilityMode,
        ttl: Duration,
    ) -> Result<(), ClientError> {
        self.send_game(message, mode, Some(ttl)).await
    }

    async fn send_game<T: kudel_protocol::GameMessage>(
        &mut self,
        message: T,
        mode: ReliabilityMode,
        ttl: Option<Duration>,
    ) -> Result<(), ClientError> {
        // Serialize message using game codec, then hand off to the shared,
        // non-generic send path (used by both the typed API and `ClientHandle`).
        let payload_bytes = self.game_codec.encode(&message).map_err(|e| {
            ClientError::CodecError(format!("Failed to serialize game message: {}", e))
        })?;
        self.send_encoded(T::ROUTE_ID, T::SCHEMA_HASH, payload_bytes, mode, ttl)
            .await
    }

    /// Sends an already-codec-encoded game payload: applies compression /
    /// encryption / mode flags, assigns a monotonic `msg_id`, and forwards to the
    /// transport.
    ///
    /// This is the single outgoing-game send path (`ClientHandle` drives it via
    /// the command channel). The reliability sequence number and tracking are
    /// applied by the `ReliableLink` transport decorator (if present); on an
    /// unwrapped WebSocket transport the `msg_id` here is what the server's replay
    /// protection sees. `ttl: None` leaves the choice to that decorator's config.
    async fn send_encoded(
        &mut self,
        route_id: u16,
        schema_hash: u64,
        payload: bytes::Bytes,
        mode: ReliabilityMode,
        ttl: Option<Duration>,
    ) -> Result<(), ClientError> {
        // Apply compression (zero-cost: NoCompressor inlines to no-op)
        let payload = self.compressor.compress(&payload).map_err(|e| {
            ClientError::CompressionError(format!("Failed to compress payload: {}", e))
        })?;

        // Apply encryption (zero-cost: NoEncryptor inlines to no-op)
        let payload = self.encryptor.encrypt(&payload).map_err(|e| {
            ClientError::EncryptionError(format!("Failed to encrypt payload: {}", e))
        })?;

        // Reliability mode bits + compression/encryption bits.
        let mut flags = mode.to_flags();
        use kudel_protocol::compression::CompressionType;
        use kudel_protocol::encryption::EncryptionType;
        if !matches!(self.compressor.compression_type(), CompressionType::None) {
            flags |= EnvelopeFlags::COMPRESSED;
        }
        if !matches!(self.encryptor.encryption_type(), EncryptionType::None) {
            flags |= EnvelopeFlags::ENCRYPTED;
        }

        let msg_id = self.msg_id_counter;
        self.msg_id_counter = self.msg_id_counter.wrapping_add(1);

        let mut envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            self.game_codec.id(),
            schema_hash,
            route_id,
            msg_id,
            flags,
            payload,
        );
        envelope.ttl = ttl;

        self.outgoing_tx
            .send(envelope)
            .await
            .map_err(|_| ClientError::ChannelSendError)?;

        tracing::debug!(
            route_id,
            schema_hash = format!("{:#018x}", schema_hash),
            msg_id,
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
        message: T,
    ) -> Result<(), ClientError> {
        self.send_game(message, ReliabilityMode::ReliableOrdered, None)
            .await
    }

    /// Sends a game message fire-and-forget (no ACK, may be lost).
    pub async fn send_unreliable<T: kudel_protocol::GameMessage>(
        &mut self,
        message: T,
    ) -> Result<(), ClientError> {
        self.send_game(message, ReliabilityMode::Unreliable, None)
            .await
    }

    /// Sends a control message (HELLO / AUTH). Over a reliable link it is sent
    /// `ReliableOrdered` (the `ReliableLink` decorator assigns the control
    /// sequence number, tracks + ACKs it); otherwise a bare `RELIABLE` bit with
    /// `msg_id` 0 (the transport itself — TCP — guarantees delivery).
    async fn send_reliable_control_message<T: serde::Serialize>(
        &mut self,
        route_id: u16,
        message: &T,
    ) -> Result<(), ClientError> {
        let payload_bytes = self
            .control_codec
            .encode(message)
            .map_err(|e| ClientError::InvalidMessage(format!("Failed to serialize: {}", e)))?;

        let flags = if self.config.reliability.is_some() {
            ReliabilityMode::ReliableOrdered.to_flags()
        } else {
            EnvelopeFlags::RELIABLE
        };

        let envelope = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            self.control_codec.id(),
            0,
            route_id,
            0, // control seq assigned by the ReliableLink decorator when present
            flags,
            payload_bytes,
        );

        self.outgoing_tx
            .send(envelope)
            .await
            .map_err(|_| ClientError::ChannelSendError)?;

        Ok(())
    }
}

/// Normal reasons for the native client loop to finish.
#[derive(Debug)]
pub enum ClientExit {
    IncomingClosed,
    /// The transport failed. Only [`Client::run_with`] can tell why.
    TransportClosed(CloseReason),
    LocalDisconnect,
    ServerDisconnect(Disconnect),
}

/// Client errors
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("HELLO rejected: {0:?}")]
    HelloRejected(HelloError),

    #[error("Client and server reliability settings disagree")]
    ReliabilityMismatch,

    #[error("Failed to send envelope through channel")]
    ChannelSendError,

    #[error("Invalid message: {0}")]
    InvalidMessage(String),

    #[error("Invalid state transition: {0}")]
    InvalidStateTransition(String),

    #[error("Codec error: {0}")]
    CodecError(String),

    #[error("The client stopped before the server answered")]
    Stopped,

    #[error("HELLO handshake timeout")]
    HelloTimeout,

    #[error("Connection timeout - no messages received")]
    ConnectionTimeout,

    #[error("Send window exceeded: server not acknowledging (connection backed up)")]
    SendWindowExceeded,

    #[error("Authentication failed: {0}")]
    AuthenticationFailed(String),

    #[error("Compression error: {0}")]
    CompressionError(String),

    #[error("Encryption error: {0}")]
    EncryptionError(String),

    #[error("Decompression error: {0}")]
    DecompressionError(String),

    #[error("Decryption error: {0}")]
    DecryptionError(String),
}

#[cfg(all(test, feature = "native", not(feature = "wasm")))]
mod tests {
    use super::*;
    use bytes::Bytes;
    use kudel_protocol::EnvelopeFlags;

    #[tokio::test]
    async fn test_client_send() {
        let (_incoming_tx, incoming_rx) = mpsc::channel(10);
        let (outgoing_tx, mut outgoing_rx) = mpsc::channel(10);

        let client = Client::new(incoming_rx, outgoing_tx.clone());

        tokio::spawn(async move {
            client.run().await;
        });

        let test_envelope = Envelope::new_simple(
            1,
            1,
            0,
            100,
            1,
            EnvelopeFlags::RELIABLE,
            Bytes::from_static(b"test"),
        );

        let mut client_handle = Client::new(mpsc::channel(1).1, outgoing_tx);
        client_handle.send(test_envelope.clone()).await.unwrap();

        let received = outgoing_rx.recv().await.unwrap();
        assert_eq!(received.route_id, test_envelope.route_id);
        assert_eq!(received.payload, test_envelope.payload);
    }

    #[tokio::test]
    async fn test_client_receive() {
        let (incoming_tx, incoming_rx) = mpsc::channel(10);
        let (outgoing_tx, _outgoing_rx) = mpsc::channel(10);

        let client = Client::new(incoming_rx, outgoing_tx);

        let handle = tokio::spawn(async move {
            client.run().await;
        });

        let test_envelope = Envelope::new_simple(
            1,
            1,
            0,
            100,
            1,
            EnvelopeFlags::RELIABLE,
            Bytes::from_static(b"response"),
        );

        incoming_tx.send(test_envelope).await.unwrap();

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        drop(incoming_tx);

        handle.await.unwrap();
    }

    /// The server goes silent while the login is pending, or after it.
    #[tokio::test(start_paused = true)]
    async fn silent_server_is_noticed_during_and_after_login() {
        for answered in [false, true] {
            let (incoming_tx, incoming_rx) = mpsc::channel(10);
            let (outgoing_tx, mut outgoing_rx) = mpsc::channel(10);
            let mut client = Client::new(incoming_rx, outgoing_tx);
            client.connect().await.unwrap();
            let handle = client.handle();
            let client = tokio::spawn(client.run_until_closed());
            let login = tokio::spawn(async move { handle.authenticate("mock", b"").await });

            let json = CodecType::from_id(1).unwrap();
            let control = |route, payload| {
                Envelope::new_simple(1, 1, 0, route, 0, EnvelopeFlags::RELIABLE, payload)
            };
            let hello_ok = HelloOk {
                server_version: CURRENT_PROTOCOL_VERSION,
                session_id: String::new(),
                auth_required: true,
                available_auth_methods: vec![],
                reliability: false,
            };
            let hello_ok = control(routes::HELLO_OK, json.encode(&hello_ok).unwrap());
            incoming_tx.send(hello_ok).await.unwrap();
            while outgoing_rx.recv().await.unwrap().route_id != routes::AUTH_REQUEST {}
            if answered {
                let response = AuthResponse {
                    success: true,
                    session_id: None,
                    error_message: None,
                };
                let response = control(routes::AUTH_RESPONSE, json.encode(&response).unwrap());
                incoming_tx.send(response).await.unwrap();
            }

            assert_eq!(outgoing_rx.recv().await.unwrap().route_id, routes::PING);
            let end = client.await.unwrap();
            assert!(matches!(end, Err(ClientError::ConnectionTimeout)));
            match login.await.unwrap() {
                Ok(None) => assert!(answered),
                Err(ClientError::Stopped) => assert!(!answered),
                other => panic!("{other:?}"),
            }
        }
    }
}

#[cfg(all(test, not(any(feature = "native", feature = "wasm"))))]
mod featureless_tests {
    use super::*;
    use bytes::Bytes;
    use futures::{executor::block_on, StreamExt};
    use kudel_protocol::EnvelopeFlags;

    #[test]
    fn test_featureless_client_send() {
        block_on(async {
            let (_incoming_tx, incoming_rx) = mpsc::channel(1);
            let (outgoing_tx, mut outgoing_rx) = mpsc::channel(1);
            let mut client = Client::new(incoming_rx, outgoing_tx);
            let envelope = Envelope::new_simple(
                1,
                1,
                0,
                100,
                1,
                EnvelopeFlags::RELIABLE,
                Bytes::from_static(b"featureless"),
            );

            client.send(envelope.clone()).await.unwrap();

            let received = outgoing_rx.next().await.unwrap();
            assert_eq!(received, envelope);
        });
    }
}

/// Compiles the code in the README.
#[cfg(all(doctest, feature = "native", not(feature = "wasm")))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
