# velark-kit

A framework on top of [`velark-native`](../velark-native/README.md) for applications in which several people share something live. The [design](../../docs/framework.md) describes the whole plan.

**Experimental kit protocol v2.** Both ends need v2. The version 1 skeleton cannot participate.
Try a server and two clients with `cargo run --locked -p velark-kit --example room`.
The [example](examples/room.rs) uses synthetic voice frames and ephemeral keys.
The server can read the audio it relays.

## Using a session

* Call `Node::join` on the client while the server drains `Node::next`. Check the peer and
  ticket in `RoomEvent::JoinRequest`, then call `accept` or `refuse`. Inspect incoming
  messages before relaying them with `Room::send_to_others`. Wait for `Left` before rejoining.
* The server writes with `Room::set_state` and `remove_state`. On `Event::State`,
  call `Room::state` for a consistent view. The first snapshot sets `resynced`.
  The last member leaving deletes the room and its state.
* Use `Node::call` on the client. The server claims an `Event::Calls` once with
  `start_call`, checks authorization and answers or rejects it. A timeout after
  sending can mean `CallError::Unknown`. Retrying a purchase could charge twice.
* A client sends encoded frames with `Room::send_voice`. The server explicitly
  selects recipients with `Room::route_voice`. No one hears a stream by default.
  Receivers get `Event::Voice` in sequence order. Discard frames past `expires`.
  Provide your own encoder, decoder and loss concealment.

Keep draining events. Each peer may queue up to 256 message, request and call
notifications and 1 MiB of room payloads and tickets. Exceeding either closes the
session. Voice may be dropped. A node that fills its entire inbox (8192 events or
8 MiB of room payloads and tickets) stops with `Error::InboxFull`.
After a disconnect, reconnect and request admission again explicitly.

## Connecting

```rust,no_run
use velark_kit::{Event, Identity, Limits, Node};

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let (server, client) = (Identity::generate()?, Identity::generate()?);
let server_key = server.public();

// The engine only accepts keys that it knows in advance.
let allowed = vec![client.public()];
let mut host = Node::listen("127.0.0.1:0".parse()?, server, allowed, Limits::default()).await?;

let guest = Node::connect(host.local_addr(), server_key, client, Limits::default()).await?;
if let Event::Connected { peer, key } = host.next().await? {
    println!("{peer:?} is here with key {key:02x?}");
}
guest.close().await;
# Ok(())
# }
```

It has the limits of the engine: experimental, unaudited, and never tested on a real network.

## For those who build the parts

| File | Holds |
|---|---|
| `part.rs` | The `Part` trait that every part implements, and `Out`, which collects what it wants to send and report |
| `wire.rs` | Channels, message kinds, reading and writing |
| `hub.rs` | Sessions, the hello, and handing messages to the parts. No I/O and no clock |
| `handle.rs` | `Handle`, which runs code in the task of the node, and `Room`, to which every part adds its own methods |
| `node.rs` | Runs the hub over a socket in one Tokio task |
| `sim.rs` | Runs several hubs over a simulated network that loses and reorders. For tests |
| `rooms.rs`, `state.rs`, `calls.rs`, `streams.rs` | Admission and relay, state synchronization, remote calls and voice playout |

A part sees a peer from `came` to `gone`, and only in between. Returning `Violation` disconnects the peer that sent the message.
