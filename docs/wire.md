# Velark v1 datagrams

One QUIC DATAGRAM contains one Velark frame. Negotiate ALPN `velark/1` first.

| Offset | Size | Meaning |
| --- | --- | --- |
| 0 | 1 | High nibble version 1, low nibble 0 unordered or 1 latest |
| 1 | 1 | Logical channel 0 through 255 |
| 2 | 4 | Unsigned sequence, most significant byte first |
| 6 | 0–1100 | Application bytes, also limited by negotiated path capacity |

For example, `11 03 01 02 03 04 6f 6b` carries `ok` on latest channel 3 with sequence 16909060. An empty unordered message on channel zero starts at `10 00 00 00 00 00`.

Reject unknown versions, unknown modes, truncation and oversized frames. Use one mode per channel per direction. The receiver accepts the first latest update, then only forward differences from 1 through 2147483647 modulo 2^32. Reset history on a new connection. Keep reordered updates within that half range. Unordered traffic bypasses this filter. Neither mode retransmits losses.

Authenticate the connection and validate application permissions before acting on bytes. Sequence numbers only enforce freshness within a channel.
## Optional media payload

Use unordered delivery on a dedicated channel. Encode a 32-bit frame number, 32-bit capture timestamp, 16-bit zero-based part index and 16-bit total count, all big endian. Append 1 through 1088 bytes of encoded media. All parts in a frame share the same number, timestamp and count. Agree on codec, sample rate and timestamp origin out of band.

The latest-frame reassembler accepts at most 256 parts, or 278528 bytes of payload per channel. Reconstruction temporarily needs a second buffer of the same size. Budget for all active channels and peers. By default a newer frame supersedes an incomplete older one, so one packet reordered across a frame boundary costs a frame. `Reassembler::with_pending` keeps up to 8 incomplete frames instead, each with its own deadline and its own share of memory. Frames still come out in order, and completing one drops all older ones. Use this for independently decodable frames. Inter-frame codecs need application handling for missing references.

Run expire regularly during silence. The local timer begins with the first part. It does not measure time in transit. The sample clock counts frames per channel, so 480 stereo frames at 48 kHz advance it by 480 ticks. Use a separate playout buffer for audio that needs several pending frames.
## Reliable control streams

Start each unidirectional QUIC stream with one channel byte. Follow with zero or more records. Each record starts with a big-endian unsigned 16-bit length in bytes, followed by exactly that many bytes. Zero is valid. Lengths above 16384 terminate the reader. For example, `03 00 02 6f 6b` sends `ok` on channel 3.

Ordering holds within a stream. Repeated channel labels on different streams imply no shared order. Assign each reader its own task with an authorization check and a bounded deadline. Limit simultaneous tasks and close peers that repeatedly stall. Use accept_until and recv_until with absolute Tokio deadlines. Cancelling a pending write or read can consume part of a record. Discard that stream and start another. A `Writer` does so itself, and stays usable if none of the record was written.

A successful finish queues the end of a stream. Keep the connection alive until the application acknowledges important actions. Use transaction identifiers to deduplicate retries. Never send non-idempotent input as blind repeated datagrams.

### Reliable channel permissions

After authenticating a peer, configure a separate `ControlPolicy` for its reliable streams. Start with the default empty policy and grant specific labels with `allow`. For example, the desktop demo authorizes channel 9 for two records of at most seven bytes each and 12 bytes combined.

Use `policy.accept_until` to authorize the channel label before consuming any records. Every returned reader checks the declared payload length before allocating a buffer. Both receive methods share the same counters, including a record charge for an empty message. A violation retires only that stream. The lower-level `Reader::accept` and `Reader::accept_until` bypass channel policy.

Set read deadlines separately. Limits apply independently to each accepted stream. Cap stream creation rates and total work across the connection. Changing a policy affects future streams, so drop existing readers when withdrawing permissions. Check each command against application privileges before acting on it.

## Shared media memory limits

Create one `ReassemblyBudget` for a group of channels and pass a clone to each `Reassembler::with_budget`. The two-way video demo shares 64 KiB across both directions. Use separate groups for different tenants if one peer must never consume another peer's allowance.

Before allocating fragment slots, the reassembler reserves the worst-case fragment payload, slot table and contiguous output buffer for the declared count. Use `ReassemblyBudget::cost` to size the allowance. It deliberately charges short fragments at full capacity. An over-budget frame supersedes older work and is dropped for the rest of that frame number. `try_push` reports the failed admission, while `push` treats it like a dropped frame.

Credit returns on completion, replacement, expiry or drop. Call `expire` during silence. The limit covers reassembly buffers only. Budget separately for allocator overhead, QUIC buffers, retained completed samples and decoder memory. The original `Reassembler::new` retains the per-frame limits without a shared budget.
