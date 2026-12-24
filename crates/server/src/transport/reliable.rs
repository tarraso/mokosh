//! Server-side reliability decorator.
//!
//! [`ReliableServerLink`] is the server counterpart of the client's
//! `ReliableLink`. Because the server is multi-client and its transport speaks
//! [`TransportEvent`]s (not the bare-`Envelope` [`Transport`](kudel_protocol::Transport)
//! trait), it wraps a [`ServerTransport`]:
//!
//! ```text
//! UdpServer ───TransportEvent──▶ [ ReliableServerLink ] ───TransportEvent──▶ Server
//!           ◀─TransportCommand──                        ◀─TransportCommand──
//! ```
//!
//! It holds one [`ReliablePipe`] per [`SessionId`], from the moment its connection
//! opens until it closes, runs a single retransmit/ACK timer over all sessions, and keeps the `Server` event
//! loop reliability-agnostic. App-facing signals (send-window overflow, ordering
//! overflow, TTL drops) are injected as control envelopes into the stream toward
//! the `Server` — no new trait method.
//!
//! # Deliverability
//! The `Server` only accepts game messages once a session's handshake has
//! completed. To avoid ACKing a game message the `Server` would then drop
//! (which would lose it — a retransmit can't recover an already-ACKed message),
//! the decorator withholds game-channel processing for a session until it has
//! forwarded that session's `HELLO` (`established`). Game messages arriving
//! before then are dropped **without ACK**, so the client retransmits. (With
//! `auth_required`, messages sent after HELLO but before AUTH are a documented
//! residual gap — no example combines auth + UDP + reliability.)

use super::{ServerTransport, CHANNEL_CAPACITY};
use async_trait::async_trait;
use kudel_protocol::messages::{routes, GAME_MESSAGES_START};
use kudel_protocol::{
    Bridge, CodecType, Envelope, PeerSet, ReliabilityConfig, ReliabilitySupport, ReliablePipe,
    SessionEnvelope, SessionId, TransportCommand, TransportEvent,
};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;

/// Channel buffer between the decorator and the `Server`.
const LINK_BUFFER: usize = CHANNEL_CAPACITY;

/// Time a transport has to send its last messages. Longer than any of them needs.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// Per-session reliability state held by the link.
struct PerSession {
    pipe: ReliablePipe,
    /// Set once this session's `HELLO` has been forwarded to the `Server`. Until
    /// then, game-channel messages are dropped without ACK (see module docs).
    established: bool,
}

impl PerSession {
    fn new(cfg: &ReliabilityConfig) -> Self {
        Self {
            pipe: ReliablePipe::new(cfg.clone()),
            established: false,
        }
    }
}

/// Reliability decorator inserted between a `SessionEnvelope` transport and the
/// [`Server`](crate::Server).
pub struct ReliableServerLink {
    cfg: ReliabilityConfig,
    control_codec: CodecType,
    retransmit_tick: Duration,
}

impl ReliableServerLink {
    /// Creates a link configured by `cfg`. Retransmit/ACK timer defaults to 25ms
    /// and the control codec (ACK / DISCONNECT / MESSAGE_DROPPED framing) to JSON.
    pub fn new(cfg: ReliabilityConfig) -> Self {
        Self {
            cfg,
            control_codec: CodecType::from_id(1).expect("JSON codec"),
            retransmit_tick: Duration::from_millis(25),
        }
    }

    /// Overrides the retransmission/ACK timer interval.
    pub fn with_tick(mut self, tick: Duration) -> Self {
        self.retransmit_tick = tick;
        self
    }

    /// Overrides the control codec (must match the peers' control codec; default JSON).
    pub fn with_control_codec(mut self, codec: CodecType) -> Self {
        self.control_codec = codec;
        self
    }

    /// Spawns the middle task and returns the channels to hand to `Server::new`
    /// (`server_in_rx`, `server_out_tx`).
    ///
    /// `transport_in_rx` / `transport_out_tx` are the transport's channels (the same
    /// ones you would otherwise pass straight to `Server`). Usually
    /// [`wrap`](Self::wrap) is more convenient.
    pub fn spawn(
        self,
        transport_in_rx: mpsc::Receiver<TransportEvent>,
        transport_out_tx: mpsc::Sender<TransportCommand>,
    ) -> (
        mpsc::Receiver<TransportEvent>,
        mpsc::Sender<TransportCommand>,
    ) {
        let (server_in_tx, server_in_rx) = mpsc::channel(LINK_BUFFER);
        let (server_out_tx, server_out_rx) = mpsc::channel(LINK_BUFFER);
        let bridge = self.bridge(server_in_tx, transport_out_tx);
        tokio::spawn(bridge.run(server_out_rx, transport_in_rx));
        (server_in_rx, server_out_tx)
    }

    /// Adds reliability to a transport that does not have its own, such as UDP.
    pub fn wrap<T: ServerTransport>(self, transport: T) -> Reliable<T> {
        Reliable {
            transport,
            link: self,
        }
    }

    fn bridge(
        &self,
        to_server: mpsc::Sender<TransportEvent>,
        to_transport: mpsc::Sender<TransportCommand>,
    ) -> Bridge<SessionPeers> {
        Bridge::new(
            SessionPeers::new(self.cfg.clone()),
            to_server,
            to_transport,
            &self.cfg,
            self.control_codec,
            self.retransmit_tick,
        )
    }
}

/// A transport with reliable delivery on top; see [`ReliableServerLink::wrap`].
pub struct Reliable<T> {
    transport: T,
    link: ReliableServerLink,
}

#[async_trait]
impl<T: ServerTransport> ServerTransport for Reliable<T> {
    type Error = T::Error;

    async fn run(
        self,
        events: mpsc::Sender<TransportEvent>,
        commands: mpsc::Receiver<TransportCommand>,
    ) -> Result<(), T::Error> {
        let (event_tx, event_rx) = mpsc::channel(LINK_BUFFER);
        let (command_tx, command_rx) = mpsc::channel(LINK_BUFFER);
        let bridge = self.link.bridge(events, command_tx).run(commands, event_rx);
        let network = self.transport.run(event_tx, command_rx);
        tokio::pin!(bridge, network);
        tokio::select! {
            result = &mut network => {
                // Pass on what the transport reported before it stopped.
                let _ = tokio::time::timeout(CLOSE_GRACE, bridge).await;
                result
            }
            () = &mut bridge => tokio::time::timeout(CLOSE_GRACE, network)
                .await
                .unwrap_or(Ok(())),
        }
    }
}

/// [`PeerSet`] for the multi-client server: one [`PerSession`] pipe per
/// [`SessionId`], with the handshake "established" gate.
struct SessionPeers {
    cfg: ReliabilityConfig,
    sessions: HashMap<SessionId, PerSession>,
}

impl SessionPeers {
    fn new(cfg: ReliabilityConfig) -> Self {
        Self {
            cfg,
            sessions: HashMap::new(),
        }
    }
}

impl PeerSet for SessionPeers {
    type In = TransportEvent;
    type Out = TransportCommand;
    type Key = (SessionId, bool);

    fn split_in(
        &mut self,
        event: TransportEvent,
    ) -> Result<((SessionId, bool), Envelope), TransportEvent> {
        match event {
            TransportEvent::Message(msg) => Ok(((msg.session_id, msg.protected), msg.envelope)),
            TransportEvent::Opened {
                session_id,
                identity,
                ..
            } => {
                self.sessions.insert(session_id, PerSession::new(&self.cfg));
                Err(TransportEvent::Opened {
                    session_id,
                    identity,
                    reliability: ReliabilitySupport::On,
                })
            }
            TransportEvent::Closed { session_id, .. } => {
                self.sessions.remove(&session_id);
                Err(event)
            }
        }
    }
    fn split_out(
        &mut self,
        command: TransportCommand,
    ) -> Result<((SessionId, bool), Envelope), TransportCommand> {
        match command {
            TransportCommand::Send(msg) => Ok(((msg.session_id, msg.protected), msg.envelope)),
            TransportCommand::Close(session_id) => {
                self.sessions.remove(&session_id);
                Err(command)
            }
        }
    }
    fn join_in(key: (SessionId, bool), env: Envelope) -> TransportEvent {
        TransportEvent::Message(SessionEnvelope {
            session_id: key.0,
            envelope: env,
            protected: key.1,
        })
    }
    fn join_out(key: (SessionId, bool), env: Envelope) -> TransportCommand {
        TransportCommand::Send(SessionEnvelope::new(key.0, env))
    }
    fn pipe_mut(&mut self, key: (SessionId, bool)) -> Option<&mut ReliablePipe> {
        self.sessions.get_mut(&key.0).map(|entry| &mut entry.pipe)
    }
    fn remove(&mut self, key: (SessionId, bool)) {
        self.sessions.remove(&key.0);
    }
    fn for_each_pipe(&mut self, mut f: impl FnMut((SessionId, bool), &mut ReliablePipe)) {
        for (sid, entry) in self.sessions.iter_mut() {
            f((*sid, false), &mut entry.pipe);
        }
    }
    fn inbound_ready(&mut self, key: (SessionId, bool), env: &Envelope) -> bool {
        let Some(entry) = self.sessions.get(&key.0) else {
            return false;
        };
        // Withhold game traffic (drop, no ACK) until the handshake lands; control
        // (route < 100) always passes.
        env.route_id < GAME_MESSAGES_START || entry.established
    }
    fn on_delivered(&mut self, key: (SessionId, bool), env: &Envelope) {
        if env.route_id == routes::HELLO {
            if let Some(entry) = self.sessions.get_mut(&key.0) {
                entry.established = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{commands, events, CommandTx, EventRx};
    use bytes::Bytes;
    use kudel_protocol::{ReliabilityMode, CURRENT_PROTOCOL_VERSION};
    use tokio::time::{sleep, timeout, Duration as TDuration};

    fn fast_cfg() -> ReliabilityConfig {
        ReliabilityConfig {
            initial_rto: TDuration::from_millis(20),
            min_rto: TDuration::from_millis(20),
            max_rto: TDuration::from_millis(40),
            ack_delay: TDuration::from_millis(5),
            default_ttl: TDuration::from_secs(10),
            max_retries: 100,
            ..ReliabilityConfig::default()
        }
    }

    fn hello_env() -> Envelope {
        // The decorator only inspects route/flags, not the HELLO body. msg_id 1 =
        // the first control sequence number (as the client's ReliableLink stamps it).
        Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1,
            0,
            routes::HELLO,
            1,
            ReliabilityMode::ReliableOrdered.to_flags(),
            Bytes::from_static(b"{}"),
        )
    }

    fn game_env() -> Envelope {
        Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1,
            0,
            300,
            0,
            ReliabilityMode::ReliableOrdered.to_flags(),
            Bytes::from_static(b"g"),
        )
    }

    fn disconnect_env() -> Envelope {
        Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1,
            0,
            routes::DISCONNECT,
            0,
            ReliabilityMode::Reliable.to_flags(),
            Bytes::from_static(b"{}"),
        )
    }

    #[tokio::test]
    async fn demuxes_two_sessions_independently() {
        let (t_in_tx, t_in_rx) = events(64);
        let (t_out_tx, mut t_out_rx) = commands(64);
        let (server_in_rx, server_out_tx) = ReliableServerLink::new(fast_cfg())
            .with_tick(TDuration::from_millis(10))
            .spawn(t_in_rx, t_out_tx);
        let (mut server_in_rx, server_out_tx) = (EventRx(server_in_rx), CommandTx(server_out_tx));

        let a = SessionId::new_v4();
        let b = SessionId::new_v4();

        // Both sessions handshake; both HELLOs reach the server, tagged by session.
        t_in_tx
            .send(SessionEnvelope::new(a, hello_env()))
            .await
            .unwrap();
        t_in_tx
            .send(SessionEnvelope::new(b, hello_env()))
            .await
            .unwrap();

        let mut seen = std::collections::HashSet::new();
        for _ in 0..2 {
            let se = timeout(TDuration::from_secs(1), server_in_rx.recv())
                .await
                .expect("delivered")
                .expect("open");
            assert_eq!(se.envelope.route_id, routes::HELLO);
            seen.insert(se.session_id);
        }
        assert_eq!(seen, std::collections::HashSet::from([a, b]));

        // Server sends a reliable game message to A only → stamped and routed to A.
        server_out_tx
            .send(SessionEnvelope::new(a, game_env()))
            .await
            .unwrap();
        sleep(TDuration::from_millis(30)).await;
        let mut game_to_a = 0;
        while let Ok(se) = t_out_rx.try_recv() {
            if se.envelope.route_id == 300 {
                assert_eq!(se.session_id, a, "game message must route only to A");
                assert!(se.envelope.msg_id >= 1, "link assigns a reliable sequence");
                game_to_a += 1;
            }
        }
        assert!(game_to_a >= 1, "A should have received the game message");
    }

    #[tokio::test]
    async fn send_window_overflow_injects_disconnect() {
        let cfg = ReliabilityConfig {
            send_window: 2,
            ..fast_cfg()
        };
        let (t_in_tx, t_in_rx) = events(64);
        let (t_out_tx, mut _t_out_rx) = commands(64);
        let (server_in_rx, server_out_tx) = ReliableServerLink::new(cfg)
            .with_tick(TDuration::from_millis(10))
            .spawn(t_in_rx, t_out_tx);
        let (mut server_in_rx, server_out_tx) = (EventRx(server_in_rx), CommandTx(server_out_tx));

        let sid = SessionId::new_v4();
        t_in_tx
            .send(SessionEnvelope::new(sid, hello_env()))
            .await
            .unwrap();
        // Drain the delivered HELLO.
        let _ = timeout(TDuration::from_secs(1), server_in_rx.recv())
            .await
            .unwrap();

        // No ACKs ever arrive; the 3rd reliable send exceeds the window of 2.
        for _ in 0..3 {
            server_out_tx
                .send(SessionEnvelope::new(sid, game_env()))
                .await
                .unwrap();
        }

        // The decorator injects a DISCONNECT toward the server for teardown.
        let mut saw_disconnect = false;
        for _ in 0..5 {
            match timeout(TDuration::from_secs(1), server_in_rx.recv()).await {
                Ok(Some(se)) if se.envelope.route_id == routes::DISCONNECT => {
                    saw_disconnect = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(
            saw_disconnect,
            "window overflow should inject a DISCONNECT to the server"
        );
    }

    #[tokio::test]
    async fn server_disconnect_bypasses_full_window_and_resets_session() {
        let cfg = ReliabilityConfig {
            send_window: 1,
            ..fast_cfg()
        };
        let (t_in_tx, t_in_rx) = events(64);
        let (t_out_tx, mut t_out_rx) = commands(64);
        let (server_in_rx, server_out_tx) = ReliableServerLink::new(cfg)
            .with_tick(TDuration::from_millis(10))
            .spawn(t_in_rx, t_out_tx);
        let (mut server_in_rx, server_out_tx) = (EventRx(server_in_rx), CommandTx(server_out_tx));

        let sid = SessionId::new_v4();
        t_in_tx
            .send(SessionEnvelope::new(sid, hello_env()))
            .await
            .unwrap();
        let _ = timeout(TDuration::from_secs(1), server_in_rx.recv())
            .await
            .unwrap();

        // Fill the game-channel send window and leave the message unacknowledged.
        server_out_tx
            .send(SessionEnvelope::new(sid, game_env()))
            .await
            .unwrap();
        let first_game = timeout(TDuration::from_secs(1), t_out_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_game.envelope.route_id, 300);
        assert_eq!(first_game.envelope.msg_id, 1);

        // Teardown must still reach the transport despite the full window.
        server_out_tx
            .send(SessionEnvelope::new(sid, disconnect_env()))
            .await
            .unwrap();
        let disconnect = timeout(TDuration::from_secs(1), t_out_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(disconnect.envelope.route_id, routes::DISCONNECT);

        // The link forgot the session: nothing is sent to it, not even retries.
        server_out_tx
            .send(SessionEnvelope::new(sid, game_env()))
            .await
            .unwrap();
        assert!(timeout(TDuration::from_millis(200), t_out_rx.recv())
            .await
            .is_err());
    }
}
