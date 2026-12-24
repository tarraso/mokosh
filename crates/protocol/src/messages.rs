//! Control messages for Kudel protocol
//!
//! Control messages (route_id < 100) handle protocol-level operations:
//! - HELLO/HELLO_OK/HELLO_ERROR: version negotiation and connection establishment
//! - AUTH_REQUEST/AUTH_RESPONSE: authentication
//! - DISCONNECT: graceful disconnection
//! - PING/PONG: keepalive and latency measurement

use serde::{Deserialize, Serialize};

/// Control message route IDs (< 100)
pub mod routes {
    pub const RESUME_REQUEST: u16 = 50;
    pub const RESUME_ACCEPTED: u16 = 51;
    pub const RESUME_ERROR: u16 = 52;
    pub const RESUME_SNAPSHOT: u16 = 53;
    pub const SNAPSHOT_APPLIED: u16 = 54;
    pub const RESUME_READY: u16 = 55;
    /// HELLO message (Client → Server): initial handshake
    pub const HELLO: u16 = 1;

    /// HELLO_OK message (Server → Client): handshake accepted
    pub const HELLO_OK: u16 = 2;

    /// HELLO_ERROR message (Server → Client): handshake rejected
    pub const HELLO_ERROR: u16 = 3;

    /// AUTH_REQUEST message (Client → Server): authentication request
    pub const AUTH_REQUEST: u16 = 10;

    /// AUTH_RESPONSE message (Server → Client): authentication response
    pub const AUTH_RESPONSE: u16 = 11;

    /// DISCONNECT message (bidirectional): graceful disconnection
    pub const DISCONNECT: u16 = 20;

    /// PING message (bidirectional): keepalive request
    pub const PING: u16 = 30;

    /// PONG message (bidirectional): keepalive response
    pub const PONG: u16 = 31;

    /// ACK message (bidirectional): acknowledges received reliable messages.
    ///
    /// ACKs are themselves sent unreliably (no reliability flags, msg_id = 0)
    /// so they never trigger acknowledgement of acknowledgements.
    pub const ACK: u16 = 40;

    /// MESSAGE_DROPPED (link layer → event loop, in-process only): a reliable
    /// message was given up on (TTL / retry cap). Injected by the reliability
    /// decorator into the incoming stream so the event loop can surface it
    /// (`GameEvent::MessageDropped` / client `dropped_tx`). Never sent on the wire.
    pub const MESSAGE_DROPPED: u16 = 41;

    /// SKIP (bidirectional): the sender gave up on the reliable game message whose
    /// sequence number is in `msg_id`. Has no payload, is acknowledged like the
    /// message itself and never reaches the event loop.
    pub const SKIP: u16 = 44;

    /// UDP transport challenge used to validate a peer's return path before
    /// allocating a session. Handled below the protocol event loops.
    pub const UDP_ADDRESS_CHALLENGE: u16 = 42;

    /// UDP transport response that echoes an address-validation cookie and the
    /// original HELLO. Handled below the protocol event loops.
    pub const UDP_ADDRESS_RESPONSE: u16 = 43;
}

/// Reliability channel identifiers carried in an [`Ack`].
///
/// Endpoints maintain two independent sequence spaces per peer so the handshake
/// can be made reliable without colliding with game traffic.
pub mod ack_channel {
    /// Control channel (route_id < 100): HELLO/AUTH handshake.
    pub const CONTROL: u8 = 0;
    /// Game channel (route_id >= 100): application messages.
    pub const GAME: u8 = 1;
}

/// Game messages start from route_id >= 100
pub const GAME_MESSAGES_START: u16 = 100;

/// HELLO message sent by client to initiate connection
///
/// This is the first message sent after WebSocket connection is established.
/// The client proposes its protocol version and indicates the minimum version it supports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    /// Request a guest session that survives fresh protected UDP transports.
    #[serde(default)]
    pub guest_resume: bool,
    /// Client's preferred protocol version
    pub protocol_version: u16,

    /// Minimum protocol version the client supports
    pub min_protocol_version: u16,

    /// Codec ID the client will use (JSON=1, Postcard=2, Raw=3)
    pub codec_id: u8,

    /// Schema hash for message structure compatibility
    pub schema_hash: u64,

    /// Whether the client has the reliability layer enabled. The server rejects
    /// the handshake on mismatch (both ends must agree). Defaults to `false` for
    /// backward-compatible decoding of older peers.
    #[serde(default)]
    pub reliability: bool,
}

/// HELLO_OK message sent by server when handshake is accepted
///
/// The server confirms the negotiated protocol version and provides
/// information about authentication requirements.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloOk {
    /// Server's protocol version (negotiated version to use)
    pub server_version: u16,

    /// Session ID (empty until authentication is complete)
    pub session_id: String,

    /// Whether authentication is required before sending game messages
    pub auth_required: bool,

    /// Available authentication methods (e.g., ["steam", "google", "passcode"])
    pub available_auth_methods: Vec<String>,

    /// Whether the server has the reliability layer enabled (echoes the
    /// negotiated state). Defaults to `false` for backward-compatible decoding.
    #[serde(default)]
    pub reliability: bool,
}

/// HELLO_ERROR message sent by server when handshake is rejected
///
/// Provides the reason for rejection and a human-readable error message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloError {
    /// The reason for rejection
    pub reason: ErrorReason,

    /// Human-readable error message
    pub message: String,

    /// Expected schema hash (for SchemaMismatch errors)
    ///
    /// When the server rejects a connection due to schema mismatch,
    /// this field contains the server's expected schema hash for debugging.
    #[serde(default)]
    pub expected_schema_hash: u64,
}

/// Reasons why a HELLO handshake might be rejected
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorReason {
    /// Client and server protocol versions are incompatible
    VersionMismatch,

    /// Client and server message schemas are incompatible
    SchemaMismatch,

    /// Server has reached maximum connection capacity
    ServerFull,

    /// Server is undergoing maintenance
    Maintenance,

    /// Client and server disagree on whether the reliability layer is enabled
    ReliabilityMismatch,

    /// The game does not let this player in (since v2.1)
    Refused,
}

/// First version whose clients know every reason below. A client that cannot read
/// a reason takes it for a lost connection and may reconnect forever.
const ALL_REASONS: u16 = 0x0201;

impl ErrorReason {
    /// The closest reason a client of this version can read. It must not be one
    /// that invites the client to try again.
    pub fn for_client(self, protocol_version: u16) -> Self {
        match self {
            Self::Refused if protocol_version < ALL_REASONS => Self::VersionMismatch,
            reason => reason,
        }
    }
}

impl DisconnectReason {
    /// The closest reason a client of this version can read.
    pub fn for_client(self, protocol_version: u16) -> Self {
        match self {
            Self::Replaced if protocol_version < ALL_REASONS => Self::ClientRequested,
            reason => reason,
        }
    }
}

impl std::fmt::Display for ErrorReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ErrorReason::VersionMismatch => write!(f, "VersionMismatch"),
            ErrorReason::SchemaMismatch => write!(f, "SchemaMismatch"),
            ErrorReason::ServerFull => write!(f, "ServerFull"),
            ErrorReason::Maintenance => write!(f, "Maintenance"),
            ErrorReason::ReliabilityMismatch => write!(f, "ReliabilityMismatch"),
            ErrorReason::Refused => write!(f, "Refused"),
        }
    }
}

/// AUTH_REQUEST message sent by client to authenticate
///
/// Contains the authentication method and credentials/token data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthRequest {
    /// Authentication method (e.g., "passcode", "steam", "google")
    pub method: String,

    /// Authentication credentials (format depends on method)
    /// - passcode: UTF-8 string passcode
    /// - steam: Steam session ticket bytes
    /// - google: Google OAuth token
    pub credentials: Vec<u8>,
}

/// AUTH_RESPONSE message sent by server after authentication attempt
///
/// Indicates success or failure and optionally provides a session ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthResponse {
    /// Whether authentication was successful
    pub success: bool,

    /// Session ID assigned by server (only present on success)
    pub session_id: Option<String>,

    /// Error message (only present on failure)
    pub error_message: Option<String>,
}

/// DISCONNECT message sent by either client or server for graceful disconnection
///
/// Provides a reason code and optional message for the disconnection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Disconnect {
    /// The reason for disconnection
    pub reason: DisconnectReason,

    /// Optional human-readable message
    pub message: String,
}

/// Reasons for disconnection
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisconnectReason {
    /// Client requested disconnection
    ClientRequested,

    /// Server is shutting down
    ServerShutdown,

    /// Connection idle timeout
    Timeout,

    /// Protocol error
    ProtocolError,

    /// Authentication failed
    AuthenticationFailed,

    /// Replay attack detected (duplicate message ID)
    ReplayAttack,

    /// Rate limit exceeded
    RateLimitExceeded,

    /// Message too old (TTL expired)
    MessageTooOld,

    /// Protocol violation (generic)
    ProtocolViolation,

    /// Peer fell too far behind on acknowledgements (send window exceeded)
    Overloaded,

    /// The same player connected again; the newer connection stays (since v2.1)
    Replaced,
}

impl std::fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DisconnectReason::ClientRequested => write!(f, "ClientRequested"),
            DisconnectReason::ServerShutdown => write!(f, "ServerShutdown"),
            DisconnectReason::Timeout => write!(f, "Timeout"),
            DisconnectReason::ProtocolError => write!(f, "ProtocolError"),
            DisconnectReason::AuthenticationFailed => write!(f, "AuthenticationFailed"),
            DisconnectReason::ReplayAttack => write!(f, "ReplayAttack"),
            DisconnectReason::RateLimitExceeded => write!(f, "RateLimitExceeded"),
            DisconnectReason::MessageTooOld => write!(f, "MessageTooOld"),
            DisconnectReason::ProtocolViolation => write!(f, "ProtocolViolation"),
            DisconnectReason::Overloaded => write!(f, "Overloaded"),
            DisconnectReason::Replaced => write!(f, "Replaced"),
        }
    }
}

/// PING message for keepalive and latency measurement
///
/// The sender includes a timestamp, and the receiver should echo it back in a PONG.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ping {
    /// Timestamp when PING was sent (milliseconds since epoch)
    pub timestamp: u64,
}

/// PONG message in response to PING
///
/// Echoes back the timestamp from the PING message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pong {
    /// Timestamp from the original PING message
    pub timestamp: u64,
}

/// ACK message acknowledging received reliable messages on one channel.
///
/// Uses a cumulative acknowledgement plus a selective bitmap (SACK-style) so a
/// single ACK can confirm many messages and tolerate reordering / gaps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    /// Which sequence space this ACK refers to (see [`routes::ACK`] and
    /// [`ack_channel`]): `0` = control, `1` = game.
    pub channel: u8,

    /// Cumulative acknowledgement: every sequence number `<= cumulative_ack`
    /// has been received.
    pub cumulative_ack: u64,

    /// Selective acknowledgement bitmap. Bit `i` set means
    /// `cumulative_ack + 1 + i` was received (covers a 64-wide window above the
    /// cumulative point — see `reliability::ACK_WINDOW`).
    pub ack_bitmap: u64,
}

/// Payload of a [`routes::MESSAGE_DROPPED`] envelope: identifies a reliable
/// message the link layer gave up on. In-process only (decorator → event loop).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDropped {
    /// Sequence number (envelope `msg_id`) of the dropped message.
    pub seq: u64,
    /// Route of the dropped message.
    pub route_id: u16,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hello_serialization() {
        let hello = Hello {
            guest_resume: false,
            protocol_version: 0x0100,
            min_protocol_version: 0x0100,
            codec_id: 1,
            schema_hash: 0x1234567890ABCDEF,
            reliability: false,
        };

        let json = serde_json::to_string(&hello).unwrap();
        let deserialized: Hello = serde_json::from_str(&json).unwrap();

        assert_eq!(hello, deserialized);
    }

    #[test]
    fn test_hello_ok_serialization() {
        let hello_ok = HelloOk {
            server_version: 0x0100,
            session_id: String::new(),
            auth_required: false,
            available_auth_methods: vec![],
            reliability: false,
        };

        let json = serde_json::to_string(&hello_ok).unwrap();
        let deserialized: HelloOk = serde_json::from_str(&json).unwrap();

        assert_eq!(hello_ok, deserialized);
    }

    #[test]
    fn test_hello_error_serialization() {
        let hello_error = HelloError {
            reason: ErrorReason::VersionMismatch,
            message: "Client version too old".to_string(),
            expected_schema_hash: 0,
        };

        let json = serde_json::to_string(&hello_error).unwrap();
        let deserialized: HelloError = serde_json::from_str(&json).unwrap();

        assert_eq!(hello_error, deserialized);
    }

    #[test]
    fn test_hello_error_with_schema_hash() {
        let hello_error = HelloError {
            reason: ErrorReason::SchemaMismatch,
            message: "Schema mismatch".to_string(),
            expected_schema_hash: 0x1234_5678_90AB_CDEF,
        };

        let json = serde_json::to_string(&hello_error).unwrap();
        let deserialized: HelloError = serde_json::from_str(&json).unwrap();

        assert_eq!(hello_error, deserialized);
        assert_eq!(deserialized.expected_schema_hash, 0x1234_5678_90AB_CDEF);
    }

    #[test]
    fn test_error_reason_display() {
        assert_eq!(ErrorReason::VersionMismatch.to_string(), "VersionMismatch");
        assert_eq!(ErrorReason::ServerFull.to_string(), "ServerFull");
    }

    #[test]
    fn test_auth_request_serialization() {
        let auth_request = AuthRequest {
            method: "passcode".to_string(),
            credentials: b"my-secret-passcode".to_vec(),
        };

        let json = serde_json::to_string(&auth_request).unwrap();
        let deserialized: AuthRequest = serde_json::from_str(&json).unwrap();

        assert_eq!(auth_request, deserialized);
        assert_eq!(auth_request.method, "passcode");
        assert_eq!(auth_request.credentials, b"my-secret-passcode");
    }

    #[test]
    fn test_auth_response_success() {
        let auth_response = AuthResponse {
            success: true,
            session_id: Some("session-123".to_string()),
            error_message: None,
        };

        let json = serde_json::to_string(&auth_response).unwrap();
        let deserialized: AuthResponse = serde_json::from_str(&json).unwrap();

        assert_eq!(auth_response, deserialized);
        assert!(auth_response.success);
        assert_eq!(auth_response.session_id, Some("session-123".to_string()));
    }

    #[test]
    fn test_auth_response_failure() {
        let auth_response = AuthResponse {
            success: false,
            session_id: None,
            error_message: Some("Invalid passcode".to_string()),
        };

        let json = serde_json::to_string(&auth_response).unwrap();
        let deserialized: AuthResponse = serde_json::from_str(&json).unwrap();

        assert_eq!(auth_response, deserialized);
        assert!(!auth_response.success);
        assert_eq!(
            auth_response.error_message,
            Some("Invalid passcode".to_string())
        );
    }
}
