//! In-memory transport for testing and single-player games
//!
//! Re-exports the shared MemoryTransport from the client crate.

pub use kudel_client::transport::memory::{MemoryTransport, MemoryTransportError};
