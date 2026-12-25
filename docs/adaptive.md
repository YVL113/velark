# Adapting the send rate

A fixed video bitrate fails when the path gets slower: packets pile up in a router until they are late or lost. `rate::Controller` lowers the rate when that starts and raises it again once the path is clear.

```rust
let limits = Limits { floor: 30_000, ceiling: 600_000, queue_delay: Duration::from_millis(25) };
let mut control = Controller::new(limits, 300_000).ok_or("limits")?;
// Every 100 ms or so:
let now = Instant::now();
if control.observe(Path::snapshot(&conn), now) != Change::Held {
    pacer.set_rate(control.bytes_per_second(), now);
    // Give the encoder its new target too, minus voice, controls and headers.
}
```

| Signal | Reaction |
| --- | --- |
| Round trip more than `queue_delay` above the baseline, and not falling | Cut by 15 to 50 %, more for a longer queue |
| More than 10 % loss over at least 20 packets | Cut by 15 to 50 %, more for heavier loss |
| More than 2 % loss, or more than half of `queue_delay` | Hold |
| Otherwise, if at least half of the rate is in use | Grow by 10 % per second, at least 1200 bytes/s |

After a cut, the controller waits one round trip, but at least 200 ms and at most a second. The baseline is the lowest round trip of the last 10 to 20 seconds, so a longer route becomes the new normal. For the same reason, a queue that never drains for that long is mistaken for a longer route.

The rate covers everything on the connection. Changing the pacer alone only moves the queue into the sender, where packets expire; the encoder has to follow. QUIC congestion control stays active and can hold traffic below this rate.

## A link that slows down and recovers

```sh
cargo run --locked --example adaptive
```

For 60 simulated seconds, a sender fills its budget with 1006-byte packets over a link of 400 kB/s, which drops to 120 kB/s from second 15 to 35. The link queues up to 48 kB and adds 20 ms each way. Packets are useful within the 80 ms lifetime of the video profile. The fixed sender stays at 300 kB/s, where the adaptive one starts.

```csv
policy,offered,link_drop,late,useful,rate_before,rate_reduced,rate_after
fixed,17895,3615,2497,11783,300000,300000,300000
adaptive,15612,18,143,15451,405704,114366,373722
```

The last three columns show the rate in bytes/s after 14, 34 and 59 seconds.

This is a model with one flow, no other traffic and no QUIC underneath. It shows how the controller reacts, not how it performs on a real network, where it is untested. It makes no claim to share a link fairly.
