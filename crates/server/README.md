# kudel-server

The server side of [Kudel](https://github.com/tarraso/kudel), a networking library for multiplayer games with an authoritative server. It accepts players, checks what they send and turns it into events for your game loop.

Most games should depend on [`kudel`](https://crates.io/crates/kudel), which re-exports this crate. Its README has a complete program with a client and a server.

## What it contains

- `Server`: the event loop. Call `tick()` to get the next `GameEvent`, and `send_message` or `broadcast` to answer.
- `ServerConfig`: session limits, timeouts, rate limits, authentication and session resume.
- Transports: `WebSocketServer`, `UdpServer` and, with the `quic` feature, `QuicServer`.
- `ReliableServerLink`: adds acknowledgements and ordering to UDP. The other transports do not need it.

A client that sends malformed data or too many game messages is disconnected. Other players are not affected.

## Example

A UDP server. The clients must use the same key.

```rust,no_run
use kudel_protocol::compression::NoCompressor;
use kudel_protocol::encryption::NoEncryptor;
use kudel_protocol::{CodecType, ReliabilityConfig};
use kudel_server::transport::{udp::UdpServer, ReliableServerLink, ServerTransport};
use kudel_server::{GameEvent, Server, ServerConfig};

/// 32 random bytes shared by the server and all players.
fn load_key() -> [u8; 32] {
    todo!("read the key from your game's configuration")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // transport <-> reliability <-> event loop
    let transport = UdpServer::new("127.0.0.1:8080".parse()?).with_datagram_encryption(load_key());
    let link = ReliableServerLink::new(ReliabilityConfig::default());
    let (incoming, outgoing, _task) = link.wrap(transport).start();

    let json = CodecType::from_id(1)?;
    let config = ServerConfig::default();
    let mut server = Server::with_full_config(
        incoming, outgoing, json, json, config, None, None, NoCompressor, NoEncryptor,
    );
    loop {
        match server.tick().await? {
            Some(GameEvent::PlayerConnected(session)) => println!("{session} joined"),
            Some(GameEvent::PlayerDisconnected(session)) => println!("{session} left"),
            Some(GameEvent::GameMessage { session_id, envelope }) => {
                println!("{session_id} sent message {}", envelope.route_id);
            }
            _ => {}
        }
    }
}
```

An error from `tick()` means that the transport is gone.

## Before you expose a server

- Anyone who can reach the port can connect. A UDP key is shared by all players, and QUIC proves the server's identity, not the player's.
- With `auth_required`, `PlayerConnected` arrives after the login. Until then the player's game messages are ignored, and sending to the player returns `ServerError::NotJoined`.
- A client that never logs in keeps its slot while it answers PING.
- The WebSocket transport has no TLS. Put it behind a TLS proxy for browser clients.
- Control messages such as PING are not rate limited.

## Features

| Feature | Default | Enables |
|---------|---------|---------|
| `quic` | no | `QuicServer`, which lets a player host without a shared key |

## License

MIT
