//! Integration tests for authentication flow
//!
//! Tests the full authentication lifecycle:
//! - HELLO handshake
//! - AUTH_REQUEST/AUTH_RESPONSE exchange
//! - State transitions (Connected → AuthPending → Authorized)
//! - Game message rejection before auth

use kudel_client::transport::udp::UdpClient;
use kudel_client::transport::ReliableLink;
use kudel_client::{Client, ClientConfig, ClientError, ClientExit, ClientHandle};
use kudel_protocol::{
    auth::{AuthProvider, AuthResult, MockAuthProvider},
    compression::NoCompressor,
    encryption::NoEncryptor,
    messages::{AuthRequest, AuthResponse, DisconnectReason},
    CodecType, ReliabilityConfig, ReliabilityMode, Transport,
};
use kudel_protocol_derive::GameMessage;
use kudel_server::transport::{
    udp::UdpServer, MemoryServer, PeerIdentity, ReliableServerLink, ServerTransport,
};
use kudel_server::{GameEvent, Server, ServerConfig};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const KEY: [u8; 32] = [7; 32];

#[derive(Debug, Clone, Serialize, Deserialize, GameMessage)]
#[route_id = 100]
struct Hi(u32);

fn json() -> CodecType {
    CodecType::from_id(1).unwrap()
}

/// Runs a server that requires authentication.
fn serve(transport: impl ServerTransport) -> mpsc::UnboundedReceiver<GameEvent> {
    let (incoming, outgoing, _task) = transport.start();
    let config = ServerConfig {
        auth_required: true,
        ..Default::default()
    };
    let mut server = Server::with_full_config(
        incoming,
        outgoing,
        json(),
        json(),
        config,
        None,
        Some(Arc::new(MockAuthProvider)),
        NoCompressor,
        NoEncryptor,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(event) = server.tick().await {
            if let Some(event) = event {
                let _ = tx.send(event);
            }
        }
    });
    rx
}

type Running = JoinHandle<Result<ClientExit, ClientError>>;

async fn play<T: Transport>(
    transport: T,
    reliability: Option<ReliabilityConfig>,
) -> (ClientHandle, Running) {
    let (in_tx, in_rx) = mpsc::channel(64);
    let (out_tx, out_rx) = mpsc::channel(64);
    let config = ClientConfig {
        reliability,
        ..Default::default()
    };
    let mut client = Client::with_full_config(
        in_rx,
        out_tx,
        json(),
        json(),
        config,
        None,
        NoCompressor,
        NoEncryptor,
        None,
    );
    client.connect().await.unwrap();
    let handle = client.handle();
    (
        handle,
        tokio::spawn(client.run_with(transport, in_tx, out_rx)),
    )
}

/// HELLO, login, then a game message.
async fn log_in_and_play(handle: ClientHandle, mut events: mpsc::UnboundedReceiver<GameEvent>) {
    let id = timeout(WAIT, handle.authenticate("mock", b"me")).await;
    assert_eq!(id.unwrap().unwrap().as_deref(), Some("mock-session-2"));
    handle
        .send_message(json(), &Hi(7), ReliabilityMode::ReliableOrdered, None)
        .unwrap();
    let envelope = timeout(WAIT, async {
        loop {
            if let GameEvent::GameMessage { envelope, .. } = events.recv().await.unwrap() {
                return envelope;
            }
        }
    });
    let envelope = envelope.await.unwrap();
    assert_eq!(json().decode::<Hi>(&envelope.payload).unwrap().0, 7);

    let again = timeout(WAIT, handle.authenticate("mock", b"me")).await;
    assert!(matches!(
        again.unwrap(),
        Err(ClientError::InvalidStateTransition(_))
    ));
}

#[tokio::test]
async fn player_logs_in_and_plays_in_memory() {
    let (server, connector) = MemoryServer::new();
    let events = serve(server);
    let transport = connector.connect(PeerIdentity::Anonymous).unwrap();
    let (handle, _client) = play(transport, None).await;
    log_in_and_play(handle, events).await;
}

#[tokio::test]
async fn player_logs_in_and_plays_over_udp() {
    let (ready, address) = oneshot::channel();
    let udp = UdpServer::new("127.0.0.1:0".parse().unwrap())
        .with_datagram_encryption(KEY)
        .with_ready(ready);
    let reliability = ReliabilityConfig::default();
    let events = serve(ReliableServerLink::new(reliability.clone()).wrap(udp));
    let udp = UdpClient::new(address.await.unwrap().to_string()).with_datagram_encryption(KEY);
    let transport = ReliableLink::new(udp, reliability.clone());
    let (handle, _client) = play(transport, Some(reliability)).await;
    log_in_and_play(handle, events).await;
}

#[tokio::test]
async fn refused_player_learns_why() {
    let (server, connector) = MemoryServer::new();
    let _events = serve(server);
    let transport = connector.connect(PeerIdentity::Anonymous).unwrap();
    let (handle, client) = play(transport, None).await;
    let refused = "Unsupported authentication method: passcode";

    let answer = timeout(WAIT, handle.authenticate("passcode", b"me")).await;
    assert!(
        matches!(answer.unwrap(), Err(ClientError::AuthenticationFailed(why)) if why == refused)
    );
    let exit = timeout(WAIT, client).await.unwrap().unwrap();
    assert!(matches!(exit, Err(ClientError::AuthenticationFailed(why)) if why == refused));
}

#[tokio::test]
async fn login_does_not_outlive_the_client() {
    let (_in_tx, in_rx) = mpsc::channel(64);
    let (out_tx, _out_rx) = mpsc::channel(64);
    let mut client = Client::new(in_rx, out_tx); // no server ever answers
    client.connect().await.unwrap();
    let handle = client.handle();
    let running = tokio::spawn(client.run_until_closed());
    let login = tokio::spawn({
        let handle = handle.clone();
        async move { handle.authenticate("mock", b"me").await }
    });
    tokio::task::yield_now().await;
    handle
        .disconnect(DisconnectReason::ClientRequested, "bye")
        .unwrap();
    timeout(WAIT, running).await.unwrap().unwrap().unwrap();
    let answer = timeout(WAIT, login).await.unwrap().unwrap();
    assert!(matches!(answer, Err(ClientError::Stopped)));
}

#[tokio::test]
async fn test_mock_auth_provider() {
    let provider = MockAuthProvider;

    // Test successful auth with "mock" method
    let result = provider
        .authenticate("mock", b"test-credentials")
        .await
        .unwrap();

    match result {
        AuthResult::Success { session_id } => {
            assert_eq!(session_id, "mock-session-16");
        }
        AuthResult::Failure { .. } => panic!("Expected success"),
    }
}

#[tokio::test]
async fn test_mock_auth_provider_unsupported_method() {
    let provider = MockAuthProvider;

    // Test failure with unsupported method
    let result = provider.authenticate("unsupported", b"test").await.unwrap();

    match result {
        AuthResult::Success { .. } => panic!("Expected failure"),
        AuthResult::Failure { error_message } => {
            assert_eq!(
                error_message,
                "Unsupported authentication method: unsupported"
            );
        }
    }
}

#[tokio::test]
async fn test_auth_request_message_serialization() {
    let auth_request = AuthRequest {
        method: "mock".to_string(),
        credentials: b"secret".to_vec(),
    };

    let json = serde_json::to_string(&auth_request).unwrap();
    let deserialized: AuthRequest = serde_json::from_str(&json).unwrap();

    assert_eq!(auth_request, deserialized);
}

#[tokio::test]
async fn test_auth_response_message_serialization() {
    let auth_response = AuthResponse {
        success: true,
        session_id: Some("session-123".to_string()),
        error_message: None,
    };

    let json = serde_json::to_string(&auth_response).unwrap();
    let deserialized: AuthResponse = serde_json::from_str(&json).unwrap();

    assert_eq!(auth_response, deserialized);
}
