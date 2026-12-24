//! Authentication demo
//!
//! Demonstrates the authentication flow with MockAuthProvider.
//!
//! This example shows:
//! - Server configuration with auth_required = true
//! - MockAuthProvider accepting "mock" method
//! - A real login through ClientHandle::authenticate()
//! - AUTH_REQUEST/AUTH_RESPONSE message exchange

use kudel_client::Client;
use kudel_protocol::auth::{AuthProvider, MockAuthProvider};
use kudel_protocol::{compression::NoCompressor, encryption::NoEncryptor, CodecType};
use kudel_server::transport::{MemoryServer, PeerIdentity, ServerTransport};
use kudel_server::{Server, ServerConfig};
use std::sync::Arc;
use tokio::sync::mpsc;

#[tokio::main]
async fn main() {
    println!("=== Kudel Authentication Demo ===\n");

    // Create MockAuthProvider
    let auth_provider = Arc::new(MockAuthProvider);
    println!("Created MockAuthProvider");
    println!(
        "  Supported methods: {:?}\n",
        auth_provider.supported_methods()
    );

    // Test authentication directly
    println!("Testing authentication with 'mock' method:");
    match auth_provider
        .authenticate("mock", b"test-credentials")
        .await
    {
        Ok(result) => {
            println!("  Result: {:?}", result);
        }
        Err(e) => {
            println!("  Error: {}", e);
        }
    }

    println!("\nTesting authentication with unsupported method:");
    match auth_provider.authenticate("passcode", b"secret123").await {
        Ok(result) => {
            println!("  Result: {:?}", result);
        }
        Err(e) => {
            println!("  Error: {}", e);
        }
    }

    // Show server configuration
    println!("\n=== Server Configuration ===");
    let config = ServerConfig {
        auth_required: true,
        ..Default::default()
    };
    println!("  auth_required: {}", config.auth_required);
    println!("  hello_timeout: {:?}", config.hello_timeout);
    println!("  keepalive_interval: {:?}", config.keepalive_interval);

    println!("\n=== Login ===");
    let (transport, connector) = MemoryServer::new();
    let (incoming, outgoing, _task) = transport.start();
    let json = CodecType::from_id(1).unwrap();
    let mut server = Server::with_full_config(
        incoming,
        outgoing,
        json,
        json,
        config,
        None,
        Some(auth_provider),
        NoCompressor,
        NoEncryptor,
    );
    tokio::spawn(async move { while server.tick().await.is_ok() {} });

    for method in ["mock", "passcode"] {
        let (incoming_tx, incoming_rx) = mpsc::channel(100);
        let (outgoing_tx, outgoing_rx) = mpsc::channel(100);
        let mut client = Client::new(incoming_rx, outgoing_tx);
        client.connect().await.expect("send HELLO");
        let handle = client.handle();
        let transport = connector
            .connect(PeerIdentity::Anonymous)
            .expect("server runs");
        tokio::spawn(client.run_with(transport, incoming_tx, outgoing_rx));
        match handle.authenticate(method, b"my-credentials").await {
            Ok(session) => println!("  '{method}': accepted, session {session:?}"),
            Err(error) => println!("  '{method}': {error}"),
        }
    }

    println!("\n=== Authentication Flow ===");
    println!("1. Client connects (HELLO → HELLO_OK)");
    println!("2. HELLO_OK includes auth_required=true");
    println!("3. Client calls handle.authenticate(method, credentials)");
    println!("4. Client sends AUTH_REQUEST");
    println!("5. Server validates via AuthProvider");
    println!("6. Server sends AUTH_RESPONSE");
    println!("7. Client transitions to Authorized state");
    println!("8. Client can now send game messages");

    println!("\nDemo complete!");
}
