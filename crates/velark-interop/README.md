# velark-interop

A test client written from the [ordinary protocol](../velark-native/docs/protocol.md)
before reading the engine. It exchanges datagrams with a real in-memory
`Endpoint`. Only the tests depend on the engine. Never use these fixed keys on
a network.

The harness drives retries, acknowledgements and key changes explicitly. Channel
1 is unordered, 2 latest, 3 reliable and 4 reliable without order, both reliable
ones with a window of 64. Messages of several fragments or segments travel both
ways. Halves of a segment travel to `Endpoint` only: it cuts them after a path
stops carrying larger datagrams, which the in-memory harness cannot bring about,
so the client's side of that is checked against itself.

Parity and sums repair dropped packets in both directions, and REBUILT stops the
retransmission. For the server to use them, the tests simulate a 40 ms round trip,
a 30 ms deadline and regular loss. Its sums had two-byte masks only, so the client
reads eight-byte ones only from itself.

The client also moves to another address and answers the challenge. Answers with a
wrong token or from elsewhere do not move the session.

An extended INIT carries an early message, through a cookie or with a resume token,
and the server answers before the client confirms the keys.

Tests use the base datagram size and ignore periodic packet skips. They omit
congestion control, strangers, datagrams above 1200 bytes and socket I/O. They do
not wait for tokens, cookies or remembered dials to expire.

## Fixed vectors

Run `cargo test -p velark-interop` and `cargo test -p velark-native --test interop`.
The native integration test compiles the private packet codec directly so no
engine API for setting keys is needed.

* [init.txt](vectors/init.txt) gives the client static, client ephemeral and
  server static private keys, then the first 148 bytes of INIT. Append 1052
  zero bytes. The client checks this byte for byte before sending it to
  `Endpoint`. The server generates its own ephemeral key for the reply.
* [data.txt](vectors/data.txt) starts with a directional Noise split value
  and final handshake hash, independent of INIT. Each following row gives the
  full packet number, plaintext frames and sealed packet in hex. The receiver
  id is `74657374`. Both codecs seal and open each row in order.
* [parity.txt](vectors/parity.txt) gives the length of the last of four fragments
  of unordered message 0, then the byte that fills each. A row is the parity row,
  the frame header, and the parity byte up to that length and after it.
* [sum.txt](vectors/sum.txt) has three packet numbers with one small frame each,
  then two SUM frames over the first and third, one with each mask length.

The client computes both and `Endpoint` rebuilds from them. The native codec only
reads the frames.

## What the first implementation needed clarified

* Ordinary retry keeps Noise message 1 and replaces only bytes 16 through 51.
  INIT version 3 really does use the version 2 prologue. The source IP
  encoding in the MAC and issue time origin were missing.
* The first split is for client traffic. Traffic and update secrets are
  32 bytes each.
* Packet references start at zero and ties round down. The old replay rule
  allowed one extra packet. The sender counts from one past its last ACK.
* Long ACK words are individually big endian, newest first. Short ACKs
  need a backward search across key changes and a limit on reordering.
  LAZY itself requests an ACK.
* Channel counters start at zero. Reliable numbers expand near the next
  missing segment, unreliable near the newest seen. Both widths wrap.
  The reliable window includes its base.
* The high bit of a two-byte length marks the big-endian form.
* The high nibble of a data frame is the mode, not the channel. The first
  client confused the two, and dropped unordered numbers at the 960 packets of
  the replay window rather than 16320.
* All fragments share a message number. A half header precedes the length. At
  1200 bytes segments are cut at 1120, although they may hold 1400.
* The sum factor overflowed for rows of 128 and more: the high bit only selects
  the mask length. Mask and REBUILT bit order, what the distance counts from and
  the form of the symbol's length were missing.
* A sum over its own carrier is not excluded by the frame layout. `Endpoint`
  ends the session for one whose carrier has no small frames.
* A packet from a third address displaces the unproved one and its token. The
  sizes given for a challenge and for the smallest packet causing one were wrong.
* A message taken from INIT uses no channel number. What an extended INIT needs
  after a COOKIE, its fields without a message and the token nonce were missing.
