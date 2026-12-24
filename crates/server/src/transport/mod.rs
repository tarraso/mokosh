//! Transports that connect many clients to one [`Server`](crate::Server).

pub mod admission;
pub mod memory;
pub mod mux;
#[cfg(feature = "quic")]
pub mod quic;
pub mod reliable;
pub mod udp;
pub mod websocket;

pub use kudel_protocol::{
    CloseReason, PeerIdentity, ReliabilitySupport, TransportCommand, TransportEvent,
};
pub use memory::{MemoryConnector, MemoryServer};
pub use mux::{Mux, MuxError};
pub use reliable::{Reliable, ReliableServerLink};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Channel buffer between a transport and whatever runs above it.
const CHANNEL_CAPACITY: usize = 256;

/// The server side of a transport: many clients behind one pair of channels.
///
/// # Contract
///
/// - Report [`Opened`](TransportEvent::Opened) with a fresh random id before the
///   first message of a connection.
/// - Report [`Closed`](TransportEvent::Closed) once when a connection ends by
///   itself. After [`Close`](TransportCommand::Close) the server has already
///   forgotten the session, so a late `Closed` is harmless and not required.
/// - On [`Close`](TransportCommand::Close) deliver what was sent before, then drop
///   the connection.
/// - Return when `commands` is closed, after everything queued has been sent. The
///   caller can then await the transport instead of guessing how long to sleep.
/// - Never let one slow client block the others.
#[async_trait]
pub trait ServerTransport: Send + 'static {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Serves clients until the server drops its end of `commands`.
    async fn run(
        self,
        events: mpsc::Sender<TransportEvent>,
        commands: mpsc::Receiver<TransportCommand>,
    ) -> Result<(), Self::Error>;

    /// Starts the transport in a task and returns the channels for
    /// [`Server`](crate::Server). To stop it, drop the server and await the task.
    #[allow(clippy::type_complexity)]
    fn start(
        self,
    ) -> (
        mpsc::Receiver<TransportEvent>,
        mpsc::Sender<TransportCommand>,
        JoinHandle<Result<(), Self::Error>>,
    )
    where
        Self: Sized,
    {
        let (event_tx, event_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (command_tx, command_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let task = tokio::spawn(self.run(event_tx, command_rx));
        (event_rx, command_tx, task)
    }
}

/// Default transport type (WebSocket)
///
/// This is the recommended transport for most use cases.
pub type DefaultTransport = websocket::WebSocketServer;
