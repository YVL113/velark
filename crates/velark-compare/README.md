# velark-compare

Sends the same game traffic over several transports at once. Each has its own local
relay that delays packets and loses them, following the same random sequence.

```sh
cargo run --release -p velark-compare -- 40 5   # seconds per run, runs per path
```

## Results

5 runs of 30 s: median, and the worst run in brackets. Voice: 120 B every 20 ms, useless after
150 ms. Events: 40 B every 50 ms, reliable and ordered. Measured on an Android phone in Termux
with other apps running, but no compiler.

| Transport | Voice missed % | Voice p99 ms | Event p50 ms | Event p99 ms | Event p99.5 ms | Events lost | Wire / payload |
|---|--:|--:|--:|--:|--:|--:|--:|
| **no loss, 10 ms RTT** | | | | | | | |
| raw UDP | 0.00 (0.00) | 7.2 (8.0) | 5.5 (5.5) | 7.6 (7.9) | 8.9 (10.2) | 0 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.00) | 7.7 (8.4) | 5.5 (5.5) | 7.9 (8.5) | 9.6 (11.1) | 0 | 3.29 |
| velark-native | 0.00 (0.00) | 7.7 (8.1) | 5.5 (5.5) | 7.7 (8.7) | 8.5 (10.0) | 0 | 1.85 |
| Quinn, datagrams | 0.00 (0.00) | 8.0 (8.2) | 5.8 (5.8) | 8.0 (8.6) | 8.7 (10.5) | 0 | 1.86 |
| Quinn, stream per message | 0.00 (0.00) | 8.0 (8.6) | 5.7 (5.8) | 8.0 (9.2) | 9.1 (9.8) | 0 | 1.90 |
| ENet, unreliable | 0.00 (0.00) | 7.9 (8.1) | 5.6 (5.6) | 7.6 (8.3) | 8.9 (9.4) | 0 | 1.53 |
| ENet, reliable | 0.00 (0.00) | 7.9 (8.7) | 5.6 (5.7) | 7.7 (8.1) | 8.0 (9.0) | 0 | 1.79 |
| **no loss, 40 ms RTT** | | | | | | | |
| raw UDP | 0.00 (0.00) | 21.3 (21.7) | 20.3 (20.4) | 21.1 (21.7) | 21.4 (21.8) | 0 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.00) | 21.2 (21.4) | 20.4 (20.4) | 21.3 (21.5) | 21.6 (21.7) | 0 | 3.29 |
| velark-native | 0.00 (0.00) | 21.4 (21.6) | 20.4 (20.4) | 21.6 (22.2) | 21.9 (22.5) | 0 | 1.84 |
| Quinn, datagrams | 0.00 (0.00) | 21.7 (21.9) | 20.6 (20.6) | 21.8 (22.1) | 22.1 (22.9) | 0 | 1.85 |
| Quinn, stream per message | 0.00 (0.00) | 22.0 (22.2) | 20.6 (20.6) | 22.1 (22.4) | 22.3 (23.2) | 0 | 1.89 |
| ENet, unreliable | 0.00 (0.00) | 21.7 (21.8) | 20.5 (20.5) | 21.5 (21.8) | 21.9 (22.2) | 0 | 1.53 |
| ENet, reliable | 0.00 (0.00) | 21.7 (21.9) | 20.5 (20.5) | 21.5 (22.4) | 21.8 (22.7) | 0 | 1.79 |
| **1 % loss, 10 ms RTT** | | | | | | | |
| raw UDP | 1.20 (1.33) | lost (lost) | 5.3 (5.3) | 7.1 (7.8) | lost (lost) | 21 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.00) | 24.6 (25.5) | 5.3 (5.3) | 7.4 (12.4) | 55.0 (55.1) | 0 | 3.29 |
| velark-native | 0.00 (0.00) | 11.0 (19.0) | 5.4 (5.4) | 7.5 (7.6) | 7.6 (8.1) | 0 | 2.32 |
| Quinn, datagrams | 1.00 (1.40) | 14.4 (lost) | 5.6 (5.6) | 9.4 (35.6) | 28.3 (37.4) | 0 | 1.87 |
| Quinn, stream per message | 0.00 (0.00) | 26.6 (36.2) | 5.6 (5.6) | 9.8 (36.3) | 26.6 (36.8) | 0 | 1.93 |
| ENet, unreliable | 1.07 (1.33) | lost (lost) | 5.4 (5.5) | 7.8 (29.6) | 28.8 (30.7) | 0 | 1.53 |
| ENet, reliable | 0.00 (0.00) | 27.6 (28.8) | 5.5 (5.5) | 27.8 (28.7) | 29.0 (29.8) | 0 | 1.82 |
| **5 % loss, 10 ms RTT** | | | | | | | |
| raw UDP | 5.20 (5.60) | lost (lost) | 5.4 (5.4) | lost (lost) | lost (lost) | 130 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.07) | 25.9 (26.0) | 5.4 (5.4) | 56.0 (56.1) | 56.2 (56.4) | 0 | 3.29 |
| velark-native | 0.00 (0.00) | 26.8 (27.5) | 5.4 (5.4) | 9.7 (10.4) | 12.0 (12.8) | 0 | 2.92 |
| Quinn, datagrams | 4.73 (5.47) | lost (lost) | 5.6 (5.6) | 37.2 (46.2) | 55.9 (56.9) | 0 | 1.89 |
| Quinn, stream per message | 0.00 (0.00) | 37.9 (38.3) | 5.6 (5.6) | 37.4 (41.1) | 56.3 (66.1) | 0 | 2.03 |
| ENet, unreliable | 4.93 (5.67) | lost (lost) | 5.5 (5.5) | 41.9 (756.1) | 76.0 (905.3) | 0 | 1.56 |
| ENet, reliable | 0.13 (4.53) | 56.8 (1204.7) | 5.5 (5.5) | 37.7 (754.9) | 38.1 (905.1) | 0 | 1.96 |
| **5 % loss, 40 ms RTT** | | | | | | | |
| raw UDP | 5.20 (5.60) | lost (lost) | 20.3 (20.4) | lost (lost) | lost (lost) | 130 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.07) | 40.9 (41.2) | 20.4 (20.4) | 70.7 (71.0) | 71.1 (72.2) | 0 | 3.29 |
| velark-native | 0.00 (0.00) | 71.3 (73.7) | 20.4 (20.4) | 24.9 (28.3) | 25.8 (66.8) | 0 | 3.05 |
| Quinn, datagrams | 5.20 (5.67) | lost (lost) | 20.6 (20.6) | 82.7 (85.1) | 91.4 (111.9) | 0 | 1.87 |
| Quinn, stream per message | 0.00 (0.07) | 84.0 (84.5) | 20.6 (20.7) | 83.3 (111.0) | 92.5 (129.9) | 0 | 2.01 |
| ENet, unreliable | 4.87 (5.40) | lost (lost) | 20.5 (20.5) | 165.3 (221.5) | 266.0 (370.2) | 0 | 1.56 |
| ENet, reliable | 1.20 (4.87) | 160.2 (1220.6) | 20.5 (20.5) | 166.6 (321.0) | 216.0 (394.5) | 0 | 1.96 |
| **5 % loss, 100 ms RTT** | | | | | | | |
| raw UDP | 5.20 (5.60) | lost (lost) | 50.3 (50.4) | lost (lost) | lost (lost) | 130 | 1.29 |
| raw UDP, last 3 in each packet | 0.00 (0.07) | 70.9 (71.0) | 50.3 (50.4) | 101.0 (101.1) | 101.1 (101.3) | 0 | 3.29 |
| velark-native | 0.07 (0.07) | 70.8 (71.0) | 50.4 (50.4) | 58.2 (59.6) | 59.6 (91.8) | 0 | 3.37 |
| Quinn, datagrams | 5.27 (5.40) | lost (lost) | 50.6 (50.6) | 171.9 (182.6) | 173.7 (232.2) | 0 | 1.87 |
| Quinn, stream per message | 5.07 (5.40) | 172.7 (173.5) | 50.6 (50.7) | 172.9 (201.5) | 201.0 (242.7) | 0 | 2.00 |
| ENet, unreliable | 4.47 (5.40) | lost (lost) | 50.5 (50.5) | 250.4 (702.4) | 397.5 (852.9) | 0 | 1.56 |
| ENet, reliable | 10.80 (12.27) | 450.7 (1249.7) | 50.5 (50.5) | 259.5 (700.2) | 401.8 (849.7) | 0 | 1.95 |
| **20 % loss, 100 ms RTT** | | | | | | | |
| raw UDP | 21.00 (21.80) | lost (lost) | 50.4 (50.4) | lost (lost) | lost (lost) | 547 | 1.29 |
| raw UDP, last 3 in each packet | 0.93 (1.47) | 91.5 (lost) | 50.4 (50.4) | 151.9 (lost) | lost (lost) | 23 | 3.29 |
| velark-native | 0.20 (0.40) | 87.9 (90.6) | 50.4 (50.5) | 77.0 (96.1) | 95.8 (107.0) | 0 | 6.20 |
| Quinn, datagrams | 19.73 (20.47) | lost (lost) | 71.7 (78.3) | 417.4 (614.5) | 471.9 (673.0) | 0 | 1.95 |
| Quinn, stream per message | 20.13 (21.20) | 412.0 (434.6) | 91.2 (103.0) | 535.6 (541.4) | 591.7 (631.8) | 0 | 2.24 |
| ENet, unreliable | 20.33 (21.20) | lost (lost) | 281.3 (547.7) | 6875.3 (lost) | 7025.3 (lost) | 44 | 1.64 |
| ENet, reliable | 82.33 (95.40) | lost (lost) | 608.7 (1938.7) | lost (lost) | lost (lost) | 107 | 2.42 |
| **10 % loss in outages of 80 ms, 100 ms RTT** | | | | | | | |
| raw UDP | 8.40 (12.00) | lost (lost) | 50.5 (50.6) | lost (lost) | lost (lost) | 285 | 1.29 |
| raw UDP, last 3 in each packet | 4.93 (7.73) | lost (lost) | 50.5 (50.6) | lost (lost) | lost (lost) | 81 | 3.29 |
| velark-native | 5.60 (8.53) | lost (lost) | 50.6 (50.6) | 291.1 (381.3) | 342.1 (443.9) | 0 | 4.45 |
| Quinn, datagrams | 9.07 (13.73) | lost (lost) | 50.9 (51.0) | 501.8 (1218.8) | 550.6 (1368.2) | 0 | 1.82 |
| Quinn, stream per message | 9.73 (12.20) | 527.7 (624.9) | 50.9 (51.0) | 602.7 (691.1) | 666.5 (841.4) | 0 | 1.96 |
| ENet, unreliable | 8.60 (12.07) | lost (lost) | 50.8 (50.9) | 702.7 (6876.5) | 800.7 (7026.5) | 0 | 1.59 |
| ENet, reliable | 23.13 (31.87) | 1524.5 (6937.3) | 50.8 (51.0) | 1484.5 (6577.8) | 1633.8 (6728.1) | 0 | 2.13 |

"Lost" as a percentile means that more messages than that never arrived. Wire bytes
count both directions and include 28 bytes of IP and UDP headers per packet.

**At 20 % loss this table is unfair to ENet.** Each run stopped a fixed time after the last
message, while ENet was still repairing, and counted what was missing as lost. It now gets up to a
minute more. Measured again on a Windows PC, 5 runs of 30 s: with unreliable voice it lost no event
and their 99th percentile was 5.8 s (worst run 12.2 s). With reliable voice 319 events still did not
arrive, and the percentile was 10.2 s. The other blocks lost no events and are not affected.

## What this shows

* **Reliable events arrive sooner than with Quinn or ENet on every path with loss.** Their 99th
  percentile was 7.5 to 9.7 ms at 10 ms RTT, where Quinn's better mode took 9.4 to 37.2. At 40
  and 100 ms RTT it was 3 to 5 times shorter than Quinn's at random loss and 1.7 times in outages.
  The path alone takes half the RTT, so none of this leaves room for much larger factors.
* **At 1 % loss that percentile is a matter of luck** for every protocol that waits for a
  retransmission, since one message in a hundred is lost. The 99.5th shows it better: 7.6 ms
  against 27 to 28 for Quinn.
* **velark-native delivers voice in time where Quinn and ENet do not**, once a repair
  has to fit into a long round trip. At 20 % loss it missed 0.2 %, Quinn 20 %.
* **It pays with bandwidth once packets get lost**: 1.2 to 1.6 times as much as Quinn at 1 and 5 %
  loss and round trips up to 40 ms, 1.7 to 3.2 times at 100 ms. Without loss it uses
  up to 3 % less than Quinn. ENet, which does not encrypt, uses less than both.
* **Repeating the two messages before in every packet** loses hardly any voice up to 5 % loss
  either, and at 40 ms RTT it is faster: 41 against 71 ms. It needs more traffic at 10 and
  40 ms and half as much at 20 % loss, where it misses 0.9 %. Its events come later or not at
  all, and it has neither encryption nor congestion control.
* **Nobody rides out an outage of 80 ms well** with a deadline of 150 ms and 100 ms of
  round trip. velark-native missed 5.6 % of the voice there. The version before, which sent copies
  instead of sums, missed 3.8 % with 18 % more traffic. The ranges of the runs overlap.
* **Without loss all of them are equal** within the noise of this machine, apart from
  their overhead.

## How fair is it?

* Every transport runs in the modes that suit this traffic. ENet's packet throttle and
  its early disconnect are turned off. By default it dropped 4 % of the voice even
  without loss, because delays vary on a busy machine, and gave up at 20 % loss.
* ENet doubles its timeout with every loss of a message, and its reliable channels wait
  for the missing one. Three losses in a row stall such a channel for about two seconds.
  A busy machine inflates its timeout further.
* ENet is `rusty_enet`, a translation of the C library, not the C library itself.
  Neither it nor raw UDP encrypts anything.
* Quinn runs with its default settings. Tuning its acknowledgements or congestion
  control could improve it.
* Losses begin after the connection is up, so setup is not compared.
  velark-native measures the loss of a path before it repairs ahead of time, so the first
  losses of a session take longer to repair.
* This is one light workload on one machine with simulated loss. There is no bottleneck,
  no competing traffic and no real network in it. RakNet, Steam's sockets and commercial
  remote desktop protocols are missing.

## A game, a remote desktop and a file on one connection

```sh
cargo run --release -p velark-compare --bin mixed -- 20 5   # seconds per run, runs per path
```

One session carries all of this at once, from the client to the server:

| Class | Traffic | In time within | velark-native | Quinn |
|---|---|--:|---|---|
| positions | 64 B, 60 a second, only the newest matters | 100 ms | latest channel, priority 0 | datagrams, a send buffer of 200 B so that old ones make way |
| button presses | 32 B, 20 a second, reliable and ordered | 200 ms | reliable channel, priority 1 | one stream, highest priority |
| video | 30 frames a second of 7.5 kB, one of 50 kB every 2 s: 2 Mbit/s | 200 ms | unordered channel, priority 2, `max_age` 200 ms | a stream per frame, reset after 200 ms, middle priority |
| file | 16 KiB parts, as much as the path takes | | reliable channel, priority 3, window 1024, 2 MiB queue | one stream, lowest priority |

Quinn runs with its defaults apart from that, once with Cubic and once with its BBR. Both get
a 2 MiB receive buffer. The relay passes UDP payloads of up to 1472 bytes. The paths with a
limit queue one bandwidth-delay product (100 kB) and drop what does not fit.

Ages count from the time a message was due. "Newest position held" is the age of the latest
position the server has, looked at every millisecond. "Lost" never arrived, so for positions
it includes those replaced by newer ones. A class sends 1080 positions, 360 presses and 540
frames in the 18 counted seconds. Measured on an Intel Core i7-11700K (16 threads), Windows 11,
while other programs ran (CPU load sampled every 30 s: 33 % on average). The harness repeats a
run if its own relay or sender falls behind; that happened twice, both times on Quinn (Cubic)
at 5 % loss.

| Path, transport, class | In time % | p50 ms | p95 ms | p99 ms | p99.9 ms | Lost |
|---|--:|--:|--:|--:|--:|--:|
| **unlimited loopback** | | | | | | |
| velark-native, positions, each | 100.0 (100.0) | 4 (6) | 7 (11) | 8 (23) | 9 (51) | 0 (0) |
| velark-native, newest position held | 100.0 (100.0) | 12 (14) | 21 (24) | 23 (33) | 24 (66) |  |
| velark-native, button presses | 100.0 (100.0) | 4 (6) | 7 (11) | 8 (23) | 8 (39) | 0 (0) |
| velark-native, video frames | 100.0 (100.0) | 4 (6) | 7 (11) | 8 (20) | 9 (44) | 0 (0) |
| Quinn (Cubic), positions, each | 100.0 (100.0) | 4 (5) | 6 (7) | 7 (12) | 8 (18) | 0 (0) |
| Quinn (Cubic), newest position held | 100.0 (100.0) | 13 (14) | 20 (21) | 22 (24) | 23 (32) |  |
| Quinn (Cubic), button presses | 100.0 (100.0) | 5 (5) | 6 (6) | 7 (12) | 7 (18) | 0 (0) |
| Quinn (Cubic), video frames | 100.0 (100.0) | 4 (6) | 6 (7) | 7 (11) | 8 (17) | 0 (0) |
| Quinn (BBR), positions, each | 100.0 (100.0) | 5 (5) | 6 (7) | 8 (12) | 9 (14) | 0 (0) |
| Quinn (BBR), newest position held | 100.0 (100.0) | 13 (13) | 21 (21) | 22 (23) | 24 (29) |  |
| Quinn (BBR), button presses | 100.0 (100.0) | 4 (5) | 6 (6) | 7 (12) | 7 (15) | 0 (0) |
| Quinn (BBR), video frames | 100.0 (100.0) | 5 (5) | 6 (7) | 7 (13) | 9 (15) | 0 (0) |
| **20 Mbit/s, 40 ms RTT** | | | | | | |
| velark-native, positions, each | 99.8 (99.7) | 37 (37) | 47 (48) | 49 (49) | 50 (lost) | 2 (3) |
| velark-native, newest position held | 100.0 (100.0) | 45 (45) | 59 (59) | 62 (63) | 65 (65) |  |
| velark-native, button presses | 100.0 (100.0) | 37 (37) | 47 (48) | 48 (49) | 49 (50) | 0 (0) |
| velark-native, video frames | 100.0 (100.0) | 40 (40) | 51 (51) | 55 (58) | 66 (68) | 0 (0) |
| Quinn (Cubic), positions, each | 100.0 (100.0) | 50 (54) | 60 (61) | 61 (61) | 61 (61) | 0 (0) |
| Quinn (Cubic), newest position held | 100.0 (100.0) | 59 (62) | 72 (74) | 75 (76) | 77 (77) |  |
| Quinn (Cubic), button presses | 100.0 (100.0) | 50 (54) | 60 (60) | 61 (61) | 61 (61) | 0 (0) |
| Quinn (Cubic), video frames | 100.0 (100.0) | 54 (57) | 63 (64) | 73 (74) | 81 (143) | 0 (0) |
| Quinn (BBR), positions, each | 99.3 (98.5) | 60 (60) | 61 (61) | 62 (lost) | lost (lost) | 8 (16) |
| Quinn (BBR), newest position held | 100.0 (100.0) | 68 (69) | 76 (76) | 77 (81) | 90 (92) |  |
| Quinn (BBR), button presses | 100.0 (100.0) | 60 (60) | 61 (61) | 62 (116) | 141 (142) | 0 (0) |
| Quinn (BBR), video frames | 64.1 (59.6) | 143 (144) | lost (lost) | lost (lost) | lost (lost) | 36 (46) |
| **20 Mbit/s, 40 ms RTT, 1 % loss** | | | | | | |
| velark-native, positions, each | 99.8 (99.6) | 24 (24) | 28 (29) | 30 (37) | 37 (lost) | 2 (4) |
| velark-native, newest position held | 100.0 (100.0) | 32 (33) | 41 (42) | 44 (48) | 50 (81) |  |
| velark-native, button presses | 100.0 (100.0) | 24 (25) | 28 (29) | 30 (38) | 33 (50) | 0 (0) |
| velark-native, video frames | 100.0 (100.0) | 28 (28) | 71 (71) | 76 (78) | 85 (87) | 0 (0) |
| Quinn (Cubic), positions, each | 97.9 (97.2) | 29 (29) | 47 (48) | lost (lost) | lost (lost) | 23 (30) |
| Quinn (Cubic), newest position held | 100.0 (100.0) | 38 (38) | 58 (58) | 66 (68) | 74 (85) |  |
| Quinn (Cubic), button presses | 100.0 (100.0) | 29 (29) | 47 (47) | 58 (59) | 72 (92) | 0 (0) |
| Quinn (Cubic), video frames | 98.9 (96.3) | 47 (51) | 129 (178) | 190 (lost) | lost (lost) | 6 (14) |
| Quinn (BBR), positions, each | 98.1 (97.5) | 60 (60) | 61 (61) | lost (lost) | lost (lost) | 21 (27) |
| Quinn (BBR), newest position held | 100.0 (99.9) | 68 (68) | 76 (77) | 84 (86) | 93 (94) |  |
| Quinn (BBR), button presses | 100.0 (100.0) | 61 (61) | 62 (62) | 140 (142) | 142 (142) | 0 (0) |
| Quinn (BBR), video frames | 63.3 (62.2) | 144 (144) | lost (lost) | lost (lost) | lost (lost) | 33 (36) |
| **20 Mbit/s, 40 ms RTT, 5 % loss** | | | | | | |
| velark-native, positions, each | 99.5 (98.9) | 25 (25) | 31 (32) | 36 (lost) | lost (lost) | 5 (12) |
| velark-native, newest position held | 100.0 (100.0) | 34 (34) | 43 (43) | 48 (50) | 54 (58) |  |
| velark-native, button presses | 100.0 (100.0) | 25 (26) | 30 (34) | 36 (42) | 40 (53) | 0 (0) |
| velark-native, video frames | 100.0 (100.0) | 29 (29) | 76 (77) | 93 (121) | 123 (130) | 0 (0) |
| Quinn (Cubic), positions, each | 89.1 (88.4) | 35 (35) | lost (lost) | lost (lost) | lost (lost) | 118 (125) |
| Quinn (Cubic), newest position held | 99.6 (99.6) | 43 (44) | 70 (70) | 88 (91) | 109 (133) |  |
| Quinn (Cubic), button presses | 100.0 (100.0) | 35 (36) | 71 (80) | 106 (132) | 135 (182) | 0 (0) |
| Quinn (Cubic), video frames | 18.7 (15.2) | lost (lost) | lost (lost) | lost (lost) | lost (lost) | 410 (431) |
| Quinn (BBR), positions, each | 94.5 (93.3) | 60 (60) | lost (lost) | lost (lost) | lost (lost) | 59 (72) |
| Quinn (BBR), newest position held | 99.8 (99.6) | 68 (68) | 78 (80) | 91 (92) | 105 (109) |  |
| Quinn (BBR), button presses | 100.0 (99.7) | 61 (61) | 131 (141) | 142 (142) | 143 (173) | 0 (0) |
| Quinn (BBR), video frames | 62.0 (55.2) | 144 (144) | lost (lost) | lost (lost) | lost (lost) | 45 (52) |
| **20 Mbit/s, 40 ms RTT, 5 Mbit/s for 5 s** | | | | | | |
| velark-native, positions, each | 96.3 (94.6) | 38 (41) | 90 (104) | lost (lost) | lost (lost) | 21 (23) |
| velark-native, newest position held | 96.8 (95.1) | 46 (49) | 89 (100) | 177 (179) | 190 (191) |  |
| velark-native, button presses | 100.0 (100.0) | 38 (41) | 79 (91) | 158 (165) | 175 (176) | 0 (0) |
| velark-native, video frames | 99.6 (99.4) | 43 (45) | 99 (106) | 185 (186) | lost (lost) | 2 (3) |
| Quinn (Cubic), positions, each | 72.4 (72.4) | 52 (52) | 171 (172) | 179 (180) | 182 (lost) | 2 (3) |
| Quinn (Cubic), newest position held | 72.3 (72.3) | 62 (62) | 182 (182) | 189 (189) | 197 (203) |  |
| Quinn (Cubic), button presses | 100.0 (98.9) | 51 (52) | 171 (172) | 178 (181) | 181 (327) | 0 (0) |
| Quinn (Cubic), video frames | 99.1 (98.9) | 55 (56) | 183 (185) | 198 (198) | lost (lost) | 3 (4) |
| Quinn (BBR), positions, each | 71.7 (71.1) | 61 (61) | 181 (181) | 182 (lost) | lost (lost) | 11 (16) |
| Quinn (BBR), newest position held | 72.3 (72.2) | 71 (72) | 192 (193) | 196 (196) | 203 (213) |  |
| Quinn (BBR), button presses | 100.0 (98.9) | 61 (61) | 181 (181) | 181 (182) | 181 (331) | 0 (0) |
| Quinn (BBR), video frames | 49.1 (43.9) | 216 (223) | lost (lost) | lost (lost) | lost (lost) | 170 (181) |
| **20 Mbit/s, 40 ms RTT, 8 ms jitter** | | | | | | |
| velark-native, positions, each | 99.9 (99.8) | 54 (55) | 59 (59) | 61 (61) | 61 (62) | 1 (2) |
| velark-native, newest position held | 100.0 (100.0) | 62 (63) | 72 (72) | 74 (75) | 77 (77) |  |
| velark-native, button presses | 100.0 (100.0) | 54 (55) | 59 (59) | 61 (61) | 61 (62) | 0 (0) |
| velark-native, video frames | 100.0 (100.0) | 60 (60) | 63 (63) | 78 (78) | 80 (80) | 0 (0) |
| Quinn (Cubic), positions, each | 96.4 (93.9) | 35 (36) | 58 (lost) | lost (lost) | lost (lost) | 39 (66) |
| Quinn (Cubic), newest position held | 100.0 (100.0) | 44 (44) | 67 (68) | 77 (78) | 85 (87) |  |
| Quinn (Cubic), button presses | 100.0 (100.0) | 36 (41) | 57 (59) | 62 (71) | 70 (73) | 0 (0) |
| Quinn (Cubic), video frames | 29.8 (12.4) | lost (lost) | lost (lost) | lost (lost) | lost (lost) | 322 (423) |
| Quinn (BBR), positions, each | 99.3 (98.9) | 63 (63) | 68 (68) | 69 (lost) | lost (lost) | 8 (12) |
| Quinn (BBR), newest position held | 100.0 (100.0) | 71 (71) | 81 (81) | 84 (84) | 95 (96) |  |
| Quinn (BBR), button presses | 100.0 (100.0) | 63 (64) | 68 (68) | 103 (148) | 151 (151) | 0 (0) |
| Quinn (BBR), video frames | 90.9 (89.3) | 70 (70) | 236 (237) | lost (lost) | lost (lost) | 11 (13) |

| Path | Transport | File MB/s | Wire / payload |
|---|---|--:|--:|
| unlimited loopback | velark-native | 262.03 (188.94) | 1.05 (1.05) |
| unlimited loopback | Quinn (Cubic) | 286.41 (224.23) | 1.05 (1.05) |
| unlimited loopback | Quinn (BBR) | 279.29 (223.85) | 1.05 (1.05) |
| 20 Mbit/s, 40 ms RTT | velark-native | 2.14 (2.14) | 1.05 (1.06) |
| 20 Mbit/s, 40 ms RTT | Quinn (Cubic) | 2.15 (2.15) | 1.07 (1.07) |
| 20 Mbit/s, 40 ms RTT | Quinn (BBR) | 2.13 (2.12) | 2.28 (2.49) |
| 20 Mbit/s, 40 ms RTT, 1 % loss | velark-native | 1.85 (1.80) | 1.07 (1.08) |
| 20 Mbit/s, 40 ms RTT, 1 % loss | Quinn (Cubic) | 0.17 (0.14) | 1.10 (1.11) |
| 20 Mbit/s, 40 ms RTT, 1 % loss | Quinn (BBR) | 2.12 (2.11) | 2.28 (2.42) |
| 20 Mbit/s, 40 ms RTT, 5 % loss | velark-native | 1.84 (1.75) | 1.13 (1.13) |
| 20 Mbit/s, 40 ms RTT, 5 % loss | Quinn (Cubic) | 0.00 (0.00) | 2.59 (3.40) |
| 20 Mbit/s, 40 ms RTT, 5 % loss | Quinn (BBR) | 2.13 (2.11) | 2.38 (2.41) |
| 20 Mbit/s, 40 ms RTT, 5 Mbit/s for 5 s | velark-native | 1.62 (1.61) | 1.06 (1.06) |
| 20 Mbit/s, 40 ms RTT, 5 Mbit/s for 5 s | Quinn (Cubic) | 1.65 (1.65) | 1.08 (1.08) |
| 20 Mbit/s, 40 ms RTT, 5 Mbit/s for 5 s | Quinn (BBR) | 1.68 (1.65) | 2.24 (2.39) |
| 20 Mbit/s, 40 ms RTT, 8 ms jitter | velark-native | 2.14 (2.14) | 1.12 (1.12) |
| 20 Mbit/s, 40 ms RTT, 8 ms jitter | Quinn (Cubic) | 0.00 (0.00) | 2.31 (3.68) |
| 20 Mbit/s, 40 ms RTT, 8 ms jitter | Quinn (BBR) | 1.29 (1.28) | 2.58 (2.64) |

### What this shows

* **velark-native kept every class usable on every path with a limit**: presses all arrived,
  at least 99.4 % of video frames were in time in every run, and at least 98.9 % of positions,
  except where the rate dropped (96.3 % in the median run, the queue overflows then).
* **Nor do the other classes starve the file.** With up to 5 % loss or with
  jitter it moved 1.8 to 2.1 MB/s of the 2.25 left by video, 1.6 where the rate dropped for 5 s.
* **Quinn with Cubic is close on the clean path**, and its file is as fast through the drop in
  rate, though only 72 % of positions are in time there. Under random loss Cubic backs off: at
  1 % the file gets 0.17 MB/s, at 5 % none, and 19 % of the video is in time. That is what
  Cubic does with random loss, not a fault in the mapping.
* **Quinn with BBR keeps the file moving under loss**, at up to 2.3 times velark-native's bytes on
  the wire here, and loses a third or more of the video on most paths with a limit, also without
  any loss.
* **Positions and presses are not held up by the file** in velark-native: their ages stay near
  those of the path plus the queue that the file builds.
* **Where velark-native is behind**: without a limit its file was slower in the median (262
  against 286 MB/s, figures that mostly measure the relay). Through the drop in rate it loses
  more positions (21 of 1080 against 2 with Cubic, whose positions arrive late instead). With
  jitter its positions are older than Quinn's with Cubic (54 against 35 ms at the median),
  because Cubic sends almost nothing there and leaves the queue empty. At 1 % loss Quinn with BBR moved the file faster (2.12 against
  1.85 MB/s), for twice the bytes.

### What it does not show

* The relay is one process on loopback, not a network. No competing flows share the queue, so
  nothing here says how fair either is to others. All data goes one way.
* The jitter path delays every packet on its own, which reorders far more than most real links.
  Quinn's fixed threshold of 3 packets takes that for loss. A short trial with
  `packet_threshold(100)` raised Cubic's video from about 4-30 % to 67-88 % in time; its file
  still crawled. velark-native learns how much reordering to expect.
* Without a limit the relay is the bottleneck, and its speed varies with the machine.
* One run is 20 s. Rare events, and the start of a session, are not covered.
* In early trials, 4 of about 20 runs of velark-native at 1 % loss had presses up to 0.9 s late
  and a slow file. It did not come back in more than 70 later runs, including those above and
  24 with other losses made to look for it, and the cause is not known. The relay did not report its own lateness then.
