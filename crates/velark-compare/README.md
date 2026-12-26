# velark-compare

Sends the same game traffic over several transports at once. Each has its own local
relay with the same delay and random sequence of losses.

Run from the workspace root on an idle machine. The arguments are seconds per run,
runs per path and an optional substring of the path name. The defaults are 30 seconds,
5 runs and all paths.

```sh
cargo run --locked --release -p velark-compare -- 40 5
cargo run --locked --release -p velark-compare -- 30 5 "5 % loss, 40 ms RTT"
```

## What the rows compare

Every row sends 120 bytes of voice every 20 ms and a 40-byte event every 50 ms.
The same clock measures age from message creation to delivery. Voice counts as
missed after 150 ms, even if a repair delivers it later. Each run allows three
seconds for final repairs.

* Raw UDP sends each message once or repeats the previous two of the same kind.
  Neither mode guarantees delivery or encrypts traffic.
* velark-native uses unordered voice with a deadline and reliable events.
  Quinn uses datagrams or one stream per voice message and one stream for events.
  Both transports encrypt traffic.
* ENet sends unreliable or reliable voice on a channel separate from reliable
  events. ENet has no encryption.
* **KCP, reliable** uses the Rust `kcp` crate in message mode. Voice and events
  use separate ordered conversations on one UDP socket. A missing voice message
  holds up later voice but leaves events free to arrive. Both ends use nodelay 1,
  a 10 ms interval, fast resend after 2 later acknowledgements and no congestion
  window. They flush data and acknowledgements immediately. KCP has no encryption.

The relay counts both directions before dropping packets, including acknowledgements,
retransmissions and 28 bytes of IPv4 and UDP headers per datagram. KCP has no
handshake, so counting and loss start before its first message.

## Results

5 runs of 40 s: median, and the worst run in brackets. Voice: 120 B every 20 ms, useless after
150 ms. Events: 40 B every 50 ms, reliable and ordered. Measured on virtual machines of GitHub
with 4 cores and Linux, one path on each, all transports at once.

| Transport | Voice missed % | Voice p99 ms | Event p50 ms | Event p99 ms | Event p99.5 ms | Events lost | Wire / payload |
|---|--:|--:|--:|--:|--:|--:|--:|
| **no loss, 10 ms RTT** | | | | | | | |
| raw UDP | 0.00 (0.00) | 5.2 (5.2) | 5.1 (5.1) | 5.2 (5.2) | 5.2 (5.2) | 0 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.00) | 5.2 (5.2) | 5.1 (5.1) | 5.2 (5.2) | 5.2 (5.2) | 0 | 3.29 |
| velark-native | 0.00 (0.00) | 5.2 (5.2) | 5.1 (5.1) | 5.2 (5.2) | 5.2 (5.2) | 0 | 1.84 |
| Quinn, datagrams | 0.00 (0.00) | 5.2 (5.2) | 5.1 (5.1) | 5.2 (5.2) | 5.2 (5.2) | 0 | 1.85 |
| Quinn, stream per message | 0.00 (0.00) | 5.2 (5.2) | 5.1 (5.1) | 5.2 (5.2) | 5.2 (5.2) | 0 | 1.89 |
| ENet, unreliable | 0.00 (0.00) | 5.2 (5.2) | 5.1 (5.1) | 5.2 (5.2) | 5.2 (5.2) | 0 | 1.53 |
| ENet, reliable | 0.00 (0.00) | 5.2 (5.2) | 5.1 (5.1) | 5.2 (5.2) | 5.2 (5.2) | 0 | 1.76 |
| KCP, reliable | 0.00 (0.00) | 5.2 (5.2) | 5.1 (5.1) | 5.2 (5.2) | 5.2 (5.2) | 0 | 2.07 |
| **no loss, 40 ms RTT** | | | | | | | |
| raw UDP | 0.00 (0.00) | 20.1 (20.1) | 20.1 (20.1) | 20.1 (20.1) | 20.1 (20.2) | 0 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.00) | 20.1 (20.1) | 20.1 (20.1) | 20.1 (20.1) | 20.2 (20.2) | 0 | 3.29 |
| velark-native | 0.00 (0.00) | 20.1 (20.2) | 20.1 (20.1) | 20.1 (20.2) | 20.2 (20.2) | 0 | 1.85 |
| Quinn, datagrams | 0.00 (0.00) | 20.2 (20.2) | 20.1 (20.1) | 20.2 (20.2) | 20.2 (20.2) | 0 | 1.83 |
| Quinn, stream per message | 0.00 (0.00) | 20.2 (20.2) | 20.1 (20.1) | 20.2 (20.2) | 20.2 (20.2) | 0 | 1.88 |
| ENet, unreliable | 0.00 (0.00) | 20.1 (20.1) | 20.1 (20.1) | 20.1 (20.2) | 20.2 (20.2) | 0 | 1.53 |
| ENet, reliable | 0.00 (0.00) | 20.2 (20.2) | 20.1 (20.1) | 20.2 (20.2) | 20.2 (20.2) | 0 | 1.76 |
| KCP, reliable | 0.00 (0.00) | 20.1 (20.2) | 20.1 (20.1) | 20.2 (20.2) | 20.2 (20.2) | 0 | 2.07 |
| **1 % loss, 10 ms RTT** | | | | | | | |
| raw UDP | 1.15 (1.25) | lost (lost) | 5.1 (5.1) | 5.1 (5.5) | lost (lost) | 31 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.00) | 24.2 (25.1) | 5.1 (5.1) | 5.2 (5.2) | 54.4 (55.3) | 0 | 3.29 |
| velark-native | 0.00 (0.00) | 6.0 (18.4) | 5.1 (5.1) | 5.2 (7.2) | 7.2 (7.2) | 0 | 2.32 |
| Quinn, datagrams | 1.00 (1.15) | 5.3 (lost) | 5.1 (5.1) | 25.4 (25.5) | 34.5 (35.4) | 0 | 1.85 |
| Quinn, stream per message | 0.00 (0.00) | 25.3 (34.4) | 5.1 (5.1) | 5.2 (24.4) | 25.4 (35.4) | 0 | 1.92 |
| ENet, unreliable | 1.05 (1.20) | lost (lost) | 5.1 (5.1) | 5.2 (26.8) | 27.6 (27.8) | 0 | 1.53 |
| ENet, reliable | 0.00 (0.00) | 9.2 (27.7) | 5.1 (5.1) | 27.5 (27.6) | 27.7 (28.8) | 0 | 1.79 |
| KCP, reliable | 0.00 (0.00) | 34.4 (35.3) | 5.1 (5.1) | 5.2 (35.4) | 35.4 (35.5) | 0 | 2.11 |
| **5 % loss, 10 ms RTT** | | | | | | | |
| raw UDP | 5.05 (5.35) | lost (lost) | 5.1 (5.1) | lost (lost) | lost (lost) | 179 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.05) | 25.2 (25.3) | 5.1 (5.1) | 55.4 (55.4) | 55.4 (55.4) | 0 | 3.29 |
| velark-native | 0.00 (0.00) | 22.4 (23.2) | 5.1 (5.1) | 7.2 (7.2) | 7.2 (7.2) | 0 | 2.92 |
| Quinn, datagrams | 5.05 (5.35) | lost (lost) | 5.1 (5.1) | 35.7 (35.8) | 45.0 (55.1) | 0 | 1.88 |
| Quinn, stream per message | 0.00 (0.00) | 35.7 (35.7) | 5.1 (5.1) | 35.6 (45.7) | 35.8 (55.9) | 0 | 2.01 |
| ENet, unreliable | 4.65 (5.50) | lost (lost) | 5.1 (5.1) | 29.9 (654.6) | 29.9 (854.5) | 0 | 1.56 |
| ENet, reliable | 0.00 (3.40) | 28.8 (1103.7) | 5.1 (5.1) | 27.9 (654.1) | 28.9 (854.0) | 0 | 1.94 |
| KCP, reliable | 0.00 (0.00) | 44.7 (44.9) | 5.1 (5.1) | 35.6 (44.7) | 44.6 (85.1) | 0 | 2.24 |
| **5 % loss, 40 ms RTT** | | | | | | | |
| raw UDP | 5.05 (5.35) | lost (lost) | 20.1 (20.1) | lost (lost) | lost (lost) | 179 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.05) | 40.2 (40.2) | 20.1 (20.1) | 70.4 (70.4) | 70.4 (70.4) | 0 | 3.29 |
| velark-native | 0.00 (0.05) | 67.6 (67.6) | 20.1 (20.1) | 24.2 (24.2) | 24.2 (24.2) | 0 | 3.08 |
| Quinn, datagrams | 4.95 (5.20) | lost (lost) | 20.1 (20.1) | 80.6 (90.5) | 110.5 (110.5) | 0 | 1.85 |
| Quinn, stream per message | 0.00 (0.05) | 80.6 (80.7) | 20.1 (20.1) | 80.5 (80.8) | 90.4 (110.5) | 0 | 1.98 |
| ENet, unreliable | 4.85 (5.50) | lost (lost) | 20.1 (20.1) | 75.7 (176.8) | 126.3 (318.9) | 0 | 1.55 |
| ENet, reliable | 0.80 (3.75) | 137.4 (1119.3) | 20.1 (20.1) | 76.8 (177.8) | 127.3 (319.9) | 0 | 1.93 |
| KCP, reliable | 0.10 (0.40) | 79.6 (100.5) | 20.1 (20.1) | 79.4 (79.5) | 100.4 (100.5) | 0 | 2.26 |
| **5 % loss, 100 ms RTT** | | | | | | | |
| raw UDP | 5.05 (5.35) | lost (lost) | 50.1 (50.1) | lost (lost) | lost (lost) | 179 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.05) | 70.2 (70.2) | 50.1 (50.1) | 100.4 (100.4) | 100.4 (100.4) | 0 | 3.29 |
| velark-native | 0.05 (0.10) | 70.2 (70.2) | 50.1 (50.1) | 57.2 (57.5) | 80.1 (99.6) | 0 | 3.39 |
| Quinn, datagrams | 4.90 (5.35) | lost (lost) | 50.1 (50.1) | 170.6 (240.5) | 190.2 (280.7) | 0 | 1.86 |
| Quinn, stream per message | 4.90 (5.40) | 170.4 (170.9) | 50.1 (50.1) | 189.5 (210.5) | 210.3 (260.6) | 0 | 1.97 |
| ENet, unreliable | 5.00 (5.10) | lost (lost) | 50.1 (50.1) | 186.4 (735.4) | 286.6 (835.4) | 0 | 1.56 |
| ENet, reliable | 9.10 (11.55) | 555.0 (1149.8) | 50.1 (50.1) | 386.7 (600.4) | 455.0 (800.8) | 0 | 1.93 |
| KCP, reliable | 7.70 (9.30) | 240.3 (269.5) | 50.1 (50.1) | 169.7 (180.5) | 170.4 (250.4) | 0 | 2.25 |
| **20 % loss, 100 ms RTT** | | | | | | | |
| raw UDP | 20.55 (21.55) | lost (lost) | 50.1 (50.1) | lost (lost) | lost (lost) | 735 | 1.29 |
| raw UDP, last 3 in each packet | 0.85 (1.20) | 90.4 (lost) | 50.1 (50.1) | 150.7 (150.7) | lost (lost) | 28 | 3.29 |
| velark-native | 0.15 (0.30) | 89.4 (89.6) | 50.1 (50.1) | 89.5 (100.5) | 99.7 (120.0) | 0 | 6.07 |
| Quinn, datagrams | 19.25 (20.85) | lost (lost) | 70.3 (81.0) | 450.5 (468.0) | 500.3 (541.0) | 0 | 1.93 |
| Quinn, stream per message | 19.35 (21.55) | 369.9 (420.3) | 70.7 (100.3) | 480.3 (500.9) | 548.7 (585.1) | 0 | 2.21 |
| ENet, unreliable | 21.15 (69.40) | lost (lost) | 236.9 (lost) | 5855.8 (lost) | 6056.5 (lost) | 477 | 1.63 |
| ENet, reliable | 79.05 (94.95) | 5079.0 (22833.4) | 246.1 (5167.4) | 2645.0 (23073.0) | 9259.8 (lost) | 6 | 2.39 |
| KCP, reliable | 45.95 (47.95) | 520.5 (590.0) | 60.2 (80.5) | 459.8 (549.8) | 460.5 (650.0) | 0 | 2.80 |
| **10 % loss in outages of 80 ms, 100 ms RTT** | | | | | | | |
| raw UDP | 9.60 (11.15) | lost (lost) | 50.1 (50.1) | lost (lost) | lost (lost) | 376 | 1.29 |
| raw UDP, last 3 in each packet | 5.15 (6.90) | lost (lost) | 50.1 (50.1) | lost (lost) | lost (lost) | 100 | 3.29 |
| velark-native | 4.65 (7.65) | lost (lost) | 50.1 (50.1) | 277.9 (370.1) | 330.1 (470.1) | 0 | 4.75 |
| Quinn, datagrams | 10.10 (13.15) | lost (lost) | 50.1 (50.1) | 514.1 (1087.9) | 590.0 (1287.8) | 0 | 1.80 |
| Quinn, stream per message | 10.70 (13.85) | 587.6 (1483.3) | 50.1 (50.1) | 580.5 (1083.7) | 680.6 (1283.6) | 0 | 1.95 |
| ENet, unreliable | 9.50 (11.15) | lost (lost) | 50.1 (50.1) | 682.1 (3125.1) | 736.9 (3324.5) | 0 | 1.58 |
| ENet, reliable | 16.55 (25.00) | 1330.5 (3690.0) | 50.1 (50.1) | 1201.2 (3690.0) | 1400.6 (3890.1) | 0 | 2.12 |
| KCP, reliable | 11.70 (13.70) | 459.8 (480.9) | 50.1 (50.1) | 460.7 (480.2) | 529.7 (580.0) | 0 | 2.51 |

"Lost" as a percentile means that more messages than that never arrived. Wire bytes
count both directions and include 28 bytes of IP and UDP headers per packet.

## What this shows

* **Reliable events arrive sooner than with Quinn, ENet or KCP from 5 % loss on.** Their 99th
  percentile was 7.2 ms at 10 ms RTT, where the best of the others took 27.9.
  At 40 and 100 ms RTT it was 3 to 5 times shorter than Quinn's at random loss and 1.8 times in
  outages. The path alone takes half the RTT, so none of this leaves room for much larger factors.
* **At 1 % loss that percentile is a matter of luck** for every protocol that waits for a
  retransmission, since one message in a hundred is lost. The 99.5th shows it better: 7.2 ms
  against 25 for Quinn, 28 for ENet and 35 for KCP.
* **velark-native delivers voice in time where the others do not**, once a repair has to fit into
  a long round trip. At 20 % loss it missed 0.2 %, Quinn 19 % and KCP 46 %.
* **KCP repairs everything, but its voice is ordered**, so each loss delays what follows. At 40 ms
  RTT that hardly matters for a deadline of 150 ms. At 100 ms and 5 % loss it missed 8 %.
* **velark-native pays with bandwidth once packets get lost**: 1.3 to 1.7 times as much as Quinn at
  1 and 5 % loss and round trips up to 40 ms, 1.8 to 3.1 times at 100 ms. Without loss it uses
  about as much as Quinn and 11 % less than KCP. ENet, which does not encrypt, uses the least.
* **Repeating the two messages before in every packet** loses hardly any voice up to 5 % loss
  either, and at 40 ms RTT it is faster: 40 against 68 ms. It needs more traffic at 10 and
  40 ms and half as much at 20 % loss, where it misses 0.9 %. Its events come later or not at
  all, and it has neither encryption nor congestion control.
* **Nobody rides out an outage of 80 ms well** with a deadline of 150 ms and 100 ms of
  round trip. velark-native missed 4.7 % of the voice there, the best of the others 5.2 %, and the
  ranges of the runs overlap.
* **Without loss all of them are equal**, apart from their overhead.

## How fair is it?

* Every transport runs in the modes that suit this traffic. ENet's packet throttle and
  its early disconnect are turned off. By default it dropped 4 % of the voice even
  without loss, because delays vary on a busy machine, and gave up at 20 % loss.
* ENet gets up to a minute more to finish its repairs, so that what is late does not count as
  lost. At 20 % loss that was not always enough.
* ENet doubles its timeout with every loss of a message, and its reliable channels wait
  for the missing one. Three losses in a row stall such a channel for about two seconds.
  A busy machine inflates its timeout further.
* ENet is `rusty_enet`, a translation of the C library, not the C library itself.
  Neither it nor KCP nor raw UDP encrypts anything.
* KCP runs with its fast settings and without its congestion window, so it never slows down for
  others. Its timer of 10 ms adds to every repair. Programs often add parity to it, which
  this comparison does not.
* Quinn runs with its default settings. Tuning its acknowledgements or congestion
  control could improve it.
* Losses begin after the connection is up, so setup is not compared.
  velark-native measures the loss of a path before it repairs ahead of time, so the first
  losses of a session take longer to repair.
* This is one light workload on one machine with simulated loss. There is no bottleneck,
  no competing traffic and no real network in it. RakNet, Steam's sockets and commercial
  remote desktop protocols are missing.
