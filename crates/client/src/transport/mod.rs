/// In-memory transport for tests and for a player whose server runs in the same process.
pub mod memory {
    pub use kudel_protocol::memory::{MemoryTransport, MemoryTransportError};
}

#[cfg(feature = "native")]
pub mod websocket;

#[cfg(feature = "native")]
pub mod udp;

#[cfg(all(feature = "quic", not(feature = "wasm")))]
pub mod quic;

/// Reliability decorator (`ReliableLink<T>`) — native-only; browsers can't open UDP.
#[cfg(feature = "native")]
pub mod reliable;

#[cfg(feature = "wasm")]
pub mod browser_websocket;

// Re-export the Transport trait from protocol
pub use kudel_protocol::Transport;

#[cfg(feature = "native")]
pub use reliable::ReliableLink;

/// Default transport type (platform-specific)
///
/// - Native platforms: WebSocket using tokio-tungstenite
/// - WASM/Browser: Browser WebSocket API
#[cfg(all(feature = "native", not(feature = "wasm")))]
pub type DefaultTransport = websocket::WebSocketClient;

#[cfg(feature = "wasm")]
pub type DefaultTransport = browser_websocket::BrowserWebSocketClient;
