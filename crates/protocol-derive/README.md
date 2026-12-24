# kudel-protocol-derive

The `#[derive(GameMessage)]` macro for [Kudel](https://github.com/tarraso/kudel), a networking library for multiplayer games. It turns a Rust type into a message that Kudel can route.

```rust
use kudel_protocol::GameMessage as _;
use kudel_protocol_derive::GameMessage;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, GameMessage)]
#[route_id = 100]
struct PlayerInput {
    move_x: f32,
    jump: bool,
}

assert_eq!(PlayerInput::ROUTE_ID, 100);
assert_ne!(PlayerInput::SCHEMA_HASH, 0);
```

Your crate needs [`kudel-protocol`](https://crates.io/crates/kudel-protocol) as a direct dependency, because the generated code refers to it by name.

## What the macro generates

- **`ROUTE_ID`** comes from `#[route_id = N]` and tells the receiver which type a message has. Use a different number from 100 to 65535 for every message. Lower numbers are reserved for Kudel, and the macro does not check this.
- **`SCHEMA_HASH`** is calculated from the type's name and the names and types of its fields. When both sides use a `MessageRegistry`, a client built with different message definitions is rejected as it connects.

## What the schema hash does not notice

- Fields in a different order. This matters for Postcard, which stores fields by position.
- Changes inside a field's own type: only the type's name is included.
- Anything in enums and tuple structs apart from their name.

Generic types are not supported.

## License

MIT
