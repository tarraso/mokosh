//! # Kudel
//!
//! A networking library for Godot game engine with support for:
//! - Custom protocol with versioning and schema validation
//! - Multiple codec support (JSON, Postcard, raw bytes)
//! - Client-side prediction and server reconciliation
//! - Authentication and authorization
//!
//! ## Components
//!
//! - `kudel-protocol`: Core protocol definitions and envelope format
//! - `kudel-server`: Server-side event loop and connection handling
//! - `kudel-client`: Client-side event loop and connection management
//!
//! ## Example
//!
//! See the `examples/` directory for usage examples.

pub use kudel_client as client;
pub use kudel_protocol as protocol;

#[cfg(feature = "kudel-server")]
pub use kudel_server as server;

#[cfg(feature = "kudel-simulation")]
pub use kudel_simulation as simulation;

/// Compiles the code in the README.
#[cfg(all(doctest, feature = "native"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
