//! Reliability decorator for client transports (native-only).
//!
//! [`ReliableLink`] wraps an **unreliable** [`Transport`] (e.g. [`UdpClient`](crate::transport::udp::UdpClient))
//! and turns it into a *reliable, ordered* one by running the pure
//! [`ReliablePipe`](kudel_protocol::ReliablePipe) state machine below the event loop. The [`Client`](crate::Client)
//! then stays reliability-agnostic: it emits `Envelope`s carrying reliability
//! flags and receives delivered ones, never knowing whether reliability came
//! from TCP (bare WebSocket) or from this link (UDP).
//!
//! ```text
//! app_out → ReliabilityMode::from_flags → pipe.stamp_outgoing → inner socket
//! inner socket → pipe.handle_incoming (ACK→on_ack; deliver rest) → app_in
//! timer → pipe.tick → retransmits + ACKs → inner socket ; drops → MESSAGE_DROPPED → app_in
//! ```
//!
//! For a reliable transport you simply **do not wrap** — zero code, zero cost.
//!
//! Browsers cannot open UDP sockets, so this decorator is native-only; WASM
//! clients keep using `BrowserWebSocketClient` unwrapped.

use super::Transport;
use crate::compat::mpsc;
use async_trait::async_trait;
use kudel_protocol::{
    Bridge, CloseReason, CodecType, Envelope, PeerSet, ReliabilityConfig, ReliablePipe,
};
use std::time::Duration;

/// Channel buffer between the decorator and the wrapped transport.
const LINK_BUFFER: usize = 256;

/// Time the application has to take the last messages of a finished transport.
const DRAIN_GRACE: Duration = Duration::from_secs(1);

/// Wraps an unreliable [`Transport`] with the reliability layer (ACK +
/// retransmit + ordering + per-mode TTL), presenting a reliable `Transport`.
pub struct ReliableLink<T: Transport> {
    inner: T,
    cfg: ReliabilityConfig,
    control_codec: CodecType,
    retransmit_tick: Duration,
}

impl<T: Transport> ReliableLink<T> {
    /// Wraps `inner` with reliability configured by `cfg`. The retransmit/ACK
    /// timer defaults to 25ms and the control codec (used for ACK / DISCONNECT /
    /// MESSAGE_DROPPED framing) to JSON — match the peer's control codec.
    pub fn new(inner: T, cfg: ReliabilityConfig) -> Self {
        Self {
            inner,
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

    /// Overrides the control codec used to frame ACK / DISCONNECT / MESSAGE_DROPPED
    /// (must match the peer's control codec; default JSON).
    pub fn with_control_codec(mut self, codec: CodecType) -> Self {
        self.control_codec = codec;
        self
    }
}

/// [`PeerSet`] for a single peer (the client): one pipe, no session map, no
/// handshake gate — the defaults make it a pure pass-through.
struct SinglePeer {
    pipe: ReliablePipe,
}

impl SinglePeer {
    fn new(cfg: &ReliabilityConfig) -> Self {
        Self {
            pipe: ReliablePipe::new(cfg.clone()),
        }
    }
}

impl PeerSet for SinglePeer {
    type In = Envelope;
    type Out = Envelope;
    type Key = ();

    fn split_in(&mut self, env: Envelope) -> Result<((), Envelope), Envelope> {
        Ok(((), env))
    }
    fn split_out(&mut self, env: Envelope) -> Result<((), Envelope), Envelope> {
        Ok(((), env))
    }
    fn join_in(_key: (), env: Envelope) -> Envelope {
        env
    }
    fn join_out(_key: (), env: Envelope) -> Envelope {
        env
    }
    fn pipe_mut(&mut self, _key: ()) -> Option<&mut ReliablePipe> {
        Some(&mut self.pipe)
    }
    fn remove(&mut self, _key: ()) {}
    fn for_each_pipe(&mut self, mut f: impl FnMut((), &mut ReliablePipe)) {
        f((), &mut self.pipe);
    }
}

#[async_trait]
impl<T: Transport> Transport for ReliableLink<T> {
    fn protected(&self) -> bool {
        self.inner.protected()
    }
    type Error = T::Error;

    fn close_reason(error: &Self::Error) -> CloseReason {
        T::close_reason(error)
    }

    async fn run(
        self,
        app_in_tx: mpsc::Sender<Envelope>,
        app_out_rx: mpsc::Receiver<Envelope>,
    ) -> Result<(), Self::Error> {
        let ReliableLink {
            inner,
            cfg,
            control_codec,
            retransmit_tick,
        } = self;

        // Channels between this decorator and the wrapped transport.
        let (inner_in_tx, inner_in_rx) = mpsc::channel::<Envelope>(LINK_BUFFER);
        let (inner_out_tx, inner_out_rx) = mpsc::channel::<Envelope>(LINK_BUFFER);

        // The shared bridge runs the reliability state machine below the loop.
        let bridge = Bridge::new(
            SinglePeer::new(&cfg),
            app_in_tx,    // → app (event loop)
            inner_out_tx, // → network (wrapped transport)
            &cfg,
            control_codec,
            retransmit_tick,
        );
        let network = inner.run(inner_in_tx, inner_out_rx);
        let bridge = bridge.run(app_out_rx, inner_in_rx);
        tokio::pin!(network, bridge);
        tokio::select! {
            biased;
            result = &mut network => {
                // Pass on what arrived before the end: often a DISCONNECT that says why.
                let _ = tokio::time::timeout(DRAIN_GRACE, bridge).await;
                result
            }
            _ = &mut bridge => {
                // Give the transport a bounded chance to drain the final DISCONNECT.
                match tokio::time::timeout(Duration::from_millis(100), &mut network).await {
                    Ok(result) => result,
                    Err(_) => Ok(()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use kudel_protocol::messages::routes;
    use kudel_protocol::{
        ack_channel, Ack, EnvelopeFlags, ReliabilityMode, CURRENT_PROTOCOL_VERSION,
    };
    use std::sync::{Arc, Mutex};
    use tokio::time::{sleep, Duration as TDuration};

    /// A mock inner transport: records everything the link sends to the "network"
    /// in `sent`, and lets the test push envelopes "from the network" via `inject_rx`.
    struct MockInner {
        sent: Arc<Mutex<Vec<Envelope>>>,
        inject_rx: mpsc::Receiver<Envelope>,
    }

    #[async_trait]
    impl Transport for MockInner {
        type Error = std::io::Error;

        async fn run(
            self,
            incoming_tx: mpsc::Sender<Envelope>,
            mut outgoing_rx: mpsc::Receiver<Envelope>,
        ) -> Result<(), Self::Error> {
            let MockInner {
                sent,
                mut inject_rx,
            } = self;
            loop {
                tokio::select! {
                    maybe = outgoing_rx.recv() => {
                        let Some(env) = maybe else { break };
                        sent.lock().unwrap().push(env);
                    }
                    maybe = inject_rx.recv() => {
                        if let Some(env) = maybe {
                            if incoming_tx.send(env).await.is_err() { break; }
                        }
                    }
                }
            }
            Ok(())
        }
    }

    struct PendingInner(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for PendingInner {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    #[async_trait]
    impl Transport for PendingInner {
        type Error = std::io::Error;
        async fn run(
            self,
            _incoming: mpsc::Sender<Envelope>,
            _outgoing: mpsc::Receiver<Envelope>,
        ) -> Result<(), Self::Error> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn cancelling_link_drops_inner_transport_without_detached_task() {
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let link = ReliableLink::new(PendingInner(dropped.clone()), ReliabilityConfig::default());
        let (incoming, _rx) = mpsc::channel(10);
        let (_outgoing, rx) = mpsc::channel(10);
        let task = tokio::spawn(link.run(incoming, rx));
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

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

    fn game_env(mode: ReliabilityMode, seq: u64, payload: &'static [u8]) -> Envelope {
        Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            1,
            0,
            100,
            seq,
            mode.to_flags(),
            Bytes::from_static(payload),
        )
    }

    /// `(sent-on-wire, inject-from-network, app→link, link→app)`.
    type LinkHarness = (
        Arc<Mutex<Vec<Envelope>>>,
        mpsc::Sender<Envelope>,
        mpsc::Sender<Envelope>,
        mpsc::Receiver<Envelope>,
    );

    fn spawn_link() -> LinkHarness {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let (inject_tx, inject_rx) = mpsc::channel(16);
        let inner = MockInner {
            sent: sent.clone(),
            inject_rx,
        };
        let link = ReliableLink::new(inner, fast_cfg()).with_tick(TDuration::from_millis(10));
        let (app_in_tx, app_in_rx) = mpsc::channel(16);
        let (app_out_tx, app_out_rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let _ = link.run(app_in_tx, app_out_rx).await;
        });
        (sent, inject_tx, app_out_tx, app_in_rx)
    }

    #[tokio::test]
    async fn stamps_and_retransmits_until_acked() {
        let (sent, inject_tx, app_out_tx, _app_in_rx) = spawn_link();

        // App sends a ReliableOrdered game message (unstamped: msg_id 0).
        app_out_tx
            .send(game_env(ReliabilityMode::ReliableOrdered, 0, b"hi"))
            .await
            .unwrap();

        // Unacked ⇒ retransmitted a few times.
        sleep(TDuration::from_millis(90)).await;
        {
            let s = sent.lock().unwrap();
            assert!(s.len() >= 2, "should retransmit (got {})", s.len());
            assert_eq!(s[0].msg_id, 1, "link assigns the reliable game sequence");
            assert_eq!(s[0].route_id, 100);
        }

        // ACK seq 1 on the game channel ⇒ retransmits stop.
        let ack = Ack {
            channel: ack_channel::GAME,
            cumulative_ack: 1,
            ack_bitmap: 0,
        };
        let codec = CodecType::from_id(1).unwrap();
        let ack_env = Envelope::new_simple(
            CURRENT_PROTOCOL_VERSION,
            codec.id(),
            0,
            routes::ACK,
            0,
            EnvelopeFlags::empty(),
            codec.encode(&ack).unwrap(),
        );
        inject_tx.send(ack_env).await.unwrap();

        sleep(TDuration::from_millis(30)).await;
        let count = sent.lock().unwrap().len();
        sleep(TDuration::from_millis(60)).await;
        assert_eq!(
            sent.lock().unwrap().len(),
            count,
            "no more retransmits after ACK"
        );
    }

    #[tokio::test]
    async fn delivers_inbound_and_emits_ack() {
        let (sent, inject_tx, _app_out_tx, mut app_in_rx) = spawn_link();

        // Network delivers a ReliableOrdered game message (seq 1).
        inject_tx
            .send(game_env(ReliabilityMode::ReliableOrdered, 1, b"payload"))
            .await
            .unwrap();

        // It is delivered to the app...
        let delivered = tokio::time::timeout(TDuration::from_secs(1), app_in_rx.recv())
            .await
            .expect("delivered in time")
            .expect("channel open");
        assert_eq!(delivered.route_id, 100);
        assert_eq!(delivered.payload, Bytes::from_static(b"payload"));

        // ...and an ACK is emitted back onto the wire.
        sleep(TDuration::from_millis(40)).await;
        let acked = sent
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.route_id == routes::ACK);
        assert!(acked, "an ACK should be sent for the reliable message");
    }
}
