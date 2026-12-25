//! Encryption from person to person. The room passes on what it cannot read.
//!
//! The invite holds a secret that the room is not told. Every two people do a Noise handshake
//! (`NNpsk0`) over the room with it: only who has the secret can take part, and since both add
//! fresh keys, the secret alone does not open what was recorded. In it they give each other
//! the keys of what they send. Those are renewed one way when somebody comes, so newcomers
//! cannot read what was said before them. When somebody leaves, the others draw new ones, and
//! hand them over in what is left of the handshake: who left cannot read what follows, not
//! even together with the room.
//!
//! Files go the same way, with keys that follow from those of the chat.
//!
//! What the room still learns: the names, who sends when, and how much, also of files and to
//! whom. What it can still do:
//! hold things back. Who has the invite can pose as somebody else who has it, if they are also
//! the room.
use ring::{
    aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey},
    hkdf::{HKDF_SHA256, Prk, Salt},
    rand::{SecureRandom, SystemRandom},
};
use snow::{Builder, HandshakeState, TransportState};
use std::{
    collections::BTreeMap,
    fmt,
    time::{Duration, Instant},
};
use velark_kit::PublicKey;
use zeroize::Zeroizing;

const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const LABEL: &[u8] = b"velark-voice private 1";
/// No text starts with this byte, so it tells our messages from those of a room that is not
/// private.
const MARK: u8 = 0xff;
/// What follows it: the three messages of a handshake, and what somebody said.
const HELLO: u8 = 1;
const ANSWER: u8 = 2;
const KEYS: u8 = 3;
const SAID: u8 = 4;
/// New keys, sealed for each of those who are still here.
const FRESH: u8 = 5;
/// About files, for one member or for all. The room passes it on to whom it is for only.
const FILE: u8 = 6;
/// Asks the room whether it does, since older ones give everything to everybody.
const ASK: u8 = 7;
const CAN: u8 = 8;
/// That we understand `codec`, for one member or for all. Older programs ignore it. It is not
/// sealed: a room that lies about it makes us send what somebody cannot play, and it could as
/// well pass nothing on.
const HEARS: u8 = 9;
/// Instead of a member, since this is the number of the room itself.
pub(crate) const ALL: u32 = 0;
/// Epoch and count before what is sealed, and the tag behind it.
const HEAD: usize = 8;
const TAG: usize = 16;
/// How much longer a frame of voice gets.
pub const EXTRA: usize = HEAD + TAG;
/// The most people who may have come since we last heard somebody. Each costs a hash, also if
/// the room makes the number up.
const MOST_STEPS: u32 = 4096;
/// Key, epoch and count of a chain.
const CHAIN: usize = 32 + HEAD;
/// New keys for one person.
const RENEWAL: usize = 2 * CHAIN + TAG;
/// How long voice with the keys of before is still taken, since it waits to be played.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// What only the people of a room know. 128 bits, as strong as the key exchange.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Secret(pub(crate) [u8; 16]);
impl Secret {
    pub fn new() -> Option<Self> {
        let mut secret = [0; 16];
        SystemRandom::new().fill(&mut secret).ok()?;
        Some(Self(secret))
    }
    /// The same for the same key, which nobody else may know.
    pub(crate) fn from_key(key: &[u8; 32]) -> Self {
        let mut secret = [0; 16];
        secret.copy_from_slice(&derive(key, b"velark-voice secret of a room")[..16]);
        Self(secret)
    }
}
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret")
    }
}

type Key = Zeroizing<[u8; 32]>;

fn expand(prk: &Prk, info: &[u8]) -> Key {
    let mut key = Key::default();
    let done = prk
        .expand(&[info], HKDF_SHA256)
        .and_then(|okm| okm.fill(&mut *key));
    done.expect("32 bytes are not too long for HKDF");
    key
}
fn derive(key: &[u8; 32], info: &[u8]) -> Key {
    expand(&Prk::new_less_safe(HKDF_SHA256, key), info)
}

/// The keys of what one person sends, one after the other.
struct Chain {
    root: Key,
    seal: LessSafeKey,
    epoch: u32,
    /// Of the next one. Never twice with the same key.
    count: u32,
    /// The roots after this one, as far as anything has claimed to be ahead.
    ahead: Vec<Key>,
}
impl Chain {
    fn new(root: Key, epoch: u32, count: u32) -> Self {
        let seal = UnboundKey::new(&CHACHA20_POLY1305, &*derive(&root, b"seal"));
        Self {
            seal: LessSafeKey::new(seal.expect("the key has 32 bytes")),
            root,
            epoch,
            count,
            ahead: vec![],
        }
    }
    /// The key `steps` later. There is no way back from it. Each step is computed once: who
    /// forges a number far ahead, again and again, would otherwise cost us thousands of hashes
    /// every time.
    fn later(&mut self, steps: u32) -> Self {
        let steps_wanted = steps as usize;
        // All at once: growing would leave copies of keys behind.
        self.ahead
            .reserve_exact(steps_wanted.saturating_sub(self.ahead.len()));
        while self.ahead.len() < steps_wanted {
            let root = derive(self.ahead.last().unwrap_or(&self.root), b"next");
            self.ahead.push(root);
        }
        let root = match steps_wanted.checked_sub(1) {
            Some(last) => self.ahead[last].clone(),
            None => self.root.clone(),
        };
        Self::new(root, self.epoch.wrapping_add(steps), self.count)
    }
    /// The keys for what is about files while this one lasts.
    fn files(&self) -> Self {
        Self::new(derive(&self.root, b"files"), self.epoch, 0)
    }
    fn write(&self, to: &mut Vec<u8>) {
        to.extend(*self.root);
        to.extend(self.epoch.to_be_bytes());
        to.extend(self.count.to_be_bytes());
    }
    fn read(from: &[u8; CHAIN]) -> Self {
        let mut root = Key::default();
        root.copy_from_slice(&from[..32]);
        let [epoch, count] = head(from[32..].first_chunk().expect("8 bytes are left"));
        Self::new(root, epoch, count)
    }

    fn nonce(count: u32) -> Nonce {
        let mut nonce = [0; 12];
        nonce[..4].copy_from_slice(&count.to_be_bytes());
        Nonce::assume_unique_for_key(nonce)
    }
    /// Adds the head and the sealed body. Nothing once all counts are used. `about` is not sent,
    /// but has to be the same where it is opened.
    fn seal(&mut self, to: &mut Vec<u8>, body: &[u8], about: &[u8]) -> Option<()> {
        let count = self.count;
        self.count = count.checked_add(1)?;
        to.extend(self.epoch.to_be_bytes());
        to.extend(count.to_be_bytes());
        let start = to.len();
        to.extend(body);
        let sealed = &mut to[start..];
        let tag = self
            .seal
            .seal_in_place_separate_tag(Self::nonce(count), Aad::from(about), sealed)
            .ok()?;
        to.extend(tag.as_ref());
        Some(())
    }
    /// The body and how many before it never came. Nothing if it is not genuine, or old.
    fn open(&mut self, data: &[u8], about: &[u8]) -> Option<(Vec<u8>, u32)> {
        let (first, sealed) = data.split_first_chunk::<HEAD>()?;
        let [epoch, count] = head(first);
        let missed = count.checked_sub(self.count)?;
        let steps = epoch.checked_sub(self.epoch)?;
        if steps > MOST_STEPS {
            return None;
        }
        let later = (steps > 0).then(|| self.later(steps));
        let seal = later.as_ref().map_or(&self.seal, |chain| &chain.seal);
        let mut body = sealed.to_vec();
        let opened = seal.open_in_place(Self::nonce(count), Aad::from(about), &mut body);
        let length = opened.ok()?.len();
        body.truncate(length);
        // Only now is it known to be genuine.
        if let Some(later) = later {
            *self = later;
        }
        self.count = count.checked_add(1)?;
        Some((body, missed))
    }
}

fn head(bytes: &[u8; HEAD]) -> [u32; 2] {
    let (epoch, count) = bytes.split_at(4);
    [epoch, count].map(|n| u32::from_be_bytes(n.try_into().expect("half of 8 bytes")))
}

/// What somebody sends: chat and voice, which overtake each other.
struct Chains {
    chat: Chain,
    voice: Chain,
    /// About files. It follows from `chat`, and is made when it is needed.
    files: Option<Chain>,
}
impl Chains {
    fn new() -> Option<Self> {
        Some(Self {
            chat: Self::random(0, 0)?,
            voice: Self::random(0, 0)?,
            files: None,
        })
    }
    fn random(epoch: u32, count: u32) -> Option<Chain> {
        let mut root = Key::default();
        SystemRandom::new().fill(&mut *root).ok()?;
        Some(Chain::new(root, epoch, count))
    }
    /// Keys that do not follow from those of before. The counts go on, so that it still shows
    /// if something is held back. Without random numbers nothing can be sealed any more.
    fn renew(&mut self) {
        for chain in [&mut self.chat, &mut self.voice] {
            match Self::random(chain.epoch.wrapping_add(1), chain.count) {
                Some(new) => *chain = new,
                None => chain.count = u32::MAX,
            }
        }
    }
    fn read(bytes: &[u8]) -> Option<(Self, &[u8])> {
        let (chat, rest) = bytes.split_first_chunk::<CHAIN>()?;
        let (voice, rest) = rest.split_first_chunk::<CHAIN>()?;
        let chains = Self {
            chat: Chain::read(chat),
            voice: Chain::read(voice),
            files: None,
        };
        Some((chains, rest))
    }
    fn seal_file(&mut self, to: &mut Vec<u8>, body: &[u8], about: &[u8]) -> Option<()> {
        // No new keys could be drawn after somebody left: see `renew`.
        if self.chat.count == u32::MAX {
            return None;
        }
        let files = match self.files.take() {
            Some(files) if files.epoch == self.chat.epoch => files,
            _ => self.chat.files(),
        };
        self.files.insert(files).seal(to, body, about)
    }
    fn open_file(&mut self, data: &[u8], about: &[u8]) -> Option<Vec<u8>> {
        let [epoch, _] = head(data.first_chunk()?);
        if let Some(files) = self.files.as_mut().filter(|files| files.epoch >= epoch) {
            // It cannot be older: that would only open with keys that are gone.
            let same = files.epoch == epoch;
            return same.then(|| files.open(data, about))?.map(|(body, _)| body);
        }
        let steps = epoch.checked_sub(self.chat.epoch)?;
        if steps > MOST_STEPS {
            return None;
        }
        let mut files = self.chat.later(steps).files();
        let (body, _) = files.open(data, about)?;
        self.files = Some(files);
        Some(body)
    }
    fn next(&mut self) {
        self.chat = self.chat.later(1);
        self.voice = self.voice.later(1);
    }
    /// With the name they belong to.
    fn write(&self, name: &str) -> Zeroizing<Vec<u8>> {
        // Not to grow, which would leave copies of the keys behind.
        let mut bytes = Zeroizing::new(Vec::with_capacity(2 * CHAIN + name.len()));
        self.chat.write(&mut bytes);
        self.voice.write(&mut bytes);
        bytes.extend(name.as_bytes());
        bytes
    }
}

/// Somebody whose keys we have.
struct Friend {
    name: String,
    chains: Chains,
    /// The voice of before the last new keys, and until when it is taken.
    before: Option<(Chain, Instant)>,
    /// For new keys, both ways.
    noise: Box<TransportState>,
}
impl Friend {
    fn new((name, chains): (String, Chains), noise: Box<TransportState>) -> Self {
        Self {
            name,
            chains,
            before: None,
            noise,
        }
    }
    fn renew(&mut self, sealed: &[u8]) -> Option<()> {
        let mut keys = Zeroizing::new(vec![0; sealed.len()]);
        let n = self.noise.read_message(sealed, &mut keys).ok()?;
        let (mut new, _) = Chains::read(&keys[..n])?;
        // What was held back before the new keys shows with the next message.
        new.chat.count = new.chat.count.min(self.chains.chat.count);
        let old = std::mem::replace(&mut self.chains, new);
        self.before = Some((old.voice, Instant::now() + LAST_WORDS));
        Some(())
    }
    fn hear(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        if let Some((body, _)) = self.chains.voice.open(frame, &[]) {
            self.before = None;
            return Some(body);
        }
        let (old, until) = self.before.as_mut()?;
        if *until < Instant::now() {
            self.before = None;
            return None;
        }
        old.open(frame, &[]).map(|(body, _)| body)
    }
}

/// The keys of somebody and the name that belongs to them.
fn introduction(bytes: &[u8]) -> Option<(String, Chains)> {
    let (chains, name) = Chains::read(bytes)?;
    let name = String::from_utf8(name.to_vec()).ok()?;
    crate::chat::good_name(&name).then_some((name, chains))
}

enum Peer {
    /// They have to begin.
    Awaited,
    /// We have begun.
    Greeted(Box<HandshakeState>),
    /// They have our keys, if they are who sent the hello, and we wait for theirs.
    Answered(Box<TransportState>),
    Met(Box<Friend>),
}

/// What a message was.
#[derive(Debug, PartialEq)]
pub enum Got {
    /// To be sent to the room in return, if there is something. Nothing for the user.
    Handshake(Option<Vec<u8>>),
    Said {
        name: String,
        body: Vec<u8>,
        /// How many messages of theirs before this one were held back.
        missed: u32,
    },
    /// About files, for us.
    File(Vec<u8>),
    /// They understand `codec`, and maybe want to know whether we do.
    Hears { asks: bool },
    /// Not genuine, or of somebody without the secret.
    Refused,
}

/// Our end of a private room, from entering it to leaving it.
pub struct Private {
    psk: Key,
    room: PublicKey,
    name: String,
    me: u32,
    ours: Chains,
    peers: BTreeMap<u32, Peer>,
}
impl Private {
    /// `me` is our number in the room. Nothing if the system gives no random numbers.
    pub fn new(secret: Secret, room: PublicKey, name: &str, me: u32) -> Option<Self> {
        Some(Self {
            psk: expand(&Salt::new(HKDF_SHA256, &room).extract(&secret.0), LABEL),
            room,
            name: name.into(),
            me,
            ours: Chains::new()?,
            peers: BTreeMap::new(),
        })
    }

    fn noise(&self, from: u32, to: u32) -> Option<HandshakeState> {
        // Bound to the room and to who speaks to whom, so that it cannot be used elsewhere.
        let mut about = LABEL.to_vec();
        about.extend(self.room);
        about.extend(from.to_be_bytes());
        about.extend(to.to_be_bytes());
        let builder = Builder::new(PATTERN.parse().ok()?)
            .prologue(&about)
            .ok()?
            .psk(0, &self.psk)
            .ok()?;
        if from == self.me {
            builder.build_initiator().ok()
        } else {
            builder.build_responder().ok()
        }
    }

    /// Somebody is in the room. Returns what to send. The one with the lower number begins.
    pub fn joined(&mut self, member: u32) -> Option<Vec<u8>> {
        if member == self.me || self.peers.contains_key(&member) {
            return None;
        }
        if member < self.me {
            self.peers.insert(member, Peer::Awaited);
            return None;
        }
        let mut noise = self.noise(self.me, member)?;
        let mut out = vec![0; 96];
        let n = noise.write_message(&[], &mut out).ok()?;
        self.peers.insert(member, Peer::Greeted(Box::new(noise)));
        Some(message(HELLO, member, &out[..n]))
    }

    /// Somebody is gone. Returns what to send: if they had our keys, new ones for the others.
    pub fn left(&mut self, member: u32) -> Option<Vec<u8>> {
        let had_keys = self.has_ours(member);
        self.peers.remove(&member);
        if !had_keys {
            return None;
        }
        self.ours.renew();
        let ours = self.ours.write("");
        let mut out = vec![MARK, FRESH];
        for (member, peer) in &mut self.peers {
            let noise = match peer {
                Peer::Answered(noise) => noise,
                Peer::Met(friend) => &mut friend.noise,
                // They get them with ours.
                Peer::Awaited | Peer::Greeted(_) => continue,
            };
            let mut sealed = [0; RENEWAL];
            // Who cannot be given them does not hear us, which is on the safe side.
            if noise.write_message(&ours, &mut sealed).is_ok() {
                out.extend(member.to_be_bytes());
                out.extend(sealed);
            }
        }
        (out.len() > 2).then_some(out)
    }

    /// Whether this member was given our keys, and so can read and hear us.
    pub fn has_ours(&self, member: u32) -> bool {
        matches!(
            self.peers.get(&member),
            Some(Peer::Answered(_) | Peer::Met(_))
        )
    }
    /// Everybody who was given our keys.
    pub fn holders(&self) -> impl Iterator<Item = u32> {
        self.peers.keys().copied().filter(|m| self.has_ours(*m))
    }

    /// Who is here without having shown that they have the secret.
    pub fn strangers(&self) -> impl Iterator<Item = u32> {
        let unmet = |peer: &Peer| !matches!(peer, Peer::Met(_));
        self.peers
            .iter()
            .filter(move |(_, peer)| unmet(peer))
            .map(|(member, _)| *member)
    }

    /// Who was given our keys, and so can hear us.
    pub fn listeners(&self) -> impl Iterator<Item = u32> {
        self.peers.keys().copied().filter(|m| self.has_ours(*m))
    }

    /// The name that belongs to the keys of this member.
    pub fn name(&self, member: u32) -> Option<&str> {
        match self.peers.get(&member)? {
            Peer::Met(friend) => Some(&friend.name),
            _ => None,
        }
    }

    pub fn receive(&mut self, from: u32, body: &[u8]) -> Got {
        let Some((&[MARK, kind], rest)) = body.split_first_chunk::<2>() else {
            return Got::Refused;
        };
        if kind == SAID {
            return self.said(from, rest).unwrap_or(Got::Refused);
        }
        if kind == FRESH {
            let step = self.take_fresh(from, rest);
            return step.map_or(Got::Refused, |()| Got::Handshake(None));
        }
        let Some((to, rest)) = rest.split_first_chunk::<4>() else {
            return Got::Refused;
        };
        // Everybody gets all of them.
        let all = matches!(kind, FILE | HEARS) && u32::from_be_bytes(*to) == ALL;
        if u32::from_be_bytes(*to) != self.me && !all {
            return Got::Handshake(None);
        }
        if kind == HEARS {
            return Got::Hears { asks: all };
        }
        if kind == FILE {
            let Some(Peer::Met(friend)) = self.peers.get_mut(&from) else {
                return Got::Refused;
            };
            let body = friend.chains.open_file(rest, to);
            return body.map_or(Got::Refused, Got::File);
        }
        let step = match kind {
            HELLO => self.answer(from, rest).map(Some),
            ANSWER => self.give_keys(from, rest).map(Some),
            KEYS => self.take_keys(from, rest).map(|()| None),
            _ => None,
        };
        step.map_or(Got::Refused, Got::Handshake)
    }

    fn said(&mut self, from: u32, sealed: &[u8]) -> Option<Got> {
        let Some(Peer::Met(friend)) = self.peers.get_mut(&from) else {
            return None;
        };
        let (body, missed) = friend.chains.chat.open(sealed, &[])?;
        Some(Got::Said {
            name: friend.name.clone(),
            body,
            missed,
        })
    }

    fn answer(&mut self, from: u32, hello: &[u8]) -> Option<Vec<u8>> {
        // Once for each member, so that an old hello undoes nothing. And only for who is here:
        // the room can pass on what somebody said after it told that they left, and who left
        // is given no keys.
        if from >= self.me || !matches!(self.peers.get(&from), Some(Peer::Awaited)) {
            return None;
        }
        let mut noise = self.noise(from, self.me)?;
        noise.read_message(hello, &mut []).ok()?;
        self.ours.next();
        let ours = self.ours.write(&self.name);
        let mut out = vec![0; ours.len() + 96];
        let n = noise.write_message(&ours, &mut out).ok()?;
        let noise = Box::new(noise.into_transport_mode().ok()?);
        self.peers.insert(from, Peer::Answered(noise));
        Some(message(ANSWER, from, &out[..n]))
    }

    fn give_keys(&mut self, from: u32, answer: &[u8]) -> Option<Vec<u8>> {
        let Some(Peer::Greeted(noise)) = self.peers.get_mut(&from) else {
            return None;
        };
        let mut theirs = Zeroizing::new(vec![0; answer.len()]);
        // It stays as it was if this is not genuine, and the genuine one may follow.
        let n = noise.read_message(answer, &mut theirs).ok()?;
        let theirs = introduction(&theirs[..n])?;
        let Some(Peer::Greeted(noise)) = self.peers.remove(&from) else {
            return None;
        };
        self.ours.next();
        let ours = self.ours.write(&self.name);
        let mut out = vec![0; ours.len() + TAG];
        let mut noise = Box::new(noise.into_transport_mode().ok()?);
        let n = noise.write_message(&ours, &mut out).ok()?;
        let friend = Friend::new(theirs, noise);
        self.peers.insert(from, Peer::Met(Box::new(friend)));
        Some(message(KEYS, from, &out[..n]))
    }

    fn take_keys(&mut self, from: u32, keys: &[u8]) -> Option<()> {
        let Some(Peer::Answered(noise)) = self.peers.get_mut(&from) else {
            return None;
        };
        let mut theirs = Zeroizing::new(vec![0; keys.len()]);
        let n = noise.read_message(keys, &mut theirs).ok()?;
        let theirs = introduction(&theirs[..n])?;
        let Some(Peer::Answered(noise)) = self.peers.remove(&from) else {
            return None;
        };
        let friend = Friend::new(theirs, noise);
        self.peers.insert(from, Peer::Met(Box::new(friend)));
        Some(())
    }

    fn take_fresh(&mut self, from: u32, all: &[u8]) -> Option<()> {
        let Some(Peer::Met(friend)) = self.peers.get_mut(&from) else {
            return None;
        };
        let me = self.me.to_be_bytes();
        let (each, _) = all.as_chunks::<{ 4 + RENEWAL }>();
        let sealed = each.iter().find_map(|one| one.strip_prefix(&me))?;
        friend.renew(sealed)
    }

    /// A message for everybody here.
    pub fn say(&mut self, text: &[u8]) -> Option<Vec<u8>> {
        let mut out = vec![MARK, SAID];
        self.ours.chat.seal(&mut out, text, &[])?;
        Some(out)
    }
    /// Something about files, for one member or for `ALL`.
    pub(crate) fn tell(&mut self, to: u32, body: &[u8]) -> Option<Vec<u8>> {
        let to = to.to_be_bytes();
        let mut out = vec![MARK, FILE];
        out.extend(to);
        self.ours.seal_file(&mut out, body, &to)?;
        Some(out)
    }
    /// A frame of voice for everybody here.
    pub fn talk(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(frame.len() + EXTRA);
        self.ours.voice.seal(&mut out, frame, &[])?;
        Some(out)
    }
    /// A frame of voice of somebody.
    pub fn hear(&mut self, from: u32, frame: &[u8]) -> Option<Vec<u8>> {
        match self.peers.get_mut(&from)? {
            Peer::Met(friend) => friend.hear(frame),
            _ => None,
        }
    }
}

/// Says nothing, but shows who lacks the secret that the room is private.
pub(crate) fn notice() -> [u8; 2] {
    [MARK, 0]
}

/// Where a room has to pass a message on to.
#[derive(Debug, PartialEq)]
pub(crate) enum Route {
    Others,
    One(u32),
    /// Nowhere: the sender wants `can_route` in return.
    Asked,
}
pub(crate) fn route(body: &[u8]) -> Route {
    match body {
        [MARK, ASK] => Route::Asked,
        [MARK, FILE | HEARS, a, b, c, d, ..] => match u32::from_be_bytes([*a, *b, *c, *d]) {
            ALL => Route::Others,
            member => Route::One(member),
        },
        _ => Route::Others,
    }
}
/// Tells one member or `ALL` that we understand `codec`. Who hears it that way answers.
pub(crate) fn hears(to: u32) -> Vec<u8> {
    message(HEARS, to, &[])
}
/// Asks the room whether it knows `route`.
pub(crate) fn ask_route() -> [u8; 2] {
    [MARK, ASK]
}
pub(crate) fn can_route() -> [u8; 2] {
    [MARK, CAN]
}

/// Whether this comes from somebody in a private room, for who is there without the secret.
pub fn is_private(body: &[u8]) -> bool {
    body.first() == Some(&MARK)
}

fn message(kind: u8, to: u32, body: &[u8]) -> Vec<u8> {
    let mut out = vec![MARK, kind];
    out.extend(to.to_be_bytes());
    out.extend(body);
    out
}

#[cfg(test)]
mod tests;
