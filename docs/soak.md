# Hours under load

Do the engine and the kit stay correct, fast and bounded in memory when they run for long? Two programs try it over real UDP on loopback, and seeded tests look for faults with seeds that nobody has tried.

```sh
cargo run --release -p velark-native --example soak -- 10 24 5    # the engine alone
cargo run --release -p velark-kit --example soak -- 10 24 5       # rooms, state, calls, streams, pipes
crates/velark-kit/tests/fuzz.sh 600                               # seeded tests for ten minutes
```

The numbers of a soak are minutes, clients, minutes of a round, and a seed. Memory and open files are read on Linux only. The workflow [`soak.yml`](../.github/workflows/soak.yml) runs all three every Sunday, with the [fuzzers that coverage guides](../fuzz/README.md), and by hand for as long as you like. Pull requests do not wait for it.

## What a soak does

Clients send every kind of traffic at once, both ways. They come and leave with a goodbye, without a word, or because the server ends the session. Those of the engine also move to other addresses, while garbage and a client with an unknown key arrive at the server. Those of the kit fall asleep for longer than the idle timeout and have to find their way back into their room. After each round all are gone.

It fails if

* a message is changed, comes twice, or comes out of order where order is promised,
* something reliable does not arrive although its session ended properly,
* a session, a room or an open file stays behind,
* what the empty server holds grows by more than 512 KiB from the first round to the last,
* the memory of the last quarter is more than 10 % above that of the second, with some slack: 8 MiB for the process, 1 MiB for the heap of the server,
* more than one dial in a hundred fails.

We planted a leak, a message handled twice and one that is thrown away, one at a time. It reported each of them.

*In time* is a limit for each class in the program, for example 100 ms for voice in the engine. State and video may be replaced by newer ones, so not all that is missing was lost. Clients and server share one machine, and their CPU time is counted together.

## Almost five hours

Eight runs of 17,100 s each on 2026-12-27, 00:23 to 05:23 UTC, on GitHub's shared runners, with the code from before #292 to #318. *With loss* means `netem` with 10 ± 3 ms and 1 % loss each way on loopback. Times are p50 / p99 / p99.9.

The engine, with 64 clients, or 48 with loss:

| | x86-64 | ARM | x86-64 with loss | ARM with loss |
|---|--:|--:|--:|--:|
| Processor | Xeon 8573C | Neoverse-N2 | Xeon 8370C | Neoverse-N2 |
| Sessions | 25,795 | 25,698 | 19,735 | 19,512 |
| Data in messages | 790.5 GB | 790.6 GB | 590.0 GB | 590.4 GB |
| Voice in time | 100.000 % | 100.000 % | 99.995 % | 99.996 % |
| Voice | 0.09 / 1.25 / 1.63 ms | 0.10 / 1.25 / 1.57 ms | 10 / 20 / 50 ms | 10 / 20 / 50 ms |
| Events, none lost | 0.09 / 1.25 / 1.63 ms | 0.10 / 1.25 / 1.57 ms | 10 / 16 / 49 ms | 10 / 16 / 49 ms |
| Video | 0.18 / 1.44 / 2.43 ms | 0.19 / 1.44 / 2.43 ms | 13 / 50 / 74 ms | 13 / 50 / 74 ms |
| Files, none lost | 0.47 / 2.62 / 5.25 ms | 0.46 / 2.69 / 9.73 ms | 32 / 180 / 319 ms | 32 / 180 / 319 ms |
| Memory of the process | 138.9 → 139.8 MB | 135.8 → 137.4 MB | 149.8 → 151.4 MB | 149.2 → 149.0 MB |
| Heap of the server | 34.52 → 34.64 MB | 34.46 → 34.63 MB | 42.15 → 42.22 MB | 42.11 → 42.30 MB |
| CPU time, all in one process | 42 % of a core | 44 % | 73 % | 75 % |

The kit, with 48 clients. Its video did not yet follow the advised bit rate:

| | x86-64 | ARM | x86-64 with loss | ARM with loss |
|---|--:|--:|--:|--:|
| Processor | Xeon 6975P-C | Neoverse-N2 | Xeon 8573C | Neoverse-N2 |
| Sessions | 22,682 | 22,643 | 22,721 | 22,834 |
| Data in messages | 320.0 GB | 319.7 GB | 316.3 GB | 315.7 GB |
| Chat, none lost | 0.11 / 0.85 / 1.22 ms | 0.18 / 1.15 / 1.70 ms | 20 / 54 / 62 ms | 20 / 54 / 62 ms |
| Voice in time | 100.000 % | 100.000 % | 98.768 % | 98.764 % |
| Video in time | 100.000 % | 100.000 % | 99.966 % | 99.965 % |
| Pipes, none lost | 0.61 / 1.57 / 2.11 ms | 0.86 / 2.30 / 3.13 ms | 63 / 467 / 573 ms | 63 / 459 / 590 ms |
| Memory of the process | 185.6 → 185.7 MB | 165.4 → 166.1 MB | 232.7 → 235.1 MB | 214.8 → 216.5 MB |
| Heap of the server | 20.94 → 20.94 MB | 20.96 → 20.99 MB | 32.62 → 32.72 MB | 32.49 → 32.81 MB |
| CPU time, all in one process | 79 % of a core | 107 % | 164 % | 196 % |

Memory is that of the second quarter and of the last. Nothing was changed, doubled or out of order, no dial failed, and no session or file stayed behind.

The two runs of the engine with loss still ended as failed, with 8 reports for 39,247 sessions. All said that a client had left with a goodbye and the server gave `Superseded` as the end. The goodbye had not arrived when the same client dialed again, and then this is the right reason. The program now accepts it.

What an empty server of the engine held rose with loss from 1.49 to 1.63 MB over the ten rounds, and that of the kit from 1.26 to 1.29 MB. That is within the 512 KiB allowed. The next runs show that it does not go on.

## Four more hours, with the changes of #349 to #373

Eight runs of 14,400 s each on 2027-01-01, 19:57 to 23:58 UTC, on the same runners and links, with 48 clients and 16 rounds. The code was `57acf56` with #349 to #361 and #363 to #373, which were still open, and three lines so that #357 does not undo what #363 does. Times are p50 / p99 / p99.9.

| The engine | x86-64 | ARM | x86-64 with loss | ARM with loss |
|---|--:|--:|--:|--:|
| Processor | Xeon 8573C | Neoverse-V3 | EPYC 9V45 | Neoverse-N2 |
| Sessions | 17,238 | 16,911 | 16,828 | 16,946 |
| Data in messages | 495.2 GB | 495.3 GB | 495.1 GB | 495.0 GB |
| Voice in time | 100.000 % | 100.000 % | 100.000 % | 100.000 % |
| Events, none lost | 0.07 / 1.22 / 1.53 ms | 0.04 / 1.15 / 1.31 ms | 10 / 14 / 49 ms | 10 / 14 / 49 ms |
| Files, none lost | 0.44 / 2.50 / 4.99 ms | 0.29 / 2.30 / 6.40 ms | 31 / 147 / 250 ms | 31 / 147 / 246 ms |
| Memory of the process | 110.5 → 111.2 MB | 108.4 → 108.3 MB | 150.6 → 150.9 MB | 148.6 → 149.3 MB |
| Heap of the server | 26.16 → 26.18 MB | 26.16 → 26.23 MB | 41.57 → 41.47 MB | 41.40 → 41.55 MB |
| CPU time, all in one process | 33 % of a core | 21 % | 66 % | 73 % |

| The kit | x86-64 | ARM | x86-64 with loss | ARM with loss |
|---|--:|--:|--:|--:|
| Processor | EPYC 7763 | Neoverse-N2 | Xeon 8573C | Neoverse-N2 |
| Sessions | 19,235 | 19,368 | 19,283 | 19,456 |
| Data in messages | 208.5 GB | 208.8 GB | 206.7 GB | 206.5 GB |
| Chat, none lost | 0.20 / 1.25 / 1.95 ms | 0.17 / 0.88 / 1.44 ms | 20 / 53 / 62 ms | 20 / 53 / 62 ms |
| Voice in time | 100.000 % | 100.000 % | 98.817 % | 98.818 % |
| Video in time | 100.000 % | 100.000 % | 99.956 % | 99.955 % |
| Pipes, none lost | 1.18 / 4.48 / 6.78 ms | 0.85 / 2.30 / 3.20 ms | 66 / 410 / 541 ms | 65 / 410 / 541 ms |
| Memory of the process | 176.9 → 177.9 MB | 158.4 → 158.8 MB | 240.5 → 247.2 MB | 225.0 → 230.2 MB |
| Heap of the server | 17.62 → 17.73 MB | 17.71 → 17.70 MB | 29.69 → 29.98 MB | 29.51 → 29.45 MB |
| CPU time, all in one process | 138 % of a core | 101 % | 182 % | 191 % |

All eight passed: nothing was changed, doubled or out of order, nothing reliable was missing, no dial failed, and no session or file stayed behind. The fuzzer of the handshake ran for an hour beside them, 1.6 million inputs, and found no crash.

Do not compare the CPU time with that of the runs above. The engine had fewer clients here, and most processors were others.

An empty server of the engine held 1.43 MB after the first round and 1.59 to 1.63 MB from the sixth to the last, with and without loss. That of the kit held 1.26 MB and then 1.28 to 1.29 MB, and once 1.34 MB for one round. So it fills up and is no leak. With loss, the process of the kit grew by 2 to 3 % while the heap of its server did not. Clients and server share the process, and we did not look for which part it is.

## Bad links

Measured on 2026-12-27 on GitHub's shared `ubuntu-latest` runners (x86-64), with `netem` on loopback, which acts on both ways. Every row is one run. Nothing was changed, doubled or out of order in any of them, and nothing reliable was missing.

The engine, 24 clients for 8 minutes, or 12 on the narrow link and 300 on the last:

| Link | Voice in time | Voice p50 / p99 / p99.9 | Events p99 | Video in time | Files p50 / p99 |
|---|--:|--:|--:|--:|--:|
| 20 ± 15 ms, 10 % loss | 99.20 % | 24 / 84 / 193 ms | 115 ms | 75.85 % | 0.51 / 13.9 s |
| 80 ± 5 ms, bursts of loss (0.5 % begin, 20 % end) | 94.98 % | 80 / 111 / 160 ms | 270 ms | 93.61 % | 0.28 / 1.5 s |
| 10 ms, 10 % twice, 30 % early, 1 % damaged | 99.98 % | 10 / 30 / 42 ms | 30 ms | 99.36 % | 0.62 / 7.2 s |
| 5 ms, 60 Mbit/s for all, a queue of 200 packets | 98.97 % | 39 / 80 / 121 ms | 99 ms | 77.57 % | 1.4 / 26 s |
| Loopback alone, 300 clients | 100.00 % | 0.4 / 1.8 / 2.3 ms | 1.8 ms | 99.99 % | 1.1 / 5.0 ms |

The kit, 24 clients in rooms of 6 for 5 minutes, or 100 on the last. A message to the others in a room takes the way twice:

| Link | Chat p50 / p99 | Voice in time | Video in time | Pipes p50 / p99 |
|---|--:|--:|--:|--:|
| 10 ms | 20 / 21 ms | 100.00 % | 100.00 % | 42 / 104 ms |
| 10 ms, 10 % twice | 20 / 21 ms | 100.00 % | 100.00 % | 42 / 104 ms |
| 10 ms, 1 % damaged | 20 / 43 ms | 99.75 % | 99.99 % | 51 / 352 ms |
| 10 ms, 30 % early | 20 / 45 ms | 100.00 % | 86.42 % | 0.52 / 9.4 s |
| 20 ± 15 ms, 10 % loss | 52 ms / 2.1 s | 99.23 % | 75.60 % | 1.3 / 10.0 s |
| 80 ± 5 ms, bursts of loss | 164 / 377 ms | 84.35 % | 77.93 % | 0.54 / 1.7 s |
| Loopback alone, 100 clients | 0.1 / 2.0 ms | 100.00 % | 100.00 % | 0.8 / 3.3 ms |

What this shows:

* On ways of up to 20 ms, voice and calls hold up even with much loss. What suffers is what may wait, and most of all pipes and files.
* A link that lets every third packet overtake the others by 10 ms loses nothing, and still makes pipes twelve times slower at the median. We have not found out why.
* On a link of 160 ms and more there and back, the limit of 200 ms for voice leaves little for the jitter buffer, so 15 % came too late.
* The run with bursts of loss was reported as a failure: the heap of the server rose from 19.8 to 23.1 MB within its 5 minutes. It held 1.22 MB once all had left, as in the other runs, so nothing had leaked.
* Video has to keep to the bit rate that the kit advises. An earlier version of the soak did not, and then 35 to 37 % of it came in time on the links with 10 % loss or many early packets, and some files took longer than the 20 s for which the program waits.
* With 300 clients of the kit the one thread of the server was too slow. Chat took 6.6 s at the median, and most calls ran out of time.

## Memory

An empty server of the kit held 1.22 to 1.24 MB after each of three rounds, with up to 389 sessions of 24 clients in 8 minutes. That of the engine held 1.34 and then 1.35 MB (308 sessions, 6 minutes, ARM). Most of it is there from the start. Each run kept its number of open files.

## Faults found

* The pipes of the kit took over a number of the peer before they checked it. Fixed in #281, with a test and the seed that found it.
* A client that lost its session twice in a row could not tell which of its old rooms it was back in, if the server had started again in between and used an id twice. An application then took one room for the other. Fixed in #321: `Rejoined` gives the number of the old room, which is not used again.
* State did not reach a member whose line was too slow for one update. Two of our seeds failed because of it. Fixed in #295.

The other seeds that failed did so because of the tests: a simulated network that did not send what a late timer asked for, a handshake that rightly gave up after five seconds with 20 % loss, calls whose time was not over yet, joins that the server of the fuzzer never answered, and counts that vary with the random keys.
