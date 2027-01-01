# Fuzzing guided by coverage

libFuzzer changes inputs and keeps those that reach new code. It adds to the seeded tests of the crates, which send random but mostly sensible messages and check more: that honest members keep their session, and that nothing is lost.

```sh
rustup toolchain install nightly
cargo install cargo-fuzz --locked
cargo +nightly fuzz run packets -- -max_len=6000 -max_total_time=600
```

| Target | What the input is | What is behind it |
|---|---|---|
| `handshake` | First packets, the answer of a server, cookies and tokens, raw and as contents that were encrypted properly | Anybody who can send a datagram |
| `packets` | Contents of packets in a session, with time, sends, moves and losses in between | A peer with a key |
| `messages` | Messages of two clients to a server or of a server to a client, while the application uses rooms, state, streams and pipes | A member |

The entry points are in [`velark-native`](../crates/velark-native/src/fuzzing.rs) and [`velark-kit`](../crates/velark-kit/src/rooms/guided.rs), and only exist in tests and here. Each has a test with random input that runs with all the others.

The fuzzer stops at a panic, a failed check, an overflow, an invalid memory access, more than 2 GiB of memory, or an input that takes 20 minutes. It writes the input to `fuzz/artifacts`. To repeat it:

```sh
cargo +nightly fuzz run packets fuzz/artifacts/packets/crash-…
```

`-timeout=5` finds inputs that are merely slow. The workflow [`soak.yml`](../.github/workflows/soak.yml) runs all three every Sunday. This folder is a workspace of its own, so that nothing else needs a nightly compiler.
