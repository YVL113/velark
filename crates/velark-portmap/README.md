# velark-portmap

Friends can only reach a room at your home if your router passes their datagrams on to your computer. This crate asks the router to do that for one UDP port, so that nobody has to open its settings page. No server of anybody else is involved.

It has **not been tried on a real router**. The tests talk to fakes on 127.0.0.1.

```rust,no_run
# async fn run() -> Result<(), velark_portmap::Error> {
let hour = std::time::Duration::from_secs(3600);
let mut mapping = velark_portmap::open(7000, 0, hour).await?;
println!("reach me at {} ({})", mapping.external(), mapping.protocol());
// mapping.next_event().await reports a new address or a failed renewal.
mapping.close().await?;
# Ok(())
# }
```

## What it does to the router

It makes one forward: an external UDP port to `local_port` of this computer. That opens your program to the whole internet, so only do it when the user asks, and the program has to cope with strangers.

It asks by PCP (RFC 6887), then NAT-PMP (RFC 6886), then UPnP IGD. The external port may differ from the wanted one. With UPnP, a port that another computer holds is left alone and up to 8 ports are tried. UPnP forwards are described as `velark`. A router that keeps no description is still asked to renew and remove the forward at the port where we made it.

## How it is undone

* `close().await` removes the forward. Dropping the `Mapping` does too, if the runtime lives on long enough.
* Every forward has an end, `lifetime` (a minute to a day), and is renewed at half time. After a crash it goes by itself.
* A PCP or NAT-PMP reply can get lost after the router already made the forward. So a request without an answer is followed by a removal, also when you drop `open` while it is waiting. NAT-PMP's removal is repeated until confirmed if the call runs on; a removal sent while you give up, and PCP's, is one datagram. If that is lost, the forward lasts until its lifetime ends. Giving up during a UPnP request can leave its forward too, until then.
* Some UPnP routers only make forwards without an end. That is refused with `Error::OnlyPermanent`, unless `Options::allow_permanent` is set. Such a forward stays after a crash until the program runs again and closes it, or you delete it in the router.

## When it cannot work

`Error::NotPublic` means the router's own address is not on the internet: a second router, or carrier NAT (100.64.0.0/10). No forward helps there, and none is left behind. `Error::NoRouter` means nothing answered, often because the router has these protocols off. IPv4 only.

## Finding the router

The standard library cannot name the default gateway. It is read from `/proc/net/route` on Linux and from `route` on Windows and macOS, using only the numbers. PCP and NAT-PMP go to that address, and a UPnP answer is only believed from it. This is stricter than believing whoever answers the search first. If the system does not tell (some phones), `.1` and `.254` of your own /24 are asked and a UPnP answer from any private address is believed.

## Trust

Anyone in your local network can forge these replies. Reads are limited in size and time, a UPnP description must be on the very address that answered and that a local one, redirects and XML entities are not followed, and PCP replies must carry the request's nonce. None of that proves who answered: treat `external()` as an address to try.

## Not tested

No real router, so no real vendor's quirks. The `route` output of macOS and Linux is only tested on samples. A second address on the router, a VPN as default route and waking from sleep have not been tried. Address changes are noticed at the next renewal, not from the router's announcements.
