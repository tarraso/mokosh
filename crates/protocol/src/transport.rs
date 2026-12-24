//! Transport layer abstraction for Kudel
//!
//! This module defines the core Transport trait that allows Kudel
//! to work with different network protocols (WebSocket, TCP, QUIC, in-memory, etc.)
//! while keeping the client and server event loops transport-agnostic.

use crate::compat::mpsc;
use crate::{CloseReason, Envelope};
use async_trait::async_trait;

/// Transport layer abstraction for network communication
///
/// This trait allows Kudel to support multiple transport protocols
/// (WebSocket, TCP, QUIC, in-memory channels, etc.) while keeping the
/// event loop implementation transport-agnostic.
///
/// The Transport trait is symmetric - the same trait works for both
/// client-side and server-side transports. The only difference is:
/// - **Client**: Typically connects to a server
/// - **Server**: Typically accepts connections from clients
///
/// # Example: Implementing a custom transport
///
/// ```no_run
/// use async_trait::async_trait;
/// use kudel_protocol::transport::Transport;
/// use kudel_protocol::Envelope;
/// use tokio::sync::mpsc;
///
/// struct MyCustomTransport {
///     // Your transport-specific fields
/// }
///
/// #[async_trait]
/// impl Transport for MyCustomTransport {
///     type Error = std::io::Error;
///
///     async fn run(
///         self,
///         incoming_tx: mpsc::Sender<Envelope>,
///         mut outgoing_rx: mpsc::Receiver<Envelope>,
///     ) -> Result<(), Self::Error> {
///         // Implement your transport logic here
///         Ok(())
///     }
/// }
/// ```
// WASM has priority - doesn't support Send (single-threaded, futures-based)
#[cfg(feature = "wasm")]
#[async_trait(?Send)]
pub trait Transport: 'static {
    fn protected(&self) -> bool {
        false
    }
    /// Error type for this transport
    type Error: std::error::Error + 'static;

    /// Turns an error of this transport into the reason shown to the player.
    fn close_reason(error: &Self::Error) -> CloseReason {
        CloseReason::Unavailable(error.to_string())
    }

    /// Runs the transport layer, bridging envelope channels
    ///
    /// This method establishes connectivity (connect for clients, listen for servers)
    /// and runs a loop that:
    /// - Receives raw data from the network, decodes it into Envelopes,
    ///   and sends them to `incoming_tx`
    /// - Receives Envelopes from `outgoing_rx`, encodes them,
    ///   and sends them over the network
    ///
    /// # Arguments
    /// * `incoming_tx` - Channel to send received envelopes to the event loop
    /// * `outgoing_rx` - Channel to receive envelopes from the event loop
    ///
    /// # Returns
    /// Returns `Ok(())` when the transport is shut down gracefully,
    /// or an error if something went wrong.
    async fn run(
        self,
        incoming_tx: mpsc::Sender<Envelope>,
        outgoing_rx: mpsc::Receiver<Envelope>,
    ) -> Result<(), Self::Error>;
}

// Native requires Send for multi-threading with tokio (only if wasm is not enabled)
#[cfg(all(feature = "native", not(feature = "wasm")))]
#[async_trait]
pub trait Transport: Send + 'static {
    /// True only when the transport encrypts and authenticates its traffic
    /// (keyed UDP, QUIC), including through decorators. Guest resume requires it.
    fn protected(&self) -> bool {
        false
    }
    /// Error type for this transport
    type Error: std::error::Error + Send + Sync + 'static;

    /// Turns an error of this transport into the reason shown to the player.
    fn close_reason(error: &Self::Error) -> CloseReason {
        CloseReason::Unavailable(error.to_string())
    }

    /// Runs the transport layer, bridging envelope channels
    ///
    /// This method establishes connectivity (connect for clients, listen for servers)
    /// and runs a loop that:
    /// - Receives raw data from the network, decodes it into Envelopes,
    ///   and sends them to `incoming_tx`
    /// - Receives Envelopes from `outgoing_rx`, encodes them,
    ///   and sends them over the network
    ///
    /// # Arguments
    /// * `incoming_tx` - Channel to send received envelopes to the event loop
    /// * `outgoing_rx` - Channel to receive envelopes from the event loop
    ///
    /// # Returns
    /// Returns `Ok(())` when the transport is shut down gracefully,
    /// or an error if something went wrong.
    async fn run(
        self,
        incoming_tx: mpsc::Sender<Envelope>,
        outgoing_rx: mpsc::Receiver<Envelope>,
    ) -> Result<(), Self::Error>;
}

// Fallback for when neither native nor wasm is enabled (e.g., testing with --no-default-features)
#[cfg(not(any(feature = "native", feature = "wasm")))]
#[async_trait(?Send)]
pub trait Transport: 'static {
    fn protected(&self) -> bool {
        false
    }
    /// Error type for this transport
    type Error: std::error::Error + 'static;

    /// Turns an error of this transport into the reason shown to the player.
    fn close_reason(error: &Self::Error) -> CloseReason {
        CloseReason::Unavailable(error.to_string())
    }

    /// Runs the transport layer, bridging envelope channels
    ///
    /// This method establishes connectivity (connect for clients, listen for servers)
    /// and runs a loop that:
    /// - Receives raw data from the network, decodes it into Envelopes,
    ///   and sends them to `incoming_tx`
    /// - Receives Envelopes from `outgoing_rx`, encodes them,
    ///   and sends them over the network
    ///
    /// # Arguments
    /// * `incoming_tx` - Channel to send received envelopes to the event loop
    /// * `outgoing_rx` - Channel to receive envelopes from the event loop
    ///
    /// # Returns
    /// Returns `Ok(())` when the transport is shut down gracefully,
    /// or an error if something went wrong.
    async fn run(
        self,
        incoming_tx: mpsc::Sender<Envelope>,
        outgoing_rx: mpsc::Receiver<Envelope>,
    ) -> Result<(), Self::Error>;
}
