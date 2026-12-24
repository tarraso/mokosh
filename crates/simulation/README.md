# kudel-simulation

Client-side prediction for [Kudel](https://github.com/tarraso/kudel), a networking library for multiplayer games with an authoritative server.

With an authoritative server, a player's action would normally be visible only after a round trip to the server. Prediction hides that delay: the client applies the input at once, the server applies it later, and the client corrects itself if the results differ.

> **Experimental.** A correction replays the inputs but not the physics steps between them, so gravity and other motion over that time are lost and the correction can be visible. The API is likely to change.

## How it works

You implement `Simulation` once and run it on both sides:

- `ClientPredictor` applies local inputs immediately and remembers them until the server confirms them.
- `ServerSimulation` applies inputs from all players, and rejects repeated and out-of-order ones.

The simulation must be deterministic: the same inputs have to give the same state.

## Example

```rust
use kudel_protocol::{PlayerId, SessionId};
use kudel_protocol_derive::GameMessage;
use kudel_simulation::client_predictor::ClientPredictor;
use kudel_simulation::server_simulation::ServerSimulation;
use kudel_simulation::Simulation;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Serialize, Deserialize, GameMessage)]
#[route_id = 100]
struct Walk {
    dx: f32,
}

#[derive(Clone, Default, Serialize, Deserialize, GameMessage)]
#[route_id = 101]
struct World {
    positions: BTreeMap<String, f32>,
}

impl Simulation for World {
    type Input = Walk;
    type State = World;

    fn apply_input(&mut self, player: PlayerId, input: &Walk, _dt: f32) {
        *self.positions.entry(player.to_string()).or_default() += input.dx.clamp(-1.0, 1.0);
    }
    fn step(&mut self, _dt: f32) {}
    fn snapshot(&self) -> World {
        self.clone()
    }
    fn restore(&mut self, state: &World) {
        *self = state.clone();
    }
}

let me = SessionId::new_v4(); // received in HELLO_OK
let mut client = ClientPredictor::new(World::default(), me);
let mut server = ServerSimulation::new(World::default());

// The client moves at once and sends the input with its sequence number.
let input = Walk { dx: 1.0 };
let sequence = client.apply_local_input(input.clone(), 0.016);
assert_eq!(client.snapshot().positions[&me.to_string()], 1.0);

// Later the server applies the same input and broadcasts its state.
let confirmed = server.apply_client_input(me, sequence, input, 0.016).unwrap();

// The prediction was right, so there is nothing to correct.
assert!(!client.reconcile_with_server(&server.snapshot(), confirmed));
```

Sending inputs and states is up to you: both are ordinary Kudel messages. Include the sequence number in the input message and the confirmed one in the answer.

The crate also compiles to WebAssembly.

## License

MIT
