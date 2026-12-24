//! What a server and its transport tell each other about connections.
//!
//! A transport reports a connection with [`TransportEvent::Opened`], passes its
//! messages on, and reports [`TransportEvent::Closed`] when the connection ends on
//! its own. The server answers with [`TransportCommand`]s. A session exists only
//! between `Opened` and `Closed` (or [`TransportCommand::Close`]), so a message
//! that arrives late can never bring a finished session back.

use crate::{SessionEnvelope, SessionId};

/// Who is on the other end of a connection.
///
/// Only transport code creates identities. They are never read from the network,
/// so a client cannot claim one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum PeerIdentity {
    /// The transport knows nothing about the player.
    #[default]
    Anonymous,
    /// An outside service vouches for the player.
    Verified {
        /// The service, for example `"steam"`.
        provider: &'static str,
        /// The player's id within that service.
        id: String,
    },
}

impl PeerIdentity {
    pub fn verified(provider: &'static str, id: impl Into<String>) -> Self {
        Self::Verified {
            provider,
            id: id.into(),
        }
    }

    pub fn is_verified(&self) -> bool {
        matches!(self, Self::Verified { .. })
    }
}

/// Whether a connection provides the library's delivery modes: retransmission,
/// ordering and removal of duplicates (see [`ReliabilityMode`](crate::ReliabilityMode)).
///
/// The client's `ClientConfig::reliability` must match, or its HELLO is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReliabilitySupport {
    /// No. The connection is either a plain ordered stream, such as WebSocket, or
    /// not reliable at all.
    #[default]
    Off,
    /// Yes, by the transport itself or by a reliability link on top of it.
    On,
    /// The connection loses and reorders nothing, so the client may choose.
    ClientChoice,
}

/// Why a connection ended.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CloseReason {
    /// The other side left on purpose.
    #[error("the other side left")]
    PeerLeft,
    /// The other side stopped answering.
    #[error("the other side stopped answering")]
    TimedOut,
    /// An established connection broke.
    #[error("connection lost: {0}")]
    Lost(String),
    /// The other side refused the connection.
    #[error("connection refused: {0}")]
    Rejected(String),
    /// The other side could not keep up with the traffic.
    #[error("the other side is too slow")]
    Overloaded,
    /// The other side broke the protocol.
    #[error("protocol violation: {0}")]
    ProtocolViolation(String),
    /// The transport itself does not work, for example a service is not running.
    #[error("transport unavailable: {0}")]
    Unavailable(String),
}

impl CloseReason {
    /// Whether the player did nothing to end the connection and may want it back.
    /// The server keeps a guest for resuming only in this case.
    pub fn may_return(&self) -> bool {
        matches!(self, Self::TimedOut | Self::Lost(_) | Self::Unavailable(_))
    }
}

/// From a transport to the server.
#[derive(Debug, Clone)]
pub enum TransportEvent {
    /// A new connection. Must come before its first message.
    Opened {
        session_id: SessionId,
        identity: PeerIdentity,
        reliability: ReliabilitySupport,
    },
    Message(SessionEnvelope),
    /// The connection ended without the server asking for it.
    Closed {
        session_id: SessionId,
        reason: CloseReason,
    },
}

impl TransportEvent {
    pub fn session_id(&self) -> SessionId {
        match self {
            Self::Opened { session_id, .. } | Self::Closed { session_id, .. } => *session_id,
            Self::Message(message) => message.session_id,
        }
    }
}

/// From the server to a transport.
#[derive(Debug, Clone)]
pub enum TransportCommand {
    Send(SessionEnvelope),
    /// Deliver what was sent to this session before, then forget it. No
    /// [`TransportEvent::Closed`] is expected in return.
    Close(SessionId),
}

impl TransportCommand {
    pub fn session_id(&self) -> SessionId {
        match self {
            Self::Send(message) => message.session_id,
            Self::Close(session_id) => *session_id,
        }
    }
}
