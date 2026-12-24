# Kudel

Kudel is a Rust networking library for multiplayer games in which the server decides what happens. It carries your messages between a game server and its clients over WebSocket, UDP or QUIC, and works with Bevy, Godot, or no engine at all.

> **Status: early (0.1).** The API will change. Read [Known limitations](#known-limitations) before you build on it.

## Why Kudel

In a multiplayer game the client cannot be trusted: the player controls the machine it runs on. So clients send inputs, the server runs the simulation, and everyone receives the result. Kudel provides the plumbing for that model: connecting, version and schema checks, timeouts, rate limits, reconnecting, and choosing how reliably each message is delivered.

Kudel does not decide what your messages look like. You define Rust types, and they travel as JSON, Postcard or raw bytes.

The transport is separate from the game logic. A server that starts on WebSocket can move to UDP or QUIC without changes to its game code. With QUIC, a player can host a game on a local network: others join with an address and a certificate fingerprint, and no domain or certificate authority is needed.

### What Kudel is not

- A complete MMO backend: there are no rooms, matchmaking, databases or scaling across servers.
- An anti-cheat system. An authoritative server prevents many cheats, but your game still has to validate inputs.
- An account system. You bring your own `AuthProvider`.
- A NAT traversal solution. Clients need an address they can reach.

## Installation

```bash
cargo add kudel kudel-protocol kudel-protocol-derive
cargo add serde --features derive
cargo add tokio --features macros,rt-multi-thread,sync
```

`kudel` re-exports the client and the server. The derive macro needs `kudel-protocol` as a direct dependency.

| Feature | Default | Enables |
|---------|---------|---------|
| `native` | yes | Server, simulation helpers, and the native WebSocket and UDP transports |
| `quic` | no | The QUIC transport |
| `compression` | with `native` | Zstd and Lz4 payload compression |
| `wasm` | no | The browser client; use it with `--no-default-features` |

## Example

This program runs a server and a client together. Copy it into `src/main.rs`, and it prints `x is now 1`.

```rust,no_run
use kudel::client::transport::{websocket::WebSocketClient, Transport};
use kudel::client::Client;
use kudel::protocol::{CodecType, ReliabilityMode};
use kudel::server::{transport::websocket::WebSocketServer, GameEvent, Server};
use kudel_protocol_derive::GameMessage;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

// Messages are ordinary types with a route number. Numbers below 100 are reserved.
#[derive(Serialize, Deserialize, GameMessage)]
#[route_id = 100]
struct Move {
    x: f32,
}

#[derive(Clone, Serialize, Deserialize, GameMessage)]
#[route_id = 101]
struct World {
    x: f32,
}

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn server(ready: oneshot::Sender<()>) -> Result {
    // Two channels connect the transport to the event loop.
    let (incoming_tx, incoming_rx) = mpsc::channel(100);
    let (outgoing_tx, outgoing_rx) = mpsc::channel(100);
    let transport = WebSocketServer::new("127.0.0.1:8080".parse()?);
    tokio::spawn(transport.run(incoming_tx, outgoing_rx, Some(ready)));

    let mut server = Server::new(incoming_rx, outgoing_tx);
    let mut world = World { x: 0.0 };
    loop {
        match server.tick().await? {
            Some(GameEvent::PlayerConnected(session)) => println!("{session} joined"),
            Some(GameEvent::GameMessage { envelope, .. }) if envelope.route_id == 100 => {
                let codec = CodecType::from_id(envelope.codec_id)?;
                if let Ok(input) = codec.decode::<Move>(&envelope.payload) {
                    world.x += input.x.clamp(-1.0, 1.0); // never trust the client
                    server.broadcast(world.clone()).await?;
                }
            }
            _ => {}
        }
    }
}

#[tokio::main]
async fn main() -> Result {
    let (ready_tx, ready_rx) = oneshot::channel();
    tokio::spawn(server(ready_tx));
    ready_rx.await?;

    let (incoming_tx, incoming_rx) = mpsc::channel(100);
    let (outgoing_tx, outgoing_rx) = mpsc::channel(100);
    let (game_tx, mut game_rx) = mpsc::channel(100);
    let transport = WebSocketClient::new("ws://127.0.0.1:8080");
    tokio::spawn(transport.run(incoming_tx, outgoing_rx));

    // The event loop runs in the background; the handle sends messages through it.
    let mut client = Client::with_game_messages(incoming_rx, outgoing_tx, Some(game_tx));
    let handle = client.handle();
    let mut connected = client.subscribe_connected();
    client.connect().await?;
    tokio::spawn(client.run());
    connected.wait_for(|hello| hello.is_some()).await?;

    let json = CodecType::from_id(1)?;
    handle.send_message(json, &Move { x: 1.0 }, ReliabilityMode::Reliable, None)?;
    if let Some(envelope) = game_rx.recv().await {
        let world: World = json.decode(&envelope.payload)?;
        println!("x is now {}", world.x);
    }
    Ok(())
}
```

Next steps: the [UDP server](examples/platformer/server_udp.rs) and [client](examples/platformer/client_udp.rs) show reconnecting and session resume, and the [QUIC server](examples/platformer/server_quic.rs) shows how a player can host.

## Choosing a transport

| | WebSocket | UDP | QUIC |
|---|---|---|---|
| Runs in browsers | yes | no | no |
| A lost packet delays later messages | yes | only ordered ones | only ordered ones |
| Encryption | browsers only, through a TLS proxy | shared key | always |
| The client verifies the server | browsers only, through a TLS proxy | anyone with the key | certificate fingerprint |
| Resuming a session after a disconnect | no | yes | yes |

On UDP and QUIC every message has a delivery mode: `Unreliable`, `UnreliableSequenced` (only newer ones count), `Reliable`, or `ReliableOrdered`. Both ends must set `reliability` in their config. UDP also needs the `ReliableLink` and `ReliableServerLink` wrappers; QUIC does not.

UDP refuses to start without a key. Generate your own, since the one in the examples is public. Every player has the same key, so it does not protect players from each other. Neither UDP nor QUIC tells the server who a player is.

## Status

| Component | State |
|-----------|-------|
| WebSocket, UDP and QUIC transports | working |
| JSON, Postcard and raw codecs, schema checks | working |
| Reconnecting and session resume | working, native UDP and QUIC only |
| Payload encryption and compression | working, see limitations |
| Godot client (`NetClient`) | working, WebSocket only |
| Browser client | working, see limitations |
| Prediction and reconciliation | experimental |
| Client authentication | incomplete |
| Interest management, rooms | planned |

## Known limitations

- **Authentication:** the server supports `AuthProvider`, but the native client cannot send credentials once its event loop is running. For now, check players with your own messages.
- **Prediction:** reconciliation replays inputs without the physics steps between them, so corrections can be visible.
- **Browser client:** keepalive and timeouts do not run in WASM, so a lost connection may go unnoticed.
- **Native WebSocket client:** `wss://` does not work yet, because no root certificates are configured. Use QUIC for encrypted native connections.
- **Payload encryption** uses one key for all clients and does not protect message headers. Prefer QUIC, or UDP with a key.
- **Rate limits** apply to game messages, not to control messages such as PING.
- **`Server::tick()` must not be cancelled** halfway. In a `tokio::select!` next to a timer, a full outgoing channel can lose a reply; give the channels enough capacity.

## Running the demos

Clone the repository and run the commands from its root. Each demo needs a server and one or more clients in separate terminals.

```bash
# Bevy window over WebSocket
cargo run --example bevy_platformer_server
cargo run --example bevy_platformer_client

# Bevy window over UDP
cargo run --example bevy_platformer_server_udp
cargo run --example bevy_platformer_client_udp

# Bevy window over QUIC; the server prints the fingerprint
cargo run --features quic --example platformer_server_quic
cargo run --features quic --example bevy_platformer_client_quic -- 127.0.0.1:8080 <fingerprint>
```

Move with A/D or the arrow keys, jump with Space. Two windows show two players in the same world.

| Example | Shows |
|---------|-------|
| [`platformer_server_udp`](examples/platformer/server_udp.rs), [`platformer_client_udp`](examples/platformer/client_udp.rs) | UDP in the terminal, with session resume |
| [`platformer_server_quic`](examples/platformer/server_quic.rs), [`platformer_client_quic`](examples/platformer/client_quic.rs) | QUIC in the terminal, with session resume |
| [`platformer_server`](examples/platformer/server.rs) | Server for the [Godot client](examples/platformer/README.md) |
| [`bevy_platformer_client_wasm`](examples/platformer_bevy/client_wasm.rs) | [Browser client](examples/platformer_bevy/README.md) |
| [`message_registry_demo`](examples/message_registry_demo.rs) | Schema validation |
| [`encryption_compression_demo`](examples/encryption_compression_demo.rs) | Payload encryption and compression |
| [`codec_demo`](examples/codec_demo.rs) | Codec sizes compared |
| [`prediction_demo`](examples/prediction_demo.rs) | Client-side prediction |
| [`auth_demo`](examples/auth_demo.rs) | Writing an `AuthProvider` |

## Packages

| Package | Purpose |
|---------|---------|
| [`kudel`](src/lib.rs) | Re-exports the packages below |
| [`kudel-server`](crates/server) | Server event loop and transports |
| [`kudel-client`](crates/client) | Client event loop, transports and reconnecting |
| [`kudel-protocol`](crates/protocol) | Message format, codecs, encryption and reliability |
| [`kudel-protocol-derive`](crates/protocol-derive) | The `GameMessage` derive macro |
| [`kudel-simulation`](crates/simulation) | Prediction and reconciliation |
| [`kudel-bindings`](crates/godot-bindings) | Godot 4.6 extension; built from source, not on crates.io |

## Development

Use the current stable Rust toolchain.

```bash
cargo test --workspace --features quic
cargo fmt --all -- --check
cargo clippy --workspace --features quic --all-targets -- -D warnings
cargo build -p kudel-bindings --release   # Godot library in target/release
```

Contributions are welcome. Please include tests for changes in behavior.

## License

MIT, see [LICENSE](LICENSE).
