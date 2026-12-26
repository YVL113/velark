# velark-direct

Experimental UDP address discovery and direct path checks for two peers.
The application owns the sockets, clock, signalling channel and server fallback.
`velark-kit` uses it for clients that the server introduces to each other.

## Discover a public address

Run `Mirror` on the server socket that already talks to the client. Give it a fresh
random server key at startup and pass elapsed server time to both methods.

1. Once the transport has validated the client's return address, call `Mirror::issue`
   with that observed address. Send the resulting query through the protected session.
   Never take the address from a client field or issue tokens for unknown datagrams.
2. The client sends the query as one raw datagram from the same socket to the same
   server. Call `Mirror::receive` on the server and send any answer only to the source.
3. Check the server source on the client and call `Mirror::observed` with the query and
   reply. Use the result as a candidate. Repeat discovery after an address change.

A 41-byte query carries a kind, issue time in whole seconds and HMAC-SHA256 covering
both fields and the source family, IP and port. It expires after ten server seconds.
There is no UDP challenge for a missing or invalid token. A valid query can be reused
from that address until expiry. A 36-byte answer echoes part of the token for
correlation and reports the address. An on-path observer can alter the answer.

## Check paths

Exchange one or two `Candidate` values per participant, opposite `Side` values and a
fresh random 32-byte secret over a confidential, authenticated channel. Never reuse
the secret across attempts. Cap counts before decoding and limit attempts per peer.
A candidate names a bound socket and optionally its public address in the same family.

* Create `Punch` on both sides and call `tick` at elapsed time zero and at each
  `next_tick`. Feed incoming datagrams to `receive` with elapsed time, the local
  socket and the observed source. Send each returned `Transmit` immediately.
* Both sides check every compatible path every 200 ms. A check or reply is 36 bytes.
  HMAC-SHA256 covers kind, sender side, round and path index. A reply must match an
  outstanding check on the same socket and remote endpoint. An authenticated check
  from a new port on an advertised public IP can add one path per local socket and IP.
* At 2.4 seconds, `outcome` gives the path with the lowest measured round trip or
  `Fallback`. Keep the socket open for the application's authenticated handshake.
  Results are local. If the peers disagree or the handshake fails, use the server.

There are at most 12 paths, each with at most 12 checks and 12 replies per attempt.
The crate rejects port zero, unspecified, loopback, link-local, multicast, IPv4
addresses ending in .255 and IPv4-mapped IPv6 addresses. Private LAN addresses are
allowed. Before sending, enforce local network policy and exclude directed broadcasts
using the actual subnet mask. A peer can direct bounded probes to a third party.

## Simulated routers

`router_matrix_with_loss_and_reordering` in `src/sim.rs` starts both clients together
on separate networks. Discovery succeeds before the link starts dropping 20% of
packets at random and varying delivery order. The table shows the results across
the fixed seeds. D means both found a working path and S means both fell back.

Each router is labelled by mapping / filtering. I means endpoint-independent, A
depends on the remote IP, and P depends on IP and port. P/P is symmetric.
Open has no router.

| | Open | I/I | I/A | I/P | A/A | P/A | P/P |
|---|---|---|---|---|---|---|---|
| Open | D | D | D | D | D | D | D |
| I/I | D | D | D | D | D | D | D |
| I/A | D | D | D | D | D | D | D |
| I/P | D | D | D | D | S | S | S |
| A/A | D | D | D | S | S | S | S |
| P/A | D | D | D | S | S | S | S |
| P/P | D | D | D | S | S | S | S |

When a router changes the source port, a peer with a stable mapping and a permissive
enough filter can learn it. Otherwise neither side completes a round trip.
The simulation keeps mappings alive and uses one public IP per router. It does
not predict behaviour on a real network.
