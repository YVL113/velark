# Framework design

**Only step 0 of this exists**, the skeleton in [`crates/velark-kit`](../crates/velark-kit/README.md).
This is the plan for that crate on top of
`velark-native`. It fixes the names, promises and boundaries, so that several people can
build its parts at the same time and have them fit.

The engine moves messages between two peers. An application needs more: who else is here,
what does the world look like, ask someone to do something, talk. The kit adds those four
things and nothing that belongs to one kind of application. It knows peers, rooms, state,
calls and streams. It does not know players, cameras or windows.

## What using it looks like

```rust,ignore
// Server
let mut node = Node::listen("0.0.0.0:7000".parse()?, identity, allowed, Limits::default()).await?;
loop {
    match node.next().await? {
        Event::JoinRequest(ask) if may_enter(ask.key(), ask.room()) => {
            let (room, member) = ask.accept().await?;
            room.set(member.get(), b"here").await?;
        }
        Event::JoinRequest(ask) => ask.refuse(NOT_INVITED).await?,
        Event::Message { room, from, body } => room.send_to_others(from, &body).await?,
        Event::Call(call) if call.method() == BUY => call.answer(shop.buy(call.peer(), call.body())).await?,
        _ => {}
    }
}

// Client
let mut node = Node::connect(server_addr, server_key, identity, Limits::default()).await?;
let room = node.join("lobby", ticket).await?;
room.send(b"hello").await?;                 // reliable, in order
let answer = node.call(BUY, &request, Duration::from_secs(2)).await?;
let mic = room.open_stream(StreamKind::Voice).await?;
mic.push(captured_at, &opus_frame)?;        // in time or not at all
match node.next().await? {
    Event::State { room, key, value } => world.apply(key, value),
    Event::Stream { from, frame, .. } => speakers.play(from, frame),
    Event::Resynced { room } => world.mark_fresh(room.members().await?),
    _ => {}
}
```

## Promises

| Part | Promise | Deliberately not promised |
| --- | --- | --- |
| Room message | Arrives once and in order per sender, or the session ends | Order between different senders |
| State | Everyone ends up with the newest value of every key | Seeing every value in between |
| Call | Runs at most once. The caller gets an answer, an error, or `Unknown` | A retry. After a lost session nobody can know whether it ran |
| Stream frame | Arrives in time or is dropped, never late | Arriving at all |

`Unknown` is a separate outcome on purpose. Hiding it is how a purchase happens twice.

## Shape

A server and its clients form a star. The server owns every room and decides who may do
what. Clients address each other through it. Direct connections between clients come later
and only change the route, not this API.

One task owns the socket. Handles such as `Room` send to it through bounded queues, so a
slow part of the application gets an error and cannot stall the network. Every part of the
kit is a plain state machine without I/O, clock or task:

```rust,ignore
trait Part {
    fn receive(&mut self, now: Instant, from: PeerId, body: &[u8], out: &mut Out) -> Result<(), Violation>;
    fn moved(&mut self, now: Instant, membership: Membership, out: &mut Out);     // someone entered or left a room
    fn tick(&mut self, now: Instant, out: &mut Out) -> Option<Instant>;   // when to call again
    fn gone(&mut self, now: Instant, peer: PeerId, out: &mut Out);
}
```

`Out` collects messages to send and events for the application. This lets each part be built
and tested alone, with a simulated network and without sockets.

## Channels

The engine's channels are fixed when a session opens and must match on both sides. The kit
declares these for every session. Applications do not use the engine's channels directly.

| Id | Mode | Priority | Carries |
| ---: | --- | ---: | --- |
| 0 | reliable | 0 | Hello |
| 1 | reliable | 32 | Calls and answers |
| 2 | reliable | 64 | Joins, leaves, room messages, opening and closing of streams |
| 3 | unordered, 150 ms | 16 | Voice frames |
| 4 | unordered, 200 ms | 48 | State updates and their acknowledgements |
| 5 | unordered, 250 ms | 96 | Video frames |
| 6 | reliable | 160 | Large state snapshots |
| 7 | reliable | 192 | Pipes, only with a peer that has feature bit 2 |
| 8 | unordered, 150 ms | 40 | Frames of data, only with a peer that has feature bit 3 |

* **State does not use a `latest` channel.** Such a channel keeps one message, so a
  newer value of one key would throw away the value of another. State has versions of its own.
* **A slow call delays later calls to the same peer only while its bytes are in transit.**
  Answers may return in any order.

## Wire format

Integers are big-endian. Every message begins with a kind byte. Unknown kinds, bad lengths and
ids that do not belong to the sender are violations, and end the session. Application data is
bytes. A `serde` feature adds typed helpers on top and does not change the format.

**Hello**, first message on channel 0 in both directions: kit version (2), feature bits (4),
largest room message accepted (4), most calls in flight accepted (2), keys (4) and bytes (4) of
state that one room may hold. Peers use the lower
version and the features both have. Without a common version the session closes with a code
that says so. Fields that a later version adds at the end are ignored.

Bit 1 says that the peer accepts 512 segments of room messages at once, bit 2 that it
knows pipes and their channel, and bit 3 the same for streams of data, see below. Bit 0 is video feedback: the message kinds `0x44`, `0x45`, `0x4c`, `0x4d`
and `0x4e` below. A kind that a peer does not know ends its session, so they are sent only
to a peer that has the bit. So the version stays 1: a node from before them is never sent
one. An older listener gets chained frames as plain video (`0x4b`), and a client of an older
server sends them as plain video (`0x43`).

**Welcome** answers a hello and is empty. A peer sends nothing else before the welcome,
because channels do not wait for each other: a call could overtake a hello that got lost.
This costs no extra round trip, since the welcome comes back together with the other hello.

**Rooms.** A server refuses a join of a peer that accepts smaller messages or less state than
the server is set to use. Limits are compared then and never again: afterwards the server's own
limits count, for every member alike. A join holds a request id, a name of up to 64 bytes and a ticket of up to 1024
bytes, which only the application understands. The answer assigns a room id (2) and a
member id (4). A room id names the room while it exists, a member id is never used twice in a
room. Room messages carry the room id, and
the server stamps the sender's member id, which a client can therefore not forge.

Every event about a room carries a `Room`. Only the `was` of `Rejoined` and `RejoinFailed` is a
bare `RoomId`. A `Room` remembers which one it was, on a server the room and on a client the
membership, and everything done with it fails once that has ended, so an id that has gone round
never leads to another room. `RoomId` and `MemberId` convert to and from numbers for the
application's own messages. Nothing trusts such a number without looking it up.

**State.** Keys are 32-bit numbers and values up to 1024 bytes. The server is the only writer.
Clients ask for changes through messages or calls. Each room has a tick, 20 per second by
default, that increases with every update. An update holds its tick, the tick it builds on,
and all keys changed or removed since. A client applies it only if it has that base, then
acknowledges the tick. The server always builds on the newest tick the client acknowledged,
so a lost update needs no repair: the next one contains it. A new member, or one that fell
behind the oldest remembered removal, gets a full snapshot on channel 6.

**Calls.** A request holds an id (4), a method (2), the time the caller will still wait in
milliseconds (4), and up to 60,000 bytes (kind `0x30`). An answer (`0x31`) holds the id, a
status (1: 0 answered, 1 refused with a code of 2 bytes, 2 not run, 3 let go of, so unknown)
and a body. Either side may call. The callee drops requests whose time ran out before they
started, and says so. A cancelled call may still have run, and counts until its answer left.

The engine ends a session whose channel queue overflows, so calls keep a window of their own.
A side counts each request and answer that it sends, as 64 bytes at least, and has at most
150,000 uncounted back. `SEEN` (`0x32`) holds the number of bytes (4) that have arrived since
the last one, sent once that reaches 16 KiB. It is not counted itself. A request beyond the
window is not sent. An answer beyond it waits.

A callee holds at most about 4 MB for one peer. Each call that its application has not
answered sets aside room for a full answer, for 64 calls, so no more run at once even if
`Limits::calls` is higher. Further requests wait, unseen, in up to 256 KiB, and are otherwise
not run.

**Pipes.** Either side opens them. The writer gives each an id (4), which only rises in a
session. Every message of the first four kinds and every answer but `0x57` begins with it.

| Kind byte | Message | From | Channel | Layout after the id |
| ---: | --- | --- | ---: | --- |
| `0x50` | open | writer | 7 | label, up to 1024 bytes |
| `0x51` | data | writer | 7 | 1 to 16,384 bytes |
| `0x52` | end: this was all | writer | 7 | |
| `0x53` | cut: the rest will not come | writer | 7 | |
| `0x54` | grant | reader | 1 | how many bytes the writer may send in all (8) |
| `0x55` | done: the application has read it all | reader | 1 | |
| `0x56` | stop | reader | 1 | code (2) |
| `0x57` | seen | reader | 1 | in place of the id: bytes (4) that arrived since the last one |

A pipe begins with a grant of 640 KiB, so data follows its open at once. At most 4 pipes of
one writer are open. One is open until its cut, done or stop, and what comes for it after a
stop is ignored. More pipes, more data than granted, and data after the end are violations.

A grant says what the application has read, `seen` what has arrived on the channel, whatever
pipe it belongs to. For that every message counts with its kind byte, as 1024 bytes at least,
and `seen` is sent once 16 KiB are reached. The writer has at most 640 KiB unseen, and less if
that takes 150 ms longer than the shortest time of the last 20 to 40 seconds. So the queues
stay short, and pipes take turns by the message.

**Streams.** Only clients open them. The client gives each a stream id (2), from 1 upwards, not
used again in the session. A kind (1) is 0 for voice, 1 for video and 2 for data. Nothing about
a stream of data is sent to a peer without feature bit 3.

| Kind byte | Message | Channel | Layout after the kind byte |
| ---: | --- | ---: | --- |
| `0x40` | open | 2 | room (2), stream (2), kind (1) |
| `0x41` | close | 2 | room (2), stream (2) |
| `0x42` | voice frame | 3 | room (2), stream (2), number (4), capture time (8), data |
| `0x43` | video frame | 5 | room (2), stream (2), number (4), capture time (8), data |
| `0x48` | opened, from the server | 2 | room (2), member (4), stream (2), kind (1) |
| `0x49` | closed, from the server | 2 | room (2), member (4), stream (2) |
| `0x4a` | voice frame, from the server | 3 | room (2), member (4), stream (2), number (4), capture time (8), data |
| `0x4b` | video frame, from the server | 5 | room (2), member (4), stream (2), number (4), capture time (8), data |

| `0x44` | chained video frame | 5 | as `0x43`, then before the data: number it needs (4), kind (1: 0 key, 1 delta, 2 disposable) |
| `0x4c` | chained video frame, from the server | 5 | as `0x4b`, then before the data the same |
| `0x45` | a key frame is needed | 2 | room (2), stream (2), member (4) |
| `0x4d` | a key frame is wanted, from the server | 2 | room (2), stream (2) |
| `0x4e` | bit rate, from the server | 2 | room (2), stream (2), bits a second (4) |
| `0x46` | data frame | 8 | as `0x42` |
| `0x4f` | data frame, from the server | 8 | as `0x4a` |

`0x40` to `0x46` go from client to server. The server stamps the member id of the sender. Each
kind is valid on its channel only. The capture time is in microseconds of the sender's clock,
from an arbitrary start, so only differences mean anything. The frame number wraps around.

Opening and closing share the channel of joins and leaves, so neither overtakes the membership
it belongs to. Frames do not: one may arrive before its open, which creates the stream, or
after its close. Frames for a room that the receiver is not in are ignored.

* **Linger.** After a close, server and receiver each take late frames for 250 ms, then none.
* **Frame size.** Voice data up to 2027 bytes, data up to 16 KiB less 21 bytes, video data up to 256 KiB less 21 bytes.
* **Ration.** Of each client the server relays 1000 frames a second (1000 at once) and 8 MB of
  relayed messages a second (4 MB at once), over all its streams. The rest is dropped.
* **Opens.** A client opens 16 at once and then one a second. The server announces 48 at once
  and then two a second, and what is beyond that stays mute. It also ignores a stream beyond
  its own limit of open ones. Neither is a violation.
* **Keeping.** A client keeps 128 streams of others (`Limits::incoming_streams`) and drops the
  one silent for longest to make room. A voice stream holds at most 64 frames and 64 KiB.
* **Playout.** The jitter buffer covers 95 in a hundred recent frames. A frame plays at most
  150 ms after it arrived, and at most 150 ms after the fastest recent path could have brought
  it. Video is not delayed, and a frame older than one shown is dropped. Data is not delayed
  either, and nothing of it is dropped on arrival.

## Bit rate

Each leg is judged by whoever sends on it, from the counters of the engine (`Stats`), four
times a second: a client for its way to the server, the server for its way to each client.
Nobody reports about itself, so there is no report to forge.

* **Signs of too much** are messages that the engine dropped because they grew old or did not
  fit (two at once, or in two samples running), and a round trip more than 60 ms plus a quarter
  above the shortest of the last 20 s. Loss is not a sign: on a noisy link the engine repairs
  it and keeps sending, and where loss does come from a queue the engine holds back, which
  shows as drops.
* **Down** by 15 to 40 %, at most once a second. **Up** by 8 % a second, at least 50 kbit/s,
  only when quiet and when at least half of the rate is in use. Two cuts for delay alone that
  change nothing mean that the path got longer, and the new delay is accepted.
* **For each video stream** the server takes what each listener can carry, divided by the
  number of video streams that the listener gets, leaves out the slowest fifth (rounded up),
  and takes the lowest of the rest. With two listeners the slower one counts, but not below a
  quarter of the faster. One listener decides alone. It tells the sender every half second if
  this moved by more than 5 %. The client takes the lower of that and its own way, shared by
  its video streams.
* **The listener that is left out** gets every frame as before, and its engine drops what does
  not fit. With chained frames it is shown only what it can decode, which may be nothing. Its
  requests for key frames are not passed on while it takes less than half of what there is.
* **Chained frames.** The receiver shows a delta only after the frame that it names. One that
  overtook waits up to 120 ms, at most 8 frames and 384 KiB a stream. After that the receiver
  asks for a key frame, at most twice a second and only while frames still come. The server
  passes on at most one request per stream each half second, from someone who hears it.

**What a hostile client can do.** It can make the server believe that its own way is bad, by
acknowledging late or not at all. Among three or more listeners that changes nothing unless
more than a fifth join in. Of two it can take the rate down to a quarter of what the other
could have, and as the only listener to the floor, which is no more than it could ask of a
camera that is only for itself. One key may open 4 sessions (`sessions_per_key`), so a single
listener with several sessions counts several times. It can make a sender produce two key
frames a second. The server keeps one estimate per session and a few numbers per stream.

**Measured** in the simulator with `cargo test -p velark-kit --lib video_sim -- --ignored
--nocapture`: 30 frames a second at up to 1.5 Mbit/s, a key frame each second, links of
4 Mbit/s with 64 KiB of queue, 40 s, mean of 3 seeds. A frame counts if it could be decoded
within 400 ms of its capture. The number in brackets is the kbit/s of those frames.

| Trouble | `push` at 1.5 Mbit/s | `push_video` at 1.5 Mbit/s | `push_video` at the advised rate |
| --- | --- | --- | --- |
| Sender falls to 30 % for 20 s | 48 % (724) | 50 % (760) | 94 % (1160) |
| Listeners fall to 30 % for 20 s | 50 % (766) | 50 % (754) | 86 % (1100) |
| 5 % loss, no queue | 4 % (140) | 64 % (1050) | 75 % (940) |
| Path 150 ms longer | 69 % (1050) | 66 % (1010) | 77 % (570) |
| One of four at 0.6 Mbit/s: that one | 0 % | 0 % | 0 % |
| and the other three | 100 % (1500) | 100 % (1500) | 100 % (1500) |

What this shows and what it does not:

* The advised rate trades picture quality for frames. After a longer path it gave up nearly
  half of the bits for 8 % more frames: the engine drops frames for some seconds after the jump, and
  the rate climbs back slowly.
* Chained frames alone help against loss and nothing else.
* Sending only key frames to a listener that is far behind was tried and left out. It helped in
  no case: a key frame of this rate takes longer than the 250 ms that the video channel
  gives a message on a 0.6 Mbit/s link.
* This is a model with one bottleneck per direction, no other traffic and frames of a made-up
  encoder. Nothing was tried on a real network.

## Losing the connection

The engine already survives a change of network and short outages. If a session does end:

1. Calls without an answer finish with `Unknown`, and streams close. Nothing is sent again:
   calls and sends fail at once while there is no session.
2. A client reports `Disconnected`, with `reconnecting` set, and dials again, after about 250 ms at first, then twice as
   long each time up to 15 s, with jitter. Only a session that lasted 30 s starts the delays
   over. It does not dial before the application has taken the `Disconnected`, so what waits
   for a busy application stays bounded.
3. It dials again after a lost or slow session and after a server that stopped. It does not
   if the application on either side disconnected, the versions differ or the protocol was
   broken. Then `reconnecting` is false, as it always is on a server. It gives up after
   `Limits::reconnect` (5 minutes; zero never dials). Unless that is zero, `Node::next`
   fails with `Error::Ended` once it dials no more. A refused key looks like a server that does
   not answer, so it ends by giving up.
4. It joins its rooms again with the same tickets, as a new member, and the application on
   the server decides again. `Rejoined` names the new `Room` and the old id, before anything
   else about that room. `RejoinFailed` says that the server refused, and the room is
   forgotten. Until then `join` for that name gives `AlreadyJoined`, and `leave` on the old
   `Room` stops it from being joined again. Everything else on an old `Room` gives `Gone`, streams `Closed`.
   Rooms that were left or that the server removed us from are not joined again, and tickets
   are kept only while in a room. Streams are not opened again.
5. The values of a room are carried over. Only what differs is reported, removals included,
   then `Resynced`.

Room messages that were under way at the loss may or may not have arrived. The engine cannot
tell, so they are not handed back.

A server that did not notice the loss keeps the old member until its session times out, so a
room can hold both for a few seconds.

## Limits

Every queue and table is bounded. A peer that exceeds one of its limits is refused or
disconnected, and never slows down others.

| Per session | Default |
| --- | ---: |
| Rooms joined | 8 |
| Calls in flight | 64 |
| Open streams | 8 |
| Room messages waiting to be sent | 1 MiB |
| Events waiting for a busy server application | 4 MiB, 256 MiB for all sessions |

| Per room | Default |
| --- | ---: |
| Members | 256 |
| Keys | 4096 |
| Bytes of state | 1 MiB |
| Remembered removals | 4096 |

Relaying one speaker to a full room costs 255 copies, encrypted one by one. So an application
chooses who hears whom, for example the nearest speakers, with `room.route(member, route)`.

When a client has 512 KiB on the way, `room.send` waits. A server never waits for a member, since
that would slow down all others: whoever falls 1 MiB behind is disconnected as `Slow`. So is a
client that makes more happen than the application of the server keeps up with. If all sessions
together hold too much, the one with the most goes. `close` first tries for up to 3 seconds to
deliver what was sent.

A peer that says nothing for `Limits::idle_timeout` is gone: 15 s by default, held to 1 to 60.
A probe goes out after a third of that in silence, at most 5 s, so a quiet session stays up.

## Trust

* The engine authenticates keys. The kit never decides from a key alone what someone may
  do. Joining, calling and streaming all pass through a decision of the application.
* The server sees everything that rooms carry. There is no end-to-end encryption between
  members, and the documentation must say so wherever it talks about voice.
* Early messages stay off. Anything that has an effect must not travel with a handshake.

The kit sets `Config::session_queue_bytes` to 1 MiB. The limit includes payloads
retained for repair across all channels. If the queue cannot admit a reliable
message, the session closes. A refused media frame is dropped and an unacknowledged
state change is offered again.

## What the engine lacks

1. **Clients unknown in advance.** `Config::allowed_peers` is fixed at the start, so a public
   server is impossible. It needs `Endpoint::allow` at run time, and an opt-in mode that
   admits any key into a small, separately limited pool until the application decides.
2. **Relaying without copies** would help large rooms. Optional.

## Building it

Step 0 comes first and alone. After it, A to D touch separate files and can run in parallel.

| Step | Files | Done when |
| --- | --- | --- |
| 0. Skeleton | `lib.rs`, `node.rs`, `hub.rs`, `part.rs`, `wire.rs`, `hello.rs`, `sim.rs` | Done. Two nodes say hello over real sockets and in simulation, and refuse a wrong version |
| A. Rooms | `rooms.rs` | Join, refuse, leave, relay. A forged member id ends the session |
| B. State | `state.rs` | 100 members converge at 20 % loss. A late joiner gets a snapshot |
| C. Calls | `calls.rs` | At most once under loss, repeats and reconnects. Deadlines and `Unknown` work |
| D. Voice | `streams.rs` | Frames play in order at 10 % loss, and none late |
| E. Reconnect | `reconnect.rs`, `node.rs` | An outage of a minute ends in `Resynced`, and no call runs twice |
| F. Demo | `examples/room.rs` | Move, chat and talk in one room, from two devices |
| G. Direct connections | separate crate | Two devices behind different home routers connect, or fall back to the server |

Rules for every step: no `unsafe`, no unbounded memory, tests with a seeded simulated network
that loses and reorders, a test with malformed input, and no change to `part.rs` or `wire.rs`
without a pull request of its own.
