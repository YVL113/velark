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
* Both sides check every compatible path twelve times, at 0, 20, 100, 300, 600, 900,
  1200, 1400, 1600, 1800, 2000 and 2200 ms. The early rounds make up for a lost check,
  the later ones reach a peer that started late. A check or reply is 36 bytes.
  HMAC-SHA256 covers kind, sender side, round and path index. A reply must match an
  outstanding check on the same socket and remote endpoint. An authenticated check
  from a new port on an advertised public IP can add one path per local socket and IP.
* Side A picks. Once it has confirmed a path it waits three of that path's round trips,
  at least 10 ms, for a faster one, counted from the second round at the earliest. Then
  it sends a pick on the best path, with the number it gave the path and the round trip,
  authenticated like a check. It repeats the pick every quarter of a round trip until B
  answers, and slows down to one in 200 ms if B does not.
* B takes the path the pick arrived on, if A has checked it under that number, answers
  each copy and stays one round trip, at least 20 ms. Then its outcome is final.
* Give `receive` everything that arrives, until `next_tick` is `None`. If B's answers are
  lost, its first other datagram on the picked path, such as the handshake that follows,
  ends A's wait. That datagram is not authenticated and not handled, so the handshake
  has to repeat it. It cannot change the pick.
* At 2.4 seconds at the latest, `outcome` gives the path or `Fallback`. A keeps its
  pick. A side that never heard a pick takes the path with the lowest round trip that it
  measured. Keep the socket open for the application's authenticated handshake. If the
  peers disagree or the handshake fails, use the server.

An older peer ignores picks and answers none. Both sides then run to the deadline as
before, except that A has settled on its path early.

A faster path whose first check was lost has another chance in the second round. If that
check is lost too, a slower path that answered first can win.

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
