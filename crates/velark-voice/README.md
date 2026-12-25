# velark-voice

A small voice chat over [`velark-kit`](../velark-kit/README.md), with your microphone and speakers. It shows what an application on the kit looks like, and lets you hear how the protocol does on your network.

It is experimental. It has had no security audit.

This is the program for the terminal. [`velark-app`](../velark-app/README.md) does the same with a window, and both meet in the same rooms.

## Talk to somebody

The program cancels echo and noise, so speakers should work. **This has only been tried on simulated rooms, never in a real one, and nobody has listened to it.** If the others hear themselves or you sound bad, wear headphones, and try `--raw`.

Everybody installs it once, from a copy of this repository:

```sh
cargo install --locked --path crates/velark-voice
```

One person starts the room and talks in it:

```sh
velark-voice host ann
```

It prints an invite, one long word that starts with `vlk`. Send it to the others in a chat. They type

```sh
velark-voice join vlk... ben
```

with the whole invite and their own name. The first time, your firewall may ask whether to let the program accept connections.

## Inviting and finding

An invite holds the key of the room and the addresses it may be reached at: up to three in your network (a VPN adds its own), and your public one with `--internet`. The guest tries them side by side, 250 ms apart, and takes the first that proves the key. It is lowercase letters and digits only, so chat programs leave it alone, and it has a checksum: a cut or mistyped invite is refused as such. **Whoever has an invite can enter**, so send it only to whom you want there. The old form, `join <address> <key> <name>`, still works.

At home nobody has to send anything if the host adds `--nearby`:

```sh
velark-voice host ann --nearby
velark-voice find            # on another computer: lists the rooms
velark-voice join ann ben    # by name, or by the code `find` shows
```

* **It is off unless asked for.** A room that can be found hands its key to whoever asks, so everybody in that network can see it and enter. That is fine at home and not in a cafe.
* Nothing is announced. The room answers questions on UDP port 47777, only from private and link-local IPv4 addresses, never with more bytes than the question had, and at most 20 times a second. A flood of questions can therefore keep others from finding the room.
* **An answer proves nothing.** Anybody in the network can answer under any name. Each room has a code, the start of its key, which the host's program prints: the first time you enter a room by name, you are asked to compare it before your microphone goes on. Entering by code does not ask. The key is then remembered in `velark-voice.known`, and another key under that name is refused later.
* `serve --nearby` calls its room `room-` and the first 4 digits of its code. Only one room on a computer can be found at a time.
* Networks that keep computers apart, as in many hotels, and networks that use public addresses inside do not work with `find`. Use an invite.
* The tests ask over loopback only. **Real broadcasting has not been tried.**

A line you type is chat. `/mute` turns your microphone off and on, `/deaf` silences everybody and your microphone with it until you type it again (or `/mute`), `/who` lists who is there and `/quit` leaves.

`/send <file>` offers a file of up to 1 GiB to everybody in a private room. Nothing is sent until somebody types `/get <number>`, and then only to them. It is saved in the folder they started in, never over another file. `/stop <number>` ends that, or takes your offer back. Who comes later does not see earlier offers, and a lost connection ends them all. A file that stops coming is given up after a minute.

* `devices` lists microphones and speakers. Without a choice it takes the usual ones of your computer. `--mic headset` or `--speakers "line out"` choose by a part of the name.
* `--raw` sends the microphone as it is: nothing is cancelled or suppressed, and silence is sent too.
* `serve` runs only the room, for a computer on which nobody talks.
* The key of the room is kept in `velark-voice.key`, so the same invite works again tomorrow, as long as your address stays. Whoever has that file can pose as your room.
* Over the internet, add `--internet` to `host` or `serve`. It asks your router to forward the UDP port, 7000 by default, prints a second invite with your public address too and removes the forward on `/quit` and Ctrl+C. Without the flag the router is left alone. It has not been tried on a real router. See [velark-portmap](../velark-portmap/README.md).
* If the router refuses, or sits behind carrier NAT, `host` tries **the door**: friends are let in one by one.
  1. The room asks public STUN servers (of Google, Cloudflare and Nextcloud) for its address and prints an invite for it. They learn your address and that you use such a program, nothing of the room. The guest's program asks them too.
  2. The guest joins with that invite and gets a code, such as `knock04bnw0e6wcatfs0r4g`, which holds their address. They send it back.
  3. You type the code into the room. Both routers now see datagrams going out to the other side and let the answers in, usually within seconds.

  This does not work if either router shows another port to everybody it talks to, as some company and mobile networks do. The program finds that out and says so. A guest who loses the room is shown the code again: the program gets back by itself after a lost connection of up to 5 minutes, but with a new address (another Wi-Fi) the host has to type the new code. The invite is good only while the room is open and the host keeps the same address, and `serve` has no door. A guest needs version 0.4.0 or newer. All of this was tested with simulated routers of four kinds, and the servers were asked from one real network, but no two real networks have been connected with it yet.
* A client that loses the room dials again by itself.

On Linux it needs the ALSA headers to build: `libasound2-dev` on Debian and Ubuntu, `alsa-lib-devel` on Fedora.

## Cleaning the microphone

In this order, on your own computer, before anything is sent:

1. **Echo cancelling.** An adaptive filter learns the way from your speakers to your microphone and subtracts it. It finds the delay of the sound cards by itself (up to 300 ms), covers 200 ms of echo after that, and stretches the sound of the speakers if their clock and the microphone's differ. Two filters run, and only what proves better is used, so that talking at the same time does not ruin it.
2. **Suppression** of what is left of the echo and of steady noise such as fans, by at most 15 dB for noise. Steady sounds count as noise: it also takes away a long held tone, and it is bad for music.
3. **Silence is not sent.** A frame before each word and 300 ms after it go along, so nothing starts or ends cut.

4. **Even volume.** Your speech is brought to about -20 dB of full scale, turned up by at most 24 dB and down by at most 18. It only moves while you talk and nothing can be heard from the speakers, so pauses do not pump. It does not turn noise up above -50 dB, and a limiter keeps peaks from clipping. It takes a second or two of talking to find a new microphone. With speakers it only learns while the others are quiet, and with `--raw` there is none.

It adds 10 ms of delay. Each 20 ms of sound takes about half a millisecond of one processor core, outside of the audio callbacks. A microphone quieter than about -50 dB while you talk is still too quiet: turn it up in your system.

### Measured on made-up rooms

The speech is synthesized, the room is 150 ms of random reflections, the speaker distorts a little, and there is fan noise. A real room is worse in ways this does not show: people move, speakers distort more, and laptops add processing of their own.

| | cleaned | untouched | microphone turned down 20 dB while others talk |
|---|---|---|---|
| Echo of the others, how much quieter | 27 dB | 0 dB | 20 dB |
| Your voice while they talk, quiet echo (signal to error) | 27 dB | 23 dB | 9 dB |
| The same, usual echo | 22 dB | 16 dB | 9 dB |
| The same, loud echo | 18 dB | 10 dB | 9 dB |

So turning the microphone down, the plain way, is not nearly as good: it hides echo less and takes your voice with it whenever the others talk. The echo is under the noise or not sent at all: in the simulations 0 to 3 % of it passed as speech.

* The filter is useful about 1 s after the others start talking, and about 1.3 s after the delay jumps. Until then your microphone is turned down while they talk.
* With clocks 100 parts per million apart it still removes 17 to 23 dB.
* Noise gets 14 dB quieter. Speech in loud noise (8 dB above it) gains 4 dB, in quiet noise about 1 dB.
* No speech was cut in the simulations, quiet speech included, and no silence was sent.

The numbers come from `cargo test --release -p velark-voice report -- --ignored --nocapture`.

Volume: six voices on six microphones from 24 dB too quiet to 10 dB too loud were 34 dB apart before and 1 dB apart after (`volume_report`). The gain then stays within 1.5 dB. Real voices and distances will spread more than that.

## Playing the others

Several loud voices are limited, not clipped. A voice fades in and out, so that nothing clicks. Lost or late frames are filled by repeating the last periods of the voice, fading out over 60 ms, which takes at most 0.2 ms of the audio callback for 8 voices.

How far the filled sound is from the lost one, as spectral distance in dB (less is better), on synthetic speech over 60 voices (`hidden_loss`):

| Frames lost | silence | the last frame, fading | at the pitch of the voice |
|---|---|---|---|
| 2 to 10 % one by one | 6.5 | 4.3 | 3.8 to 3.9 |
| 10 % in runs of 2 or 3 | 10.6 | 6.5 | 5.5 |

With a trembling pitch and breath the gain is smaller: 4.2 against 4.5, and 5.9 against 6.8. By signal to error ratio silence is best, as for any guess that is out of step.

Clocks of two sound cards 100 parts per million apart cost little: in half an hour of talking without a pause, a fast sender has 80 ms left out twice, a slow one runs dry 11 times for under a millisecond in all (`clocks_apart`).

## Who can listen

A room of `host` is **end-to-end encrypted**: chat and voice can only be read and heard by who has the invite.

* The invite holds a secret of 128 bits that the room is not told. With it, every two people do a Noise handshake (`NNpsk0`, X25519, ChaCha20-Poly1305, BLAKE2s) through the room, and give each other the keys of what they send. Both add fresh keys, so an invite that leaks later does not open what was recorded before.
* The keys are renewed one way when somebody comes, so newcomers cannot read what was said before. When somebody leaves, everybody else draws new ones at random, so who left cannot go on reading or hearing, not even together with whoever runs the room. They still have the invite and can come back, but then you are told. All this counts from when the list shows them gone: a dishonest room can go on showing somebody who has left, and they can still read.
* The room cannot change or repeat what is said, or pass it off as somebody else's. It can hold anything back; a chat message held back shows when a later one of that person arrives.
* The room still learns the names, who sends when, and how much. It also writes the list of who is here: a dishonest one can leave out somebody who has the invite and listens. Your program notices that within a few seconds, and warns you.
* Somebody with the invite who gives the others another name than the room has for them is shown as "member" and a number, and everybody is told.
* **Not private:** a room with `--nearby`, since who finds it that way gets no secret, and one of `serve`, which prints its invite on the computer that is not to listen. For that one, somebody runs `velark-voice private <invite>` on their own computer and sends the new invite to everybody.
* Nothing goes out unencrypted in place of that: who lacks the secret hears none of you, and both sides are told after a few seconds.
* Who has the invite and also runs the room can pose as somebody else in it. To shut somebody out for good, delete `velark-voice.key.secret` beside the key of the room, and send the new invite to the others.
* **No program can keep the people in a call from recording it**, be it with another program or with a phone beside the speakers. Talk to people you trust.

None of this has been checked by anybody independent.

Anyone with an invite, or the address and the key, may enter, and an honest room tells everybody about it.

## How it works

Sound is mono at 24 kHz in frames of 20 ms. In a private room where everybody has 0.8.0 or newer it is packed with [Opus](https://opus-codec.org), by [`opus-pure`](https://crates.io/crates/opus-pure), which needs no C compiler: 64 kbit/s for each voice, or 40 with more than 4 listeners, before headers. Every frame has the same size, so that the size tells nothing of what is said. Otherwise it is IMA ADPCM with 4 bits a sample, 97 kbit/s, which older programs understand. Every voice is mixed with its gaps filled, see above.

How far the sound is from the voice in dB, measured as above but over all of the speech, on 12 synthetic voices (`packing_report`):

| Lost | IMA ADPCM, 97 kbit/s | Opus, 64 kbit/s | Opus, 40 kbit/s |
|---|---|---|---|
| nothing | 1.55 | 1.27 | 2.35 |
| 3 % | 1.71 | 1.55 | 2.56 |
| 10 % | 2.09 | 2.14 | 3.00 |

Nobody has compared them by ear. Opus frames build on each other: if one of the first two of a word is lost for good, the voice is quieter for about 100 ms.

| File | Holds |
|---|---|
| `sound.rs` | Rates, packing and mixing. No device and no network |
| `codec.rs` | Opus |
| `process.rs` | Puts the cleaning together and holds back silence |
| `level.rs` | Even volume, and the limiter |
| `conceal.rs` | Fills gaps, and fades voices in and out |
| `echo.rs`, `drift.rs` | The echo canceller, and two clocks |
| `suppress.rs` | Noise, left over echo, and whether anyone talks |
| `fft.rs` | The Fourier transform that they share |
| `simulation.rs` | Made-up rooms and voices for the tests |
| `device.rs` | The microphone and the speakers, through [cpal](https://github.com/RustAudio/cpal) |
| `chat.rs` | The room and the client |
| `invite.rs` | The one word that invites |
| `reach.rs` | Our own addresses, and which address of a room answers |
| `nearby.rs` | Finding rooms in the local network, and remembered keys |

The tests send tones through a real room over loopback and check who hears what. No test uses a microphone.
