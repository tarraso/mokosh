# kudel-client

The client side of [Kudel](https://github.com/tarraso/kudel), a networking library for multiplayer games with an authoritative server. It connects a game to a [`kudel-server`](https://crates.io/crates/kudel-server), keeps the connection alive and delivers messages.

Most games should depend on [`kudel`](https://crates.io/crates/kudel), which re-exports this crate. Its README has a complete program with a client and a server.

## What it contains

- `Client`: the event loop. It performs the handshake, sends keepalives and detects timeouts.
- `ClientHandle`: a cloneable handle for sending messages while the event loop runs.
- `reconnect::ReconnectingClient`: retries with backoff and can restore the player's session (native only).
- Transports: `WebSocketClient`, `UdpClient`, `QuicClient` and, in browsers, `BrowserWebSocketClient`.

## Example

A UDP client that reconnects by itself. The server must use the same key.

```rust,no_run
use kudel_client::reconnect::{ReconnectConfig, ReconnectState, ReconnectingClient};
use kudel_client::transport::{udp::UdpClient, ReliableLink};
use kudel_client::{Client, ClientConfig};
use kudel_protocol::compression::NoCompressor;
use kudel_protocol::encryption::NoEncryptor;
use kudel_protocol::{CodecType, ReliabilityConfig};

/// 32 random bytes shared by the server and all players.
fn load_key() -> [u8; 32] {
    todo!("read the key from your game's configuration")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let key = load_key();
    let json = CodecType::from_id(1)?;

    // Called for every attempt, because a connection cannot be reused.
    let coordinator = ReconnectingClient::new(ReconnectConfig::default(), move |rx, tx| {
        let config = ClientConfig {
            reliability: Some(ReliabilityConfig::default()),
            ..Default::default()
        };
        let client = Client::with_full_config(
            rx, tx, json, json, config, None, NoCompressor, NoEncryptor, None,
        );
        let udp = UdpClient::new("127.0.0.1:8080").with_datagram_encryption(key);
        (client, ReliableLink::new(udp, ReliabilityConfig::default()))
    })?;

    let mut state = coordinator.handle().subscribe();
    tokio::spawn(coordinator.run());
    while state.changed().await.is_ok() {
        match &*state.borrow_and_update() {
            ReconnectState::Connected { hello, .. } => println!("connected as {}", hello.session_id),
            ReconnectState::Reconnecting { last, .. } => println!("lost connection: {last:?}"),
            ReconnectState::Failed(error) => println!("gave up: {error}"),
            _ => {}
        }
    }
    Ok(())
}
```

The handle also sends messages, and `take_messages()` returns the received ones.

## Features

| Feature | Default | Enables |
|---------|---------|---------|
| `native` | yes | The Tokio event loop, reconnecting, WebSocket and UDP |
| `quic` | no | `QuicClient` |
| `wasm` | no | The browser client; use it with `default-features = false` |

## Limitations

- `wss://` does not work in the native WebSocket client yet. It works in browsers.
- Wait for `ClientHandle::authenticate` before sending game messages; earlier ones are lost if the server requires a login.
- `ReconnectingClient` cannot log in yet.
- In browsers, a burst of messages can overflow the queue, and some are lost.

## License

MIT
