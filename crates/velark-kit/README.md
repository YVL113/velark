# velark-kit

A framework on top of [`velark-native`](../velark-native/README.md) for applications in which several people share something live. A server owns rooms. Clients join them. In a room they send messages, see shared state, call the server and talk. The [design](../../docs/framework.md) describes the whole plan.

It is experimental. It has had no security audit and no test on a real network. The API and the wire format can still change.

## Try it

```sh
cargo run -p velark-kit --example room -- serve 0.0.0.0:7000 room.key  # prints the server key
cargo run -p velark-kit --example room -- join <addr> <key> ann  # on each other device
cargo run -p velark-kit --example room -- selftest               # all of it on one machine
```

[The example](examples/room.rs) has chat, a position in shared state, a call, voice and reconnecting. The voice is a generated tone. No audio device is used. `selftest` includes a server that stops and starts again.

With a key file, `room.key` above, the server makes a key on the first start, stores it there and uses it again, so clients find it after a restart. Whoever has that file can pose as the server. Without one the key is new with every start. Your server has to keep its key too: `stored_identity` does that with a file. `key_to_text` and `key_from_text` turn the public key into 64 hex digits and back.

## A short example

```rust,no_run
use std::time::Duration;
use velark_kit::{Event, Identity, Limits, Node};

const ECHO: u16 = 1;

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let identity = Identity::generate()?;
let server_key = identity.public(); // hand this to the clients

// Admit 32 clients whose keys we do not know in advance.
let mut limits = Limits::default();
limits.strangers = 32;
let mut server = Node::listen("127.0.0.1:0".parse()?, identity, [], limits).await?;
let addr = server.local_addr();

tokio::spawn(async move {
    while let Ok(event) = server.next().await {
        // Errors here mean that somebody has left, so they are ignored.
        match event {
            Event::JoinRequest(ask) if ask.ticket() == b"secret" => {
                if let Ok((room, _member)) = ask.accept().await {
                    let _ = room.set(1, b"open").await; // shared state
                }
            }
            Event::JoinRequest(ask) => drop(ask.refuse(1).await),
            Event::Message { room, from, body } => {
                drop(room.send_to_others(from, &body).await);
            }
            Event::Call(call) if call.method() == ECHO => {
                let body = call.body().to_vec();
                drop(call.answer(&body).await);
            }
            _ => {}
        }
    }
});

let mut client = Node::connect(addr, server_key, Identity::generate()?, Limits::default()).await?;
let room = client.join("lobby", b"secret").await?;
room.send(b"hello").await?;
let answer = client.call(ECHO, b"ping", Duration::from_secs(2)).await?;
assert_eq!(answer, b"ping");
loop {
    if let Event::State { key, value, .. } = client.next().await? {
        println!("{key} is now {value:?}");
    }
}
# }
```

For voice, a client calls `room.open_stream(StreamKind::Voice)` and then `push` for every frame. The others get `Event::Stream`.

## Video and how good the connection is

```rust,no_run
use std::time::Duration;
use velark_kit::{Event, FrameKind, Node, Room, StreamKind};

# async fn example(mut node: Node, room: Room) -> Result<(), Box<dyn std::error::Error>> {
let camera = room.open_stream(StreamKind::Video).await?;
let mut key = true;
loop {
    let kind = if std::mem::take(&mut key) { FrameKind::Key } else { FrameKind::Delta };
    // Encode for `camera.bitrate()` bits a second.
    camera.push_video(Duration::from_millis(0), kind, &[0; 1000])?;
    match node.next().await? {
        Event::Bitrate { bits_per_second, .. } => println!("encode at {bits_per_second}"),
        Event::KeyFrameWanted { .. } => key = true,
        Event::Quality { quality, .. } => println!("connection is {:?}", quality.grade),
        _ => {}
    }
}
# }
```

* **Bit rate.** `Stream::bitrate` is what the way to the server and on to the listeners can carry, between `Limits::video_floor` and `video_ceiling` (0.1 and 8 Mbit/s; it starts at 1 Mbit/s). It falls fast and rises slowly, about 8 % a second. The slowest fifth of the listeners is left out, see [the design](../../docs/framework.md#bit-rate). The server has to be new enough, else only the way to the server counts.
* **Frames that build on others.** Send them with `push_video` and nobody is shown a delta frame whose reference is missing. Answer `KeyFrameWanted` with a key frame. Plain `push` works as before.
* **Quality.** `Node::quality(peer)`, or `server_quality` on a client, gives round trip, its variation, loss and drops of the last five seconds, and a grade: good, fair or poor. `Event::Quality` says when the grade changes. Loss is of what this side sends, so a client that only watches learns little from it.
* **Incoming streams.** `room.stream_stats(member, stream)` counts frames played, late, lost and held back, and gives the delay of the jitter buffer.

Every event about a room carries a `Room`, which you can act on at once. `room.members()` says who is in it. On a server, `JoinRequest::key` is the public key of the client that asks. `MemberId::get` and `MemberId::from` turn an id into a number and back, to use as a state key or in a message. `join` and `call` return futures that do not borrow the node, so `next` can run beside them.

A `Room` stops working when what it named has ended: on a server the room, on a client the session. It then fails with `Gone`, or `Closed` for streams.

## Which one for which data

| You have | Use | Why |
| --- | --- | --- |
| Chat, commands, anything under 64 kB that must arrive | `room.send` | In order, once |
| A question with an answer | `node.call` | Runs at most once |
| Values that everybody should agree on: scores, doors, settings | `room.set` on the server | Everybody ends up with the newest |
| Positions, pointers, input, sensors | a stream of `StreamKind::Data` | At once or not at all |
| Voice | a stream of `StreamKind::Voice` | Played evenly |
| Video, a screen | a stream of `StreamKind::Video` | Says how much the line carries |
| Files, pictures, recordings, anything large or without a known end | `node.open_pipe` | All of it or an error |

`StreamKind::Data` hands over every piece as soon as it arrives, up to 16 KiB less 21 bytes. A piece may be missing or come after a later one; `Frame::number` tells the order. `open_stream` fails with `Unsupported` if the server is older than this, and members with an older version do not hear of the stream.

## Files, pictures and everything else that is large

A room message holds 64,000 bytes and a call 60,000. For more there are pipes. A pipe carries bytes of any number between a client and the server, either way, while you still make them or read them.

```rust,no_run
use velark_kit::{Event, Node};

# async fn example(client: Node, mut server: Node) -> Result<(), Box<dyn std::error::Error>> {
// One side writes. `write` waits while the network or the reader is slower.
let mut pipe = client.open_pipe(b"holiday.jpg").await?;
pipe.write(&[0; 5_000_000]).await?;
pipe.finish().await?; // The other application has read all of it.

// The other side reads, or says no with `offer.refuse(code)`.
if let Event::Pipe(offer) = server.next().await? {
    let name = String::from_utf8_lossy(offer.label()).into_owned();
    let mut reader = offer.accept().ok_or("answered before")?;
    while let Some(bytes) = reader.read().await? {
        println!("{} more bytes of {name}", bytes.len());
    }
}
# Ok(())
# }
```

* **All or an error.** `read` returns `None` only after the last byte. If the writer goes away before `finish`, it is an error, so half a file never looks like a whole one.
* **Everything else goes first.** Voice, calls, messages and state do not wait behind a pipe in the sender. What a slow line has already taken, they do wait for, so a pipe has less on the way when it takes longer to arrive.
* **A slow reader holds up only its own pipe**, and the peer makes us hold at most 640 KiB for each. Four run at once between two peers in each direction, and up to 60 more wait for their turn.
* **To another client** it goes through the server, which opens a second pipe with `open_pipe_to` and writes what it reads. It then goes as fast as the slower of the two.
* A pipe ends with its session. To go on after a lost connection, open a new one and say in the label where to start.
* `open_pipe` fails with `Unsupported` if the peer is older than pipes.

Simulated, one pipe on a line without loss: 9.6 of 10 Mbit/s at a round trip of 40 ms, 47 of 50 at 20 ms, 38 of 50 at 100 ms.

## Losing the connection

A client that loses its session dials again by itself and joins its rooms again, with the same tickets. The application has to do little:

```rust,no_run
use velark_kit::{Error, Event, Node, Room, StreamKind};

# async fn example(mut node: Node, mut room: Room) -> Result<(), Box<dyn std::error::Error>> {
let mut mic = Some(room.open_stream(StreamKind::Voice).await?);
loop {
    match node.next().await {
        // Calls in flight end as `Unknown`. Until `Rejoined`, the old `Room` fails.
        Ok(Event::Disconnected { .. }) => mic = None,
        Ok(Event::Rejoined { room: new, .. }) => {
            room = new; // We are a new member. `room.me()` has the new id.
            mic = Some(room.open_stream(StreamKind::Voice).await?);
        }
        // The state is current again. What changed was reported before this.
        Ok(Event::Resynced { .. }) => {}
        // The server did not let us back in.
        Ok(Event::RejoinFailed { error, .. }) => return Err(error.into()),
        // No more dialing: ended on purpose, or `Limits::reconnect` ran out.
        Err(Error::Ended(reason)) => return Err(format!("over: {reason:?}").into()),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
}
# }
```

* It dials again after a lost or slow session, one replaced by a newer one with the same key, and a server that stopped. It does not if either application disconnected the other, the versions differ or the protocol was broken.
* `Disconnected` says which it is: `reconnecting` is true on a client that is going to dial again. It may still give up later.
* It gives up after `Limits::reconnect`: 5 minutes by default. Zero never dials again: `reconnecting` is false and there is no `Error::Ended`.
* Room messages that were on their way may or may not have arrived. Nothing is sent again.
* The server sees a newcomer and decides again. If it has not noticed the loss yet, the old member is still there for a while. [The example](examples/room.rs) puts it out when the same key comes back.
* Streams are not opened again.

## Promises

These hold while the session lasts.

| What | Promise | Not promised |
| --- | --- | --- |
| Room message | Arrives once and in order per sender, or the session ends | Order between senders |
| State | Every member ends up with the newest value of every key | Seeing every value in between |
| Call | Runs at most once. The caller gets an answer, an error or `Unknown` | A retry |
| Pipe | All of it arrives in order, or both sides get an error. `finish` returns once it was read | Going on after the session |
| Stream frame | Arrives in time or is dropped | Arriving at all |

`Unknown` means that nobody can know whether the call ran. Do not simply call again.

Different kinds of data do not wait for each other. A message can arrive before or after a state change that the server made first.

## Limits

Defaults are in `Limits`. Fixed sizes are not configurable.

| What | Limit |
| --- | --- |
| Sessions | 1024, of which 4 with one key |
| Clients with unknown keys | 0 unless `strangers` says otherwise, of which 8 from one address, see `strangers_per_address` |
| Room name, join ticket | 64 bytes, 1024 bytes |
| Room message | 64,000 bytes |
| Call body and answer | 60,000 bytes |
| Calls in flight per peer | 64 |
| Pipes with one peer, each way | 4 at once and 64 with those that wait, 1024 bytes of label |
| Rooms per session | 8 |
| Members per room | 256, at most 1024 |
| State per room | 4096 keys, 1 MiB, 1024 bytes per value, sent 20 times a second |
| Open streams per client | 8 |
| Voice frame, data frame, video frame | 2027 bytes, 16 KiB less 21 bytes, 256 KiB less 21 bytes (26 with `push_video`) |
| Room messages waiting to be sent to one peer | 1 MiB |

* **`send` returns before delivery.** On a client it waits while a lot is on its way. On a server it never waits, since one slow member would hold up all others: a member that falls 1 MiB behind is disconnected with `Reason::Slow`.
* **One server uses one thread.** With everybody talking in rooms of 8, 20 changing values per room and a call a second, a server on one Windows PC carried 256 clients without missing a voice frame in each of three runs, with 99 of 100 calls answered within 15 to 37 ms. At 384 with the server frozen for a second, 8 of 8 runs were back to nothing missing a few seconds later, though such a server has been seen to stay behind. At 512 the server is past what it can do: a fifth of the voice or more is missing and calls take seconds. Clients ran on the same PC over loopback, so a real network will give other numbers. Nearly all of the time goes to sending datagrams, so a busy server takes what has already arrived before it sends and puts what it has for one client into shared datagrams. It never waits for more. `cargo run --release -p velark-kit --example load` measures yours.
* An application that stops calling `next` does not stall voice or other sessions. A client that keeps sending to it is cut off.
* A peer that disappears without a word is noticed after `Limits::idle_timeout`: 15 seconds by default, held to 1 to 60.

## What it does not do

* **No end-to-end encryption between members.** Traffic is encrypted between each client and the server. The server sees everything, including all voice.
* **No direct connections** between clients. Everything goes through the server.
* No reopening of streams after a lost connection, see [Losing the connection](#losing-the-connection).
* No layers of video. A listener whose connection cannot take even the key frames of the rate that the others get sees nothing.
* No audio or video capture, codecs or playback. Frames are bytes. [`velark-voice`](../velark-voice/README.md) shows how to add sound.
* No browsers.

## For those who build the parts

| File | Holds |
|---|---|
| `part.rs` | The `Part` trait that every part implements, and `Out`, which collects what it wants to send and report |
| `wire.rs` | Channels, message kinds, reading and writing |
| `hub.rs` | Sessions, the hello, and handing messages to the parts. No I/O and no clock |
| `pipes.rs` | Bytes of any number, and how much of them is on the way |
| `bitrate.rs`, `quality.rs`, `video.rs` | The advised bit rate, the grade of a connection, and frames that build on each other |
| `handle.rs` | `Handle`, which runs code in the task of the node, and `Room`, to which every part adds its own methods |
