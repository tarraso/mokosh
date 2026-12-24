//! Integration tests for encryption and compression features

use kudel_client::Client;
use kudel_protocol::{
    compression::{Compressor, Lz4Compressor, NoCompressor, ZstdCompressor},
    encryption::{ChaCha20Poly1305Encryptor, Encryptor, NoEncryptor},
    CodecType, EnvelopeFlags, ReliabilityMode, SessionEnvelope, SessionId, TransportCommand,
    TransportEvent,
};
use kudel_protocol_derive::GameMessage;
use kudel_server::{GameEvent, Server, ServerConfig};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, GameMessage)]
#[route_id = 100]
struct TestMessage {
    data: String,
    value: u32,
}

#[tokio::test]
async fn test_compression_only() {
    let (_incoming_tx, incoming_rx) = mpsc::channel(10);
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(10);

    let mut client = Client::with_compression_encryption(
        incoming_rx,
        outgoing_tx,
        1, // JSON
        1, // JSON
        ZstdCompressor::new(),
        NoEncryptor,
        None,
    );

    let message = TestMessage {
        data: "Hello, Godot!".repeat(100), // Make it compressible
        value: 42,
    };

    client.send_message(message).await.unwrap();

    let envelope = outgoing_rx.recv().await.unwrap();

    // Check that COMPRESSED flag is set
    assert!(envelope.flags.contains(EnvelopeFlags::COMPRESSED));
    assert!(!envelope.flags.contains(EnvelopeFlags::ENCRYPTED));
}

#[tokio::test]
async fn test_encryption_only() {
    let (_incoming_tx, incoming_rx) = mpsc::channel(10);
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(10);

    let encryption_key = [0x42; 32];
    let mut client = Client::with_compression_encryption(
        incoming_rx,
        outgoing_tx,
        1, // JSON
        1, // JSON
        NoCompressor,
        ChaCha20Poly1305Encryptor::new(&encryption_key),
        None,
    );

    let message = TestMessage {
        data: "Secret message".to_string(),
        value: 123,
    };

    client.send_message(message).await.unwrap();

    let envelope = outgoing_rx.recv().await.unwrap();

    // Check that ENCRYPTED flag is set
    assert!(!envelope.flags.contains(EnvelopeFlags::COMPRESSED));
    assert!(envelope.flags.contains(EnvelopeFlags::ENCRYPTED));
}

#[tokio::test]
async fn test_compression_and_encryption() {
    let (_incoming_tx, incoming_rx) = mpsc::channel(10);
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(10);

    let encryption_key = [0x99; 32];
    let mut client = Client::with_compression_encryption(
        incoming_rx,
        outgoing_tx,
        1, // JSON
        1, // JSON
        ZstdCompressor::new(),
        ChaCha20Poly1305Encryptor::new(&encryption_key),
        None,
    );

    let message = TestMessage {
        data: "Compressed and encrypted!".repeat(50),
        value: 999,
    };

    client.send_message(message).await.unwrap();

    let envelope = outgoing_rx.recv().await.unwrap();

    // Check that both COMPRESSED and ENCRYPTED flags are set
    assert!(envelope.flags.contains(EnvelopeFlags::COMPRESSED));
    assert!(envelope.flags.contains(EnvelopeFlags::ENCRYPTED));
}

#[tokio::test]
async fn test_lz4_compression() {
    let (_incoming_tx, incoming_rx) = mpsc::channel(10);
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(10);

    let mut client = Client::with_compression_encryption(
        incoming_rx,
        outgoing_tx,
        1, // JSON
        1, // JSON
        Lz4Compressor::new(),
        NoEncryptor,
        None,
    );

    let message = TestMessage {
        data: "LZ4 is fast!".repeat(100),
        value: 777,
    };

    client.send_message(message).await.unwrap();

    let envelope = outgoing_rx.recv().await.unwrap();

    // Check that COMPRESSED flag is set
    assert!(envelope.flags.contains(EnvelopeFlags::COMPRESSED));
}

#[tokio::test]
async fn test_no_compression_no_encryption() {
    let (_incoming_tx, incoming_rx) = mpsc::channel(10);
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(10);

    // Use default Client::new() - no compression, no encryption
    let mut client = Client::new(incoming_rx, outgoing_tx);

    let message = TestMessage {
        data: "Plain message".to_string(),
        value: 1,
    };

    client.send_message(message).await.unwrap();

    let envelope = outgoing_rx.recv().await.unwrap();

    // Check that neither flag is set (only RELIABLE)
    assert!(!envelope.flags.contains(EnvelopeFlags::COMPRESSED));
    assert!(!envelope.flags.contains(EnvelopeFlags::ENCRYPTED));
    assert!(envelope.flags.contains(EnvelopeFlags::RELIABLE));
}

/// Runs a real client against a real server and checks that both applications
/// see the original message.
async fn check_round_trip<C, E>(client_side: (C, E), server_side: (C, E)) -> bool
where
    C: Compressor + 'static,
    E: Encryptor + 'static,
{
    let json = || CodecType::from_id(1).unwrap();
    let session = SessionId::new_v4();
    let (to_client, client_in) = mpsc::channel(16);
    let (client_out, mut from_client) = mpsc::channel(16);
    let (to_server, server_in) = mpsc::channel(16);
    let (server_out, mut from_server) = mpsc::channel::<TransportCommand>(16);
    let opened = TransportEvent::Opened {
        session_id: session,
        identity: Default::default(),
        reliability: Default::default(),
    };
    to_server.send(opened).await.unwrap();
    tokio::spawn(async move {
        while let Some(envelope) = from_client.recv().await {
            let _ = to_server
                .send(TransportEvent::Message(SessionEnvelope::new(
                    session, envelope,
                )))
                .await;
        }
    });
    tokio::spawn(async move {
        while let Some(message) = from_server.recv().await {
            if let TransportCommand::Send(message) = message {
                let _ = to_client.send(message.envelope).await;
            }
        }
    });

    let (game_tx, mut game_rx) = mpsc::channel(16);
    let mut client = Client::with_compression_encryption(
        client_in,
        client_out,
        1,
        1,
        client_side.0,
        client_side.1,
        Some(game_tx),
    );
    let handle = client.handle();
    client.connect().await.unwrap();
    tokio::spawn(client.run());

    let mut server = Server::with_full_config(
        server_in,
        server_out,
        json(),
        json(),
        ServerConfig::default(),
        None,
        None,
        server_side.0,
        server_side.1,
    );
    let message = TestMessage {
        data: "round trip ".repeat(200),
        value: 7,
    };
    let exchange = async {
        loop {
            match server.tick().await.unwrap() {
                Some(GameEvent::PlayerConnected(_)) => {
                    handle
                        .send_message(json(), &message, ReliabilityMode::Reliable, None)
                        .unwrap();
                }
                Some(GameEvent::GameMessage {
                    session_id,
                    envelope,
                }) => {
                    let received: TestMessage = json().decode(&envelope.payload).unwrap();
                    assert_eq!(received, message);
                    server
                        .send_message(session_id, message.clone())
                        .await
                        .unwrap();
                    let envelope = game_rx.recv().await.unwrap();
                    let received: TestMessage = json().decode(&envelope.payload).unwrap();
                    assert_eq!(received, message);
                    return true;
                }
                Some(GameEvent::PlayerDisconnected(_)) => return false,
                _ => {}
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), exchange)
        .await
        .expect("no answer")
}

#[tokio::test]
async fn both_sides_receive_the_original_message() {
    let key = ChaCha20Poly1305Encryptor::new(&[1; 32]);
    let zstd = ZstdCompressor::new();
    let lz4 = Lz4Compressor::new();
    assert!(check_round_trip((NoCompressor, key.clone()), (NoCompressor, key.clone())).await);
    assert!(check_round_trip((zstd.clone(), NoEncryptor), (zstd.clone(), NoEncryptor)).await);
    assert!(check_round_trip((zstd.clone(), key.clone()), (zstd, key.clone())).await);
    assert!(check_round_trip((lz4.clone(), key.clone()), (lz4, key)).await);
}

#[tokio::test]
async fn client_with_a_different_key_is_disconnected() {
    let ours = ChaCha20Poly1305Encryptor::new(&[1; 32]);
    let theirs = ChaCha20Poly1305Encryptor::new(&[2; 32]);
    assert!(!check_round_trip((NoCompressor, theirs), (NoCompressor, ours)).await);
}
