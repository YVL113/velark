//! Talk to each other from two or more computers, in a terminal.
#![forbid(unsafe_code)]

use std::{io::BufRead, net::SocketAddr, path::Path, process::ExitCode, sync::Arc};
use tokio::sync::mpsc::{self, Receiver};
use velark_kit::key_from_text;
use velark_voice::{
    chat::{Failure, News, Tell, Wish, good_name},
    device,
    invite::{self, Invite},
    nearby,
    private::Secret,
    session::{self, Devices, Opening},
};

const HELP: &str = "\
Talk to each other. Echo cancelling and noise suppression are new: if in doubt, wear
headphones.

  velark-voice host <name> [port]        start a room and talk in it. Prints an invite
                                         to send to the others
  velark-voice join <invite> <name>      enter the room of an invite
  velark-voice join <room> <name>        enter a room in your network, by its name or code
  velark-voice find                      list the rooms in your network
  velark-voice join <addr> <key> <name>  enter a room by its address and key
  velark-voice serve [addr] [key-file]   only the room, by default on 0.0.0.0:7000
  velark-voice private <invite>          make an invite of `serve` private: a new one that
                                         keeps the computer with the room from listening
  velark-voice devices                   list microphones and speakers

It uses the usual devices of your computer. To choose others, add a part of their name:
--mic headset --speakers \"line out\"
--raw sends the microphone as it is: no echo cancelling, no noise suppression, and silence
is sent too.

With --internet, host and serve ask your router to forward the port, print a second invite
for friends elsewhere, and remove the forward when you leave. If the router refuses, host
asks public servers (of Google, Cloudflare and Nextcloud) for your address, and prints an
invite with which each friend gets a code to send back to you. Type the code into the room to
let them in.

With --nearby, host and serve answer `find` in the local network, so nobody has to send
anything. EVERYBODY in that network can then see your room and enter it: use it at home, not
in a cafe. Without it, only who has your invite learns of the room.

In the room, a line is chat. /mute turns your microphone off and on, /deaf silences
everybody and your microphone until typed again, /who lists who is there, /quit leaves.
/send <file> offers a file, and /get <number> saves one that is offered, in the folder you
started in. /stop <number> ends either.

The key of the room is kept in the file velark-voice.key of the folder you start it in, so
the others can use the same line again. Whoever has that file can pose as your room.
Whoever has an invite, or knows the address and the key, may enter.

A room of `host` is encrypted from person to person: only who has the invite can listen.
With --nearby, and with `serve`, it is only encrypted up to the computer with the room, which
can hear everything. Nothing keeps a person in the room from recording it.

Over the internet, its router has to forward the UDP port to it, by --internet
or by hand.";

const KEY_FILE: &str = "velark-voice.key";
/// The keys of rooms entered by name.
const KNOWN_FILE: &str = "velark-voice.known";

/// What is typed from now on. Reading blocks, so it gets a thread of its own.
fn typed() -> Receiver<Wish> {
    let (typed, wishes) = mpsc::channel(8);
    std::thread::spawn(move || {
        read_wishes(std::io::stdin().lock(), |wish| {
            typed.blocking_send(wish).is_ok()
        });
    });
    wishes
}

/// Every line is a wish, until `send` says that nobody listens or nothing more comes. Bytes
/// that are no text are replaced: they must not end the call, as the end of the input does.
fn read_wishes(input: impl BufRead, mut send: impl FnMut(Wish) -> bool) {
    for line in input.split(b'\n') {
        let Ok(line) = line else { break };
        if !send(Wish::from(&*String::from_utf8_lossy(&line))) {
            break;
        }
    }
}

/// Takes `--internet` or `--nearby` out of the arguments. They only go with a room of our
/// own.
fn take_flag(args: &mut Vec<String>, flag: &str) -> Result<bool, Failure> {
    let before = args.len();
    args.retain(|a| a != flag);
    let wanted = args.len() < before;
    if wanted && !matches!(args.first().map(String::as_str), Some("host" | "serve")) {
        return Err(format!("{flag} goes with host or serve").into());
    }
    Ok(wanted)
}

fn list(rooms: &[nearby::Room]) {
    if rooms.is_empty() {
        println!("No room answered. Its host has to start with --nearby.");
        return;
    }
    println!("rooms in your network, anybody there can make one up:\n");
    for room in rooms {
        let code = nearby::code(&room.key);
        println!("  {}   code {code}   at {}", room.name, room.addrs[0]);
    }
    println!("\nTo enter one: velark-voice join <room> <your name>");
}

/// Ask before the microphone goes to somebody who only claims to be the host.
fn confirmed() -> Result<bool, Failure> {
    println!(
        "You have not been in this room before, and anybody in your network can use its name.\n\
         Does your host see the same code? Type yes to enter:"
    );
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "yes" | "y"))
}

/// Enter the room of this name or code.
async fn join_nearby(
    wanted: &str,
    name: &str,
    devices: &Devices,
    tell: Tell,
) -> Result<(), Failure> {
    let known_file = Path::new(KNOWN_FILE);
    let known = session::known(known_file)?;
    let rooms = session::find().await?;
    let room = nearby::choose(&rooms, wanted, &known)?;
    println!("* found {}, code {}", room.name, nearby::code(&room.key));
    if !nearby::vouched(room, wanted, &known) && !confirmed()? {
        return Err("not joined".into());
    }
    session::enter_nearby(room, known_file, name, devices, typed(), tell).await
}

fn named(name: &str) -> Result<&str, Failure> {
    let bad = || "a name is 1 to 32 bytes without spaces".into();
    good_name(name).then_some(name).ok_or_else(bad)
}

/// Takes `--mic` and `--speakers` with their values out of the arguments.
fn take_devices(args: &mut Vec<String>) -> Result<Devices, Failure> {
    let raw = args.iter().any(|a| a == "--raw");
    args.retain(|a| a != "--raw");
    let mut take = |option: &str| {
        let Some(at) = args.iter().position(|a| a == option) else {
            return Ok(None);
        };
        let value = args.get(at + 1);
        if value.is_none_or(|v| v.is_empty() || v.starts_with("--")) {
            return Err(format!("{option} needs a part of the name, see `devices`"));
        }
        args.remove(at);
        Ok(Some(args.remove(at)))
    };
    Ok(Devices {
        mic: take("--mic")?,
        speakers: take("--speakers")?,
        raw,
        ..Default::default()
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Not the debug form that returning it would print.
            eprintln!("velark-voice: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Failure> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let devices = take_devices(&mut args)?;
    let internet = take_flag(&mut args, "--internet")?;
    let nearby = take_flag(&mut args, "--nearby")?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let print: Tell = Arc::new(|news| match news {
        News::Heard(_) | News::FileMoves { .. } | News::Health(_) | News::Sound(_) => {}
        News::Microphone(true) => println!("{news}, /mute turns it off"),
        news => println!("{news}"),
    });
    match args[..] {
        ["host", name] | ["host", name, _] => {
            let name = named(name)?;
            let port: u16 = args.get(2).map_or(Ok(7000), |p| p.parse())?;
            let opening = Opening {
                addr: ([0, 0, 0, 0], port).into(),
                key_file: Path::new(KEY_FILE),
                internet,
                nearby: nearby.then_some(Some(name)),
            };
            session::host(opening, name, &devices, typed(), print).await
        }
        ["join", addr, key, name] => {
            let key = key_from_text(key).ok_or("a key is 64 hex digits")?;
            let (addr, name) = (addr.parse()?, named(name)?);
            let invite = Invite {
                addrs: vec![addr],
                key,
                door: None,
                secret: None,
            };
            session::enter(&invite, name, &devices, typed(), print).await
        }
        ["join", invite, name] if invite::looks_like_one(invite) => {
            let invite = Invite::from_text(invite)?;
            session::enter(&invite, named(name)?, &devices, typed(), print).await
        }
        ["join", addr, _] if addr.parse::<SocketAddr>().is_ok() => {
            Err("an address needs the key of its room too. Paste the whole invite instead".into())
        }
        ["join", room, name] => join_nearby(room, named(name)?, &devices, print).await,
        ["find"] => {
            list(&session::find().await?);
            Ok(())
        }
        ["serve"] | ["serve", _] | ["serve", _, _] => {
            let opening = Opening {
                addr: args.get(1).copied().unwrap_or("0.0.0.0:7000").parse()?,
                key_file: Path::new(args.get(2).copied().unwrap_or(KEY_FILE)),
                internet,
                nearby: nearby.then_some(None),
            };
            session::run(opening, print).await
        }
        ["private", invite] => {
            let mut invite = Invite::from_text(invite)?;
            invite.secret = Some(Secret::new().ok_or("the system gives no random numbers")?);
            println!(
                "Everybody joins with this one, each with their own name at the end:\n\n  \
                 velark-voice join {} <name>\n\nWho uses the old one hears none of you.",
                invite.to_text()
            );
            Ok(())
        }
        ["devices"] => {
            let [microphones, speakers] = device::names();
            println!("microphones, the usual one first:");
            microphones.iter().for_each(|name| println!("  {name}"));
            println!("speakers, the usual one first:");
            speakers.iter().for_each(|name| println!("  {name}"));
            Ok(())
        }
        _ => {
            println!("{HELP}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_can_be_named_anywhere() {
        let args = |line: &str| line.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let mut line = args("--mic usb host ann --speakers hdmi 7001");
        let devices = take_devices(&mut line).unwrap();
        assert_eq!(devices.mic.as_deref(), Some("usb"));
        assert_eq!(devices.speakers.as_deref(), Some("hdmi"));
        assert_eq!(line, ["host", "ann", "7001"]);
        assert!(!devices.raw);
        assert!(take_devices(&mut args("host ann --raw")).unwrap().raw);
        for wrong in [
            "host ann --mic",
            "host ann --mic --speakers usb",
            "host ann --mic ",
        ] {
            assert!(take_devices(&mut args(wrong)).is_err(), "{wrong}");
        }
    }

    #[test]
    fn pasted_bytes_that_are_no_text_do_not_end_the_call() {
        let mut wishes = vec![];
        read_wishes(&b"hi\r\nsm\xf6rg\n/mute\n"[..], |wish| {
            wishes.push(wish);
            true
        });
        let said = |text: &str| Wish::Say(text.into());
        assert_eq!(wishes, [said("hi"), said("sm\u{fffd}rg"), Wish::Mute]);
    }

    #[test]
    fn some_options_are_only_for_a_room_of_our_own() {
        let args = |line: &str| line.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let mut line = args("host ann --internet 7001");
        assert!(take_flag(&mut line, "--internet").unwrap());
        assert_eq!(line, ["host", "ann", "7001"]);
        assert!(!take_flag(&mut args("serve"), "--internet").unwrap());
        assert!(take_flag(&mut args("join a b c --internet"), "--internet").is_err());
        assert!(take_flag(&mut args("find --nearby"), "--nearby").is_err());
    }
}
