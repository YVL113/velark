//! An invite: one word that holds where a room is and its key, to paste into a chat.
use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};
use velark_kit::PublicKey;

use crate::private::Secret;

/// What every invite starts with, to tell it from a name.
const PREFIX: &str = "vlk";
const VERSION: u8 = 1;
/// With a door, which older programs could not use.
const WITH_DOOR: u8 = 2;
/// With a secret, and perhaps a door. Older programs would talk past the others.
const PRIVATE: u8 = 3;
/// What the code of a friend at the door starts with.
const KNOCK: &str = "knock";
/// The most addresses an invite holds.
pub const MOST: usize = 4;
/// Lowercase and digits only, so that no chat program makes links, emoji or italics of it and
/// a phone that writes a capital does no harm. No i, l, o or u, which are read wrongly.
const DIGITS: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
/// The most digits read, well over the longest invite of this version.
const LONGEST: usize = 256;

#[derive(Debug, PartialEq)]
pub struct Invite {
    /// Where the room may be, the likeliest first. Never more than `MOST`.
    pub addrs: Vec<SocketAddr>,
    pub key: PublicKey,
    /// Where the door of the room is, if friends elsewhere have to be let in one by one.
    pub door: Option<SocketAddr>,
    /// What the people in a private room share, and the room itself does not know.
    pub secret: Option<Secret>,
}

#[derive(Debug, PartialEq)]
pub enum Broken {
    /// Cut short, or something was changed.
    Damaged,
    /// Whole, but of a version we do not know.
    Newer,
}
impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Damaged => {
                "this invite is not complete or was mistyped. Copy the whole of it again"
            }
            Self::Newer => "this invite is from a newer velark-voice. Install that one here",
        })
    }
}
impl std::error::Error for Broken {}

/// Whether this is meant as an invite. Names have 32 bytes at most, invites are longer.
pub fn looks_like_one(text: &str) -> bool {
    let start: String = text
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(PREFIX.len())
        .collect();
    text.len() > 32 && start.eq_ignore_ascii_case(PREFIX)
}

impl Invite {
    /// Addresses past the first `MOST` are left out.
    pub fn to_text(&self) -> String {
        let addrs = &self.addrs[..self.addrs.len().min(MOST)];
        let mut bytes = match (&self.secret, &self.door) {
            (Some(_), door) => vec![PRIVATE, u8::from(door.is_some())],
            (None, Some(_)) => vec![WITH_DOOR],
            (None, None) => vec![VERSION],
        };
        bytes.push(addrs.len() as u8);
        for addr in addrs.iter().chain(&self.door) {
            write(&mut bytes, addr);
        }
        bytes.extend(self.key);
        bytes.extend(self.secret.iter().flat_map(|secret| secret.0));
        bytes.extend(crc32(&bytes).to_be_bytes());
        format!("{PREFIX}{}", base32(&bytes))
    }

    /// Spaces, line breaks and punctuation that came along with it are ignored.
    pub fn from_text(text: &str) -> Result<Self, Broken> {
        let text: String = text
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(PREFIX.len() + LONGEST + 1)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let digits = text.strip_prefix(PREFIX).ok_or(Broken::Damaged)?;
        if digits.len() > LONGEST {
            return Err(Broken::Damaged);
        }
        let bytes = unbase32(digits).ok_or(Broken::Damaged)?;
        let (body, sum) = bytes.split_last_chunk::<4>().ok_or(Broken::Damaged)?;
        if crc32(body) != u32::from_be_bytes(*sum) {
            return Err(Broken::Damaged);
        }
        // Only now: a mistyped version is damage, not a newer program.
        match body.split_first() {
            Some((&VERSION, rest)) => Self::read(rest, false, false).ok_or(Broken::Damaged),
            Some((&WITH_DOOR, rest)) => Self::read(rest, true, false).ok_or(Broken::Damaged),
            Some((&PRIVATE, [door @ (0 | 1), rest @ ..])) => {
                Self::read(rest, *door == 1, true).ok_or(Broken::Damaged)
            }
            Some(_) => Err(Broken::Newer),
            None => Err(Broken::Damaged),
        }
    }

    fn read(mut rest: &[u8], has_door: bool, is_private: bool) -> Option<Self> {
        let count = usize::from(take::<1>(&mut rest)?[0]);
        if !(1..=MOST).contains(&count) {
            return None;
        }
        let mut addrs = Vec::with_capacity(count);
        for _ in 0..count {
            addrs.push(read(&mut rest)?);
        }
        let door = match has_door {
            true => Some(read(&mut rest)?),
            false => None,
        };
        let key = take::<32>(&mut rest)?;
        let secret = match is_private {
            true => Some(Secret(take::<16>(&mut rest)?)),
            false => None,
        };
        rest.is_empty().then_some(Self {
            addrs,
            key,
            door,
            secret,
        })
    }
}

/// A friend's own address, as a word for the host of the room to paste.
pub fn code(at: SocketAddr) -> String {
    let mut bytes = vec![VERSION];
    write(&mut bytes, &at);
    bytes.extend(crc32(&bytes).to_be_bytes());
    format!("{KNOCK}{}", base32(&bytes))
}

/// The address in the first such code in a text.
pub fn read_code(text: &str) -> Option<SocketAddr> {
    text.split_whitespace().find_map(|word| {
        let word: String = word
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(LONGEST)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let bytes = unbase32(word.strip_prefix(KNOCK)?)?;
        let (body, sum) = bytes.split_last_chunk::<4>()?;
        let mut rest = body.strip_prefix(&[VERSION])?;
        let at = read(&mut rest)?;
        (crc32(body) == u32::from_be_bytes(*sum) && rest.is_empty()).then_some(at)
    })
}

fn write(bytes: &mut Vec<u8>, addr: &SocketAddr) {
    match addr.ip() {
        IpAddr::V4(ip) => {
            bytes.push(4);
            bytes.extend(ip.octets());
        }
        IpAddr::V6(ip) => {
            bytes.push(6);
            bytes.extend(ip.octets());
        }
    }
    bytes.extend(addr.port().to_be_bytes());
}

fn read(rest: &mut &[u8]) -> Option<SocketAddr> {
    let ip: IpAddr = match take::<1>(rest)?[0] {
        4 => Ipv4Addr::from(take::<4>(rest)?).into(),
        6 => Ipv6Addr::from(take::<16>(rest)?).into(),
        _ => return None,
    };
    let port = u16::from_be_bytes(take::<2>(rest)?);
    let broadcast = matches!(ip, IpAddr::V4(ip) if ip.is_broadcast());
    let nowhere = port == 0 || ip.is_unspecified() || ip.is_multicast() || broadcast;
    (!nowhere).then_some(SocketAddr::new(ip, port))
}

fn take<const N: usize>(from: &mut &[u8]) -> Option<[u8; N]> {
    let (first, rest) = from.split_first_chunk::<N>()?;
    *from = rest;
    Some(*first)
}

fn base32(bytes: &[u8]) -> String {
    let (mut text, mut bits, mut have) = (String::new(), 0u32, 0);
    for &byte in bytes {
        bits = bits << 8 | u32::from(byte);
        have += 8;
        while have >= 5 {
            have -= 5;
            text.push(char::from(DIGITS[(bits >> have) as usize & 31]));
        }
    }
    if have > 0 {
        text.push(char::from(DIGITS[(bits << (5 - have)) as usize & 31]));
    }
    text
}

/// Takes `i` and `l` for 1 and `o` for 0, as who types it may.
fn unbase32(text: &str) -> Option<Vec<u8>> {
    let (mut bytes, mut bits, mut have) = (Vec::new(), 0u32, 0);
    for c in text.bytes() {
        let c = match c {
            b'i' | b'l' => b'1',
            b'o' => b'0',
            c => c,
        };
        let digit = DIGITS.iter().position(|&d| d == c)?;
        bits = (bits << 5 | digit as u32) & 0xfff;
        have += 5;
        if have >= 8 {
            have -= 8;
            bytes.push((bits >> have) as u8);
        }
    }
    // What is left over only fills up the last digit, and is zero.
    (have < 5 && bits & ((1 << have) - 1) == 0).then_some(bytes)
}

/// The usual CRC-32. It finds every mistyped digit and two that changed places. It guards
/// against slips, not against somebody who makes up an invite.
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte), |crc, _| {
            crc >> 1 ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invite(addrs: &[&str]) -> Invite {
        Invite {
            addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
            key: std::array::from_fn(|i| (i * 7 + 3) as u8),
            door: None,
            secret: None,
        }
    }

    #[test]
    fn an_invite_brings_the_room_back() {
        for addrs in [
            &["192.168.1.20:7000"][..],
            &["192.168.1.20:7000", "203.0.113.9:51000"],
            &[
                "[::1]:1",
                "10.0.0.1:65535",
                "[2001:db8::7]:7000",
                "127.0.0.1:2",
            ],
        ] {
            let sent = invite(addrs);
            let text = sent.to_text();
            assert!(
                text.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            );
            assert!(looks_like_one(&text), "{text}");
            assert_eq!(Invite::from_text(&text), Ok(sent));
        }
        assert_eq!(invite(&["192.168.1.20:7000"]).to_text().len(), 75);
        assert!(!looks_like_one("vlkvlkvlk"));
    }

    #[test]
    fn what_a_chat_does_to_it_does_no_harm() {
        let sent = invite(&["192.168.1.20:7000"]);
        let text = sent.to_text();
        let (a, b) = text.split_at(30);
        for mangled in [
            text.to_uppercase(),
            format!(" `{a}\n{b}`. "),
            format!("<{a}\u{200b}{b}>"),
        ] {
            assert!(looks_like_one(&mangled), "{mangled}");
            assert_eq!(Invite::from_text(&mangled).as_ref(), Ok(&sent), "{mangled}");
        }
    }

    #[test]
    fn a_cut_or_mistyped_invite_is_told_as_such() {
        let text = invite(&["192.168.1.20:7000", "203.0.113.9:51000"]).to_text();
        for end in 0..text.len() {
            assert_eq!(
                Invite::from_text(&text[..end]),
                Err(Broken::Damaged),
                "{end}"
            );
        }
        for at in PREFIX.len()..text.len() {
            for &other in DIGITS {
                let mut wrong = text.clone().into_bytes();
                if wrong[at] == other {
                    continue;
                }
                wrong[at] = other;
                let wrong = String::from_utf8(wrong).unwrap();
                assert_eq!(Invite::from_text(&wrong), Err(Broken::Damaged), "{wrong}");
            }
            let mut swapped = text.clone().into_bytes();
            if at + 1 < text.len() && swapped[at] != swapped[at + 1] {
                swapped.swap(at, at + 1);
                let swapped = String::from_utf8(swapped).unwrap();
                assert_eq!(Invite::from_text(&swapped), Err(Broken::Damaged));
            }
        }
        for more in ["0", "abcdefgh", &"z".repeat(5000)] {
            let longer = format!("{text}{more}");
            assert_eq!(Invite::from_text(&longer), Err(Broken::Damaged));
        }
    }

    #[test]
    fn an_invite_with_a_door_and_the_code_of_a_friend_come_back() {
        let sent = Invite {
            door: Some("203.0.113.9:7001".parse().unwrap()),
            secret: None,
            ..invite(&["192.168.1.20:7000"])
        };
        assert_eq!(Invite::from_text(&sent.to_text()), Ok(sent));
        // The longest there is, and one without a door.
        let long = ["[2001:db8::7]:7000"; MOST];
        for door in [None, Some("[2001:db8::8]:7001".parse().unwrap())] {
            let sent = Invite {
                door,
                secret: Some(Secret([3; 16])),
                ..invite(&long)
            };
            let text = sent.to_text();
            assert_eq!(Invite::from_text(&text), Ok(sent));
            for end in 0..text.len() {
                assert_eq!(Invite::from_text(&text[..end]), Err(Broken::Damaged));
            }
        }

        for at in ["203.0.113.9:51000", "[2001:db8::7]:7000"] {
            let at: SocketAddr = at.parse().unwrap();
            let text = code(at);
            assert!(!looks_like_one(&text));
            assert_eq!(read_code(&text), Some(at));
            let message = format!("here you go: `{}`, thanks", text.to_uppercase());
            assert_eq!(read_code(&message), Some(at));
            for end in 0..text.len() {
                assert_eq!(read_code(&text[..end]), None, "{end}");
            }
            for i in KNOCK.len()..text.len() {
                let mut wrong = text.clone().into_bytes();
                wrong[i] = if wrong[i] == b'7' { b'8' } else { b'7' };
                assert_eq!(read_code(&String::from_utf8(wrong).unwrap()), None, "{i}");
            }
        }
        for other in ["", "knock", "knock knock, who is there", "knocking"] {
            assert_eq!(read_code(other), None);
        }
    }

    /// A whole invite around these bytes, with a right checksum.
    fn sealed(mut bytes: Vec<u8>) -> Result<Invite, Broken> {
        bytes.extend(crc32(&bytes).to_be_bytes());
        Invite::from_text(&format!("{PREFIX}{}", base32(&bytes)))
    }

    #[test]
    fn a_newer_or_made_up_invite_is_refused() {
        // Known value of CRC-32.
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(sealed(vec![4, 9, 9]), Err(Broken::Newer));
        let one = |kind: u8, ip: [u8; 4], port: u16| {
            let mut bytes = vec![VERSION, 1, kind];
            bytes.extend(ip);
            bytes.extend(port.to_be_bytes());
            bytes.extend([5; 32]);
            bytes
        };
        assert!(sealed(one(4, [10, 0, 0, 1], 7000)).is_ok());
        for bytes in [
            one(5, [10, 0, 0, 1], 7000),
            one(4, [10, 0, 0, 1], 0),
            one(4, [0, 0, 0, 0], 7000),
            one(4, [224, 0, 0, 1], 7000),
            one(4, [255; 4], 7000),
            vec![VERSION, 0],
            vec![VERSION, 200],
            // Without the door that it promises.
            [vec![WITH_DOOR], one(4, [10, 0, 0, 1], 7000).split_off(1)].concat(),
            [one(4, [10, 0, 0, 1], 7000), vec![0]].concat(),
            vec![],
        ] {
            assert_eq!(sealed(bytes.clone()), Err(Broken::Damaged), "{bytes:?}");
        }
    }
}
