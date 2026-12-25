Ready-made programs. No Rust needed.

* **`velark-app`: talk to each other in a window.** Unpack, start it, type your name, press Start, and send your friends the invite. They paste it and press Join. On a Mac it is `Velark.app`.
* `velark-voice`: the same in a terminal, also for a room that runs on its own.
* `velark-room`: chat, positions and reconnecting without sound, to try the framework.

If in doubt, wear headphones. The README in the package says more.

## New in 0.9.0

* **Files go up to three times as fast on fast lines over long distances.** On a line of 50 Mbit/s with a round trip of 100 ms: 35 Mbit/s, 13 before. Everybody involved needs 0.9.0 for that. Ordinary lines were full before and still are.
* **The engine below is better with large data**, for those who build on it: it gets its share next to other downloads, a transfer that is alone no longer keeps the buffer of a slow line full, and fewer packets are taken for lost that were only late.

These were measured in simulations and on one computer, not between two homes.

It works together with 0.6.0 and newer, and invites stay the same.

If you come from a version before 0.5.0: private rooms need a new invite, and older programs refuse it.

No program can keep the people in a call from recording it.

**Experimental.** Nobody independent has checked the security, so do not use it for anything sensitive. The sound has been measured in simulated rooms and never been listened to, no real router was tried, no two homes were connected, push to talk was never tried beside a real game, no real headset was unplugged in a call, and the window has only been seen on Windows. The programs are not signed, so Windows and macOS warn before the first start. The `.sha256` files let you check a download.
