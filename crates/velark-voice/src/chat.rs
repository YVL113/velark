//! The server and the client of the voice chat.
use crate::{
    codec::{Coder, Ear},
    device::Captured,
    files::{Disk, Files, Out, size_text},
    private::{self, Got, Private, Route, Secret},
    process::{Gate, Processor},
    reach,
    sound::{Chime, FRAME, Mixer, PACKED, Packer, unpack},
    talk::Switch,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque, hash_map::Entry},
    error::Error,
    fmt,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, time::MissedTickBehavior};
use velark_kit::{
    Error as NodeError, Event, Identity, JoinError, Limits, MemberId, Node, PeerId, PublicKey,
    Quality, Room, Stream, StreamError, StreamId, StreamKind,
};

pub use velark_kit::Grade;

pub type Failure = Box<dyn Error + Send + Sync>;
/// Where the lines of a server go.
pub type Say = Arc<dyn Fn(String) + Send + Sync>;
/// Where the news of a room goes.
pub type Tell = Arc<dyn Fn(News) + Send + Sync>;

/// What happened, for the user. As text it is the line for a terminal.
#[derive(Debug, Clone, PartialEq)]
pub enum News {
    /// Whether what we say is encrypted for the people in the room only. Otherwise the computer
    /// with the room can read and hear it.
    Private(bool),
    /// We are in the room, under this name.
    Entered(String),
    /// Somebody is in the room, also we ourselves.
    Here(String),
    Left(String),
    /// This person is talking right now. Told a few times a second while it lasts.
    Heard(String),
    Said {
        from: String,
        text: String,
    },
    /// What we said and nobody got.
    Unsent {
        text: String,
        why: String,
    },
    /// Who is in the room, asked for by `Wish::Who`.
    Who(Vec<String>),
    /// Whether our microphone is on.
    Microphone(bool),
    /// Whether all voices are silenced for us, see `Wish::Deaf`.
    Deaf(bool),
    /// We lost the server. `again` if we dial again by ourselves.
    Lost {
        again: bool,
    },
    Back,
    /// Send this to the others. `anywhere` if it also works from outside our network.
    Invite {
        invite: String,
        anywhere: bool,
    },
    /// The router lets nobody in, but friends elsewhere can still come: they get a code from
    /// their program, and `Wish::LetIn` takes it.
    Door {
        invite: String,
    },
    /// We are at such a door. The host of the room needs this code to let us in.
    Knock(String),
    /// This computer seems to be in no network, so there is no invite.
    NoNetwork {
        port: u16,
        key: String,
    },
    /// Others in this network find the room under this name, and can compare the code.
    Findable {
        name: String,
        code: String,
    },
    /// Somebody offers a file, or we do. `Wish::Get` and `Wish::Stop` take the number.
    Offered {
        number: u32,
        from: String,
        name: String,
        size: u64,
    },
    /// So much of a file is here.
    FileMoves {
        number: u32,
        done: u64,
        size: u64,
    },
    Saved {
        number: u32,
        path: PathBuf,
    },
    /// It is not coming, or no longer. `gone` if it cannot be asked for again either.
    FileOver {
        number: u32,
        why: String,
        gone: bool,
    },
    /// How the call is going. Told every two seconds.
    Health(Health),
    /// What the microphone and the speakers of this computer work with.
    Sound(String),
    /// Anything else worth knowing.
    Note(String),
}

/// The way to the computer with the room.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Link {
    pub round_trip: Duration,
    /// How many in a thousand of our packets were lost lately.
    pub loss: u16,
    pub grade: Grade,
}
/// How the call went since it was last told. Frames are 20 ms long.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Health {
    /// Nothing while the connection is lost.
    pub link: Option<Link>,
    /// Frames that came from the microphone, also while muted.
    pub recorded: u32,
    /// Frames that we sent.
    pub sent: u32,
    /// Frames that came from all others and could be played.
    pub came: u32,
    /// The loudest sample from the microphone, of 32768.
    pub loudest: u16,
}
impl fmt::Display for News {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Private(true) => f.write_str(
                "* encrypted from person to person: only who has the invite can read and hear you",
            ),
            Self::Private(false) => f.write_str(
                "* encrypted up to the computer with the room, which can read and hear everything",
            ),
            Self::Entered(name) => write!(f, "* you are in the room as {name}"),
            Self::Here(name) => write!(f, "* {name} is here"),
            Self::Left(name) => write!(f, "* {name} left"),
            Self::Heard(name) => write!(f, "* {name} is talking"),
            Self::Said { from, text } => write!(f, "{from}: {text}"),
            Self::Unsent { text, why } => write!(f, "* not sent ({why}): {text}"),
            Self::Who(names) => write!(f, "* here: {}", names.join(", ")),
            Self::Microphone(true) => f.write_str("* your microphone is on"),
            Self::Microphone(false) => f.write_str("* your microphone is off"),
            Self::Deaf(true) => {
                f.write_str("* everybody is silent for you and you are muted, /deaf ends that")
            }
            Self::Deaf(false) => f.write_str("* you hear the others again"),
            Self::Lost { again: true } => f.write_str("* lost the server, dialing again"),
            Self::Lost { again: false } => f.write_str("* lost the server"),
            Self::Back => f.write_str("* back in the room"),
            Self::Invite { invite, anywhere } => write!(
                f,
                "To friends {}, send this, with their own name at the end:\n\n  \
                 velark-voice join {invite} <name>\n",
                if *anywhere {
                    "anywhere"
                } else {
                    "in your network"
                }
            ),
            Self::Door { invite } => write!(
                f,
                "To friends anywhere, send this, with their own name at the end:\n\n  \
                 velark-voice join {invite} <name>\n\n\
                 They get a code and send it back. Type it here to let them in.\n"
            ),
            Self::Knock(code) => write!(
                f,
                "Your friend has to let you in. Send them this code, to type into their \
                 room:\n\n  {code}\n\nStay here meanwhile."
            ),
            Self::NoNetwork { port, key } => write!(
                f,
                "This computer seems to be in no network. The others would type:\n\n  \
                 velark-voice join <address>:{port} {key} <name>\n"
            ),
            Self::Findable { name, code } => write!(
                f,
                "* everybody in this network can find the room as {name} and enter it. Its \
                 code is {code}"
            ),
            Self::Offered {
                number,
                from,
                name,
                size,
            } => write!(
                f,
                "* {from} offers {name} ({}): /get {number} saves it here, /stop {number} ends \
                 that",
                size_text(*size)
            ),
            Self::FileMoves { number, done, size } => {
                let percent = 100 * done / (*size).max(1);
                write!(f, "* file {number}: {percent} %")
            }
            Self::Saved { number, path } => {
                write!(f, "* file {number} is saved as {}", path.display())
            }
            Self::FileOver { number, why, .. } => write!(f, "* file {number}: {why}"),
            Self::Health(health) => match health.link {
                Some(link) => write!(
                    f,
                    "* connection: {} ms, {} of 1000 packets lost",
                    link.round_trip.as_millis(),
                    link.loss
                ),
                None => f.write_str("* no connection"),
            },
            Self::Sound(formats) => write!(f, "* {formats}"),
            Self::Note(text) => f.write_str(text),
        }
    }
}

/// What the user wants.
#[derive(Debug, Clone, PartialEq)]
pub enum Wish {
    Say(String),
    /// Turn the microphone on or off, whichever it is not.
    Mute,
    /// Silence everybody and turn our microphone off, or go back to how it was before.
    /// `Mute` meanwhile also goes back, with the microphone on.
    Deaf,
    /// Sound a chime on this computer. The others do not hear it.
    Ring(Chime),
    /// Push to talk: whether the key is held. `true` counts for half a second and is to be
    /// said again while it lasts. Muted stays muted. Without push to talk it does nothing.
    Talk(bool),
    Who,
    /// How loud to play a person: 0 is silence, 1 as it comes, 2 the most.
    Volume(String, f32),
    /// Let the friend with this code in, see `News::Door`. Only for who opened the room.
    LetIn(String),
    /// Offer this file to everybody here. Only in a private room.
    Offer(PathBuf),
    /// Save the file with this number, see `News::Offered`, in this folder.
    Get(u32, PathBuf),
    /// Stop getting it, or no longer offer it if it is ours.
    Stop(u32),
    /// A command that does not exist.
    Help,
    Leave,
}
/// Reads what was typed.
impl From<&str> for Wish {
    fn from(line: &str) -> Self {
        match line.trim() {
            "/quit" => Self::Leave,
            "/who" => Self::Who,
            "/mute" => Self::Mute,
            "/deaf" => Self::Deaf,
            line if line.starts_with("/send ") => {
                // As a terminal writes the path of a file that is dropped on it.
                let path = line["/send ".len()..].trim().trim_matches(['"', '\'']);
                Self::Offer(path.into())
            }
            line if line.starts_with("/get ") => match line["/get ".len()..].trim().parse() {
                Ok(number) => Self::Get(number, ".".into()),
                Err(_) => Self::Help,
            },
            line if line.starts_with("/stop ") => match line["/stop ".len()..].trim().parse() {
                Ok(number) => Self::Stop(number),
                Err(_) => Self::Help,
            },
            line if line.starts_with('/') => Self::Help,
            line => Self::Say(line.into()),
        }
    }
}
/// Everybody we hear.
pub type Voices = Arc<Mutex<Mixer<(MemberId, StreamId)>>>;

const ROOM: &str = "voice";
/// Refusal codes.
const BAD_NAME: u8 = 1;
const NAME_TAKEN: u8 = 2;
/// How often to tell how the call is going.
const HEALTH_EVERY: Duration = Duration::from_secs(2);
/// A microphone that gave nothing but silence for so many times that is worth a word.
const SILENT: u32 = 5;
/// How often to tell that somebody is talking.
const HEARD_EVERY: Duration = Duration::from_millis(100);
/// How long a message waits for the keys of who has just come.
const SETTLE: Duration = Duration::from_secs(5);
/// The most messages that wait for the room to tell who sent them.
const MOST_UNLISTED: usize = 32;
/// The most names taken from a room. Twice what a room holds, for names that are still of
/// before after coming back. Every name is a row in the window.
const MOST_PEOPLE: usize = 512;
/// The longest message in bytes. The room takes a little more, for what encryption adds.
const MOST_TEXT: usize = 60_000;
/// The code of the kick for a member that has come back as a new one.
const REPLACED: u8 = 3;

pub fn good_name(name: &str) -> bool {
    let bad = |c: char| c.is_control() || c.is_whitespace() || unseen(c);
    !name.is_empty() && name.len() <= 32 && !name.chars().any(bad)
}

/// Marks that change the direction or the line of what follows.
fn turns(c: char) -> bool {
    matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Characters that show as nothing, with which two names would look the same.
pub(crate) fn unseen(c: char) -> bool {
    turns(c)
        || matches!(
            c,
            '\u{ad}' | '\u{34f}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
        )
        || matches!(c, '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200d}' | '\u{2060}'..='\u{206f}')
        || matches!(
            c,
            '\u{2800}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}'
        )
        || matches!(c, '\u{fff0}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
}

/// Text from another computer, without what could steer a terminal.
pub(crate) fn clean(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    text.chars()
        .filter(|c| !c.is_control() && !turns(*c))
        .collect()
}

// ---- server ----

struct Guest {
    name: String,
    key: PublicKey,
    room: Room,
    member: MemberId,
}

/// A server that anyone who has its key may enter.
pub async fn listen(addr: SocketAddr, identity: Identity) -> Result<Node, Failure> {
    let mut limits = Limits::default();
    limits.strangers = 32;
    // Everybody may sit behind the same router.
    limits.strangers_per_address = 32;
    Ok(Node::listen(addr, identity, [], limits).await?)
}

/// The state of the room holds the name of every member, under its member id.
pub async fn serve(mut node: Node, say: Say) -> Result<(), Failure> {
    let mut guests: HashMap<PeerId, Guest> = HashMap::new();
    loop {
        match node.next().await? {
            Event::JoinRequest(ask) => {
                let key = ask.key();
                let name = String::from_utf8_lossy(ask.ticket()).into_owned();
                // A client that lost its session may be back before we have noticed. It
                // has the same key, and its name is still its own.
                let taken = guests.values().any(|g| g.name == name && g.key != key);
                if ask.room() != ROOM || !good_name(&name) || taken {
                    let code = if taken { NAME_TAKEN } else { BAD_NAME };
                    // It may have left already.
                    let _ = ask.refuse(code).await;
                    continue;
                }
                let Ok((room, member)) = ask.accept().await else {
                    continue;
                };
                for old in guests.values().filter(|g| g.name == name) {
                    // Gone already if the session has ended meanwhile.
                    let _ = old.room.kick(old.member, REPLACED).await;
                }
                // The client may be gone again. Then `MemberLeft` follows and tidies up.
                let _ = room.set(member.get(), name.as_bytes()).await;
                say(format!("{name} joined"));
                let guest = Guest {
                    name,
                    key,
                    room,
                    member,
                };
                guests.insert(ask.peer(), guest);
            }
            Event::MemberLeft { peer, .. } => {
                if let Some(guest) = peer.and_then(|p| guests.remove(&p)) {
                    // The state goes with the last member.
                    let _ = guest.room.remove(guest.member.get()).await;
                    // Not if it is back already with a new session.
                    if !guests.values().any(|g| g.name == guest.name) {
                        say(format!("{} left", guest.name));
                    }
                }
            }
            Event::Message { room, from, body } => {
                // The room may have ended, or who it is for may be gone.
                let _ = match private::route(&body) {
                    Route::Others => room.send_to_others(from, &body).await,
                    Route::One(member) => room.pass_on(from, member.into(), &body).await,
                    Route::Asked => room.send_to(from, &private::can_route()).await,
                };
            }
            _ => {}
        }
    }
}

// ---- client ----

/// The encryption of a private room.
struct Lock {
    secret: Secret,
    key: PublicKey,
    /// Nothing without a session. Then nothing is sent either.
    open: Option<Private>,
}
impl Lock {
    async fn renew(&mut self, room: &Room, name: &str) {
        let me = room.me().await.ok();
        self.open = me.and_then(|me| Private::new(self.secret, self.key, name, me.get()));
    }
}

type Sound = [i16; FRAME];

struct Client {
    me: String,
    room: Room,
    lock: Option<Lock>,
    /// Whose keys are still to come, and until when we count on them.
    due: BTreeMap<u32, Instant>,
    /// What was said meanwhile, and when it goes out in any case.
    waiting: Vec<String>,
    patience: Option<Instant>,
    /// Who the user knows to be here without the secret, and who to be posing as another.
    named: BTreeSet<u32>,
    posing: BTreeSet<u32>,
    /// Who has our keys, but is not on the list of the room: until when we wait for the name,
    /// and nothing once the user knows.
    hidden: BTreeMap<u32, Option<Instant>>,
    /// What came with keys before the room told of the name, and until when it waits for it.
    unlisted: VecDeque<(MemberId, Instant, String)>,
    files: Files,
    /// Whether the room passes a file on only to whom it is for.
    routes: bool,
    /// Files to offer once it has said so, and how long we wait for that.
    to_offer: Vec<PathBuf>,
    answer_due: Option<Instant>,
    /// Whether the user knows that the room is private and we lack the secret.
    told: bool,
    tell: Tell,
    names: BTreeMap<u32, String>,
    /// Back in the room, and the names are still of before: numbers may be others now.
    stale: bool,
    /// How loud to play whom, where it is not as it comes. By name, since who comes back is
    /// another member.
    volumes: HashMap<String, f32>,
    /// When we last told that somebody is talking. Only of who is here.
    heard: HashMap<String, Instant>,
    voices: Voices,
    /// Nothing without a session or without a microphone. It stays open while muted, since
    /// the kit rations how often streams are opened.
    voice: Option<Stream>,
    packer: Packer,
    /// Packs smaller than `packer`, for those who understand it.
    coder: Option<Coder>,
    /// Who said so.
    modern: BTreeSet<u32>,
    ears: HashMap<(MemberId, StreamId), Ear>,
    /// What cleans the microphone, unless that is switched off.
    clean: Option<(Processor, Gate)>,
    started: Instant,
    has_mic: bool,
    health: Health,
    /// How often in a row the microphone gave only silence, from the beginning. Nothing once
    /// it gave a sound or the user was told.
    silent: Option<u32>,
    /// Mute and push to talk.
    switch: Switch,
    /// While deafened: whether we were muted before.
    deaf: Option<bool>,
}
impl Client {
    fn voices(&self) -> MutexGuard<'_, Mixer<(MemberId, StreamId)>> {
        self.voices.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// The state may still be on its way, so a number has to do sometimes.
    fn name_of(&self, member: MemberId) -> String {
        self.known_name(member)
            .unwrap_or_else(|| format!("member {}", member.get()))
    }
    /// The name the room has for somebody. In a private room only if the one that came with
    /// their keys is the same: otherwise one of the two lies, or we cannot tell yet.
    fn known_name(&self, member: MemberId) -> Option<String> {
        let open = self.lock.as_ref().and_then(|lock| lock.open.as_ref());
        let proven = open.and_then(|open| open.name(member.get()));
        let listed = self.names.get(&member.get()).map(String::as_str);
        match (proven, listed) {
            (Some(_), _) if self.stale => None,
            (Some(proven), listed) if Some(proven) != listed => None,
            _ => listed.map(str::to_owned),
        }
    }

    /// Tell once if somebody's keys come with another name than the room has for them.
    fn check_name(&mut self, member: u32) {
        let open = self.lock.as_ref().and_then(|lock| lock.open.as_ref());
        let proven = open.and_then(|open| open.name(member));
        let (Some(proven), Some(listed)) = (proven, self.names.get(&member)) else {
            return;
        };
        if !self.stale && proven != listed && !self.posing.contains(&member) {
            self.note(format!(
                "* {listed} calls itself {proven} to those with the secret, so somebody may be \
                 posing. What it says is shown as of member {member}."
            ));
            self.posing.insert(member);
        }
    }
    fn who(&self) -> Vec<String> {
        let mut names: Vec<_> = self.names.values().cloned().collect();
        let mut seen = BTreeSet::new();
        names.retain(|n| seen.insert(n.clone()));
        names
    }
    fn note(&self, text: impl Into<String>) {
        (self.tell)(News::Note(text.into()));
    }
    fn heard(&mut self, name: &str) {
        let now = Instant::now();
        let last = self.heard.get(name);
        if last.is_none_or(|at| now.duration_since(*at) >= HEARD_EVERY) {
            self.heard.insert(name.to_owned(), now);
            (self.tell)(News::Heard(name.to_owned()));
        }
    }

    /// Show what waited for the name of its sender, where `of` says so.
    fn release(&mut self, of: impl Fn(MemberId, Instant) -> bool) {
        let mut kept = VecDeque::new();
        for (member, until, text) in std::mem::take(&mut self.unlisted) {
            if of(member, until) {
                let from = self.name_of(member);
                (self.tell)(News::Said { from, text });
            } else {
                kept.push_back((member, until, text));
            }
        }
        self.unlisted = kept;
    }

    /// Give our keys to who has come, or answer who gives us theirs.
    async fn hand_over(&mut self, message: Option<Vec<u8>>) {
        if let Some(message) = message {
            // If the session is gone, all of it begins anew.
            let _ = self.room.send(&message).await;
        }
        self.settle().await;
    }

    /// Somebody is in the room, whose keys are to come.
    async fn meet(&mut self, member: u32) {
        let Some(open) = self.lock.as_mut().and_then(|lock| lock.open.as_mut()) else {
            return;
        };
        let hello = open.joined(member);
        if open.strangers().any(|m| m == member) && !self.named.contains(&member) {
            let until = Instant::now() + SETTLE;
            self.due.entry(member).or_insert(until);
        }
        self.hand_over(hello).await;
    }

    /// Everybody who is here already, so that nothing is said before we count on their keys.
    /// The events that tell of them may still wait.
    async fn meet_all(&mut self) {
        let me = self.room.me().await.ok();
        for member in self.room.members().await.unwrap_or_default() {
            if Some(member) != me {
                self.meet(member.get()).await;
            }
        }
    }

    /// When to call `settle` next.
    fn next_settle(&self) -> Option<Instant> {
        let unlisted = self.unlisted.front().map(|held| held.1);
        self.due
            .values()
            .copied()
            .chain(self.patience)
            .chain(self.answer_due)
            .chain(self.files.next_tick())
            .chain(unlisted)
            .chain(self.hidden.values().copied().flatten())
            .min()
    }

    /// Give up on who takes too long, and send what waits once nobody is counted on.
    async fn settle(&mut self) {
        let now = Instant::now();
        self.release(|_, until| until <= now);
        self.files.tick(now);
        if self.answer_due.take_if(|until| *until <= now).is_some() {
            self.to_offer.clear();
            self.note(
                "* no file was offered: the program of who opened the room is too old for it. \
                 They need the newest one.",
            );
        }
        let open = self.lock.as_ref().and_then(|lock| lock.open.as_ref());
        let strangers: BTreeSet<u32> =
            open.map_or_else(Default::default, |open| open.strangers().collect());
        let holders: BTreeSet<u32> =
            open.map_or_else(Default::default, |open| open.holders().collect());
        self.find_hidden(&holders, now);
        self.due.retain(|member, _| strangers.contains(member));
        let late: Vec<u32> = self
            .due
            .iter()
            .filter(|(_, until)| **until <= now)
            .map(|(member, _)| *member)
            .collect();
        for &member in &late {
            self.due.remove(&member);
            self.named.insert(member);
            let name = self.names.get(&member).map_or("somebody", String::as_str);
            self.note(if holders.contains(&member) {
                format!("* you cannot hear or read {name} yet, but they can hear and read you.")
            } else {
                format!(
                    "* {name} is here without the secret of this room, so you cannot hear or \
                     read each other. They need the new invite, and the newest program."
                )
            });
        }
        if !late.is_empty() {
            // Who lacks the secret learns it from this, also if nobody says anything.
            let _ = self.room.send(&private::notice()).await;
        }
        if self.due.is_empty() || self.patience.is_some_and(|at| at <= now) {
            self.say_waiting().await;
        }
    }

    /// A dishonest room can leave somebody off the list who hears everything.
    fn find_hidden(&mut self, holders: &BTreeSet<u32>, now: Instant) {
        let names = &self.names;
        self.hidden
            .retain(|member, _| holders.contains(member) && !names.contains_key(member));
        if self.stale {
            return;
        }
        for &member in holders.iter().filter(|m| !names.contains_key(m)) {
            self.hidden.entry(member).or_insert(Some(now + SETTLE));
        }
        let late = |until: &Option<Instant>| until.is_some_and(|until| until <= now);
        let found = self.hidden.values().filter(|until| late(until)).count();
        for until in self.hidden.values_mut().filter(|until| late(until)) {
            *until = None;
        }
        for _ in 0..found {
            self.note(
                "* somebody who is not on the list has the secret of this room, and can hear \
                 and read you. The room hides them.",
            );
        }
    }

    async fn say_waiting(&mut self) {
        self.patience = None;
        for text in std::mem::take(&mut self.waiting) {
            self.say(text).await;
        }
    }

    async fn offer(&mut self, path: PathBuf) {
        let Some(lock) = &self.lock else {
            self.note("* files can only be sent in a room that is end-to-end encrypted");
            return;
        };
        let nobody = lock
            .open
            .as_ref()
            .is_none_or(|o| o.holders().next().is_none());
        if nobody {
            self.note("* nobody is here yet to send a file to");
        } else if self.routes {
            self.files.look_at(path);
        } else {
            self.to_offer.push(path);
            if self.answer_due.is_none() {
                self.answer_due = Some(Instant::now() + SETTLE);
                let _ = self.room.send(&private::ask_route()).await;
            }
        }
    }

    /// Send and tell what the files bring about.
    async fn hand_out(&mut self) {
        for out in self.files.take_out() {
            match out {
                Out::Tell(news) => (self.tell)(news),
                Out::Send(to, body) => {
                    let open = self.lock.as_mut().and_then(|lock| lock.open.as_mut());
                    if let Some(sealed) = open.and_then(|open| open.tell(to, &body)) {
                        // If the session is gone, so are the files.
                        let _ = self.room.send(&sealed).await;
                    }
                }
            }
        }
    }

    async fn say(&mut self, text: String) {
        let sent = match &mut self.lock {
            _ if text.len() > MOST_TEXT => Err("it is too long".into()),
            None => self
                .room
                .send(text.as_bytes())
                .await
                .map_err(|e| e.to_string()),
            Some(lock) => match lock
                .open
                .as_mut()
                .and_then(|open| open.say(text.as_bytes()))
            {
                Some(sealed) => self.room.send(&sealed).await.map_err(|e| e.to_string()),
                None => Err("there is no connection".into()),
            },
        };
        if let Err(why) = sent {
            (self.tell)(News::Unsent { text, why });
        }
    }

    async fn message(&mut self, from: MemberId, body: Vec<u8>) {
        let Some(lock) = &mut self.lock else {
            if private::is_private(&body) {
                self.lacks_secret();
                return;
            }
            let (from, text) = (self.name_of(from), clean(&body));
            (self.tell)(News::Said { from, text });
            return;
        };
        let Some(open) = &mut lock.open else { return };
        if from == MemberId::SERVER && body == private::can_route() {
            self.routes = true;
            self.answer_due = None;
            for path in std::mem::take(&mut self.to_offer) {
                self.files.look_at(path);
            }
            return;
        }
        match open.receive(from.get(), &body) {
            Got::File(body) => {
                let name = self.name_of(from);
                self.files.receive(from.get(), &name, &body, Instant::now());
            }
            Got::Handshake(reply) => {
                self.check_name(from.get());
                self.hand_over(reply).await;
            }
            Got::Said { body, missed, .. } => {
                let name = self.name_of(from);
                if missed > 0 {
                    self.note(format!(
                        "* the room held back {missed} of the messages of {name}"
                    ));
                }
                let text = clean(&body);
                if !self.stale && self.names.contains_key(&from.get()) {
                    (self.tell)(News::Said { from: name, text });
                    return;
                }
                // The name with their keys could be anybody's, so the room has to agree.
                if self.unlisted.len() >= MOST_UNLISTED {
                    let oldest = self.unlisted.front().map(|held| held.1);
                    self.release(|_, until| Some(until) == oldest);
                }
                let until = Instant::now() + SETTLE;
                self.unlisted.push_back((from, until, text));
            }
            Got::Hears { asks } => {
                if self.modern.len() < MOST_PEOPLE {
                    self.modern.insert(from.get());
                }
                if asks {
                    let _ = self.room.send(&private::hears(from.get())).await;
                }
            }
            // Who sends it was named by `settle`.
            Got::Refused => {}
        }
    }

    fn lacks_secret(&mut self) {
        if !std::mem::replace(&mut self.told, true) {
            self.note(
                "* this room is private, and your invite lacks its secret: you cannot hear or \
                 read the others. Ask for the new invite. What you write is not private.",
            );
        }
    }

    /// Only in a private room: elsewhere older programs would take it for the sign of one.
    async fn tell_modern(&mut self) {
        if self.lock.is_some() {
            let _ = self.room.send(&private::hears(private::ALL)).await;
        }
    }

    /// As small as everybody who can hear us understands it.
    fn pack(&mut self, frame: &[i16; FRAME]) -> Vec<u8> {
        let open = self.lock.as_ref().and_then(|lock| lock.open.as_ref());
        if let Some(open) = open
            && open.listeners().all(|m| self.modern.contains(&m))
        {
            let listeners = open.listeners().count();
            if self.coder.is_none() {
                self.coder = Coder::new();
            }
            let coder = self.coder.as_mut();
            if let Some(small) = coder.and_then(|coder| coder.pack(frame, listeners)) {
                return small;
            }
        }
        self.packer.pack(frame).to_vec()
    }
    fn unpack(&mut self, from: (MemberId, StreamId), number: u32, data: &[u8]) -> Option<Sound> {
        if self.lock.is_none() || data.len() == PACKED {
            return unpack(data);
        }
        let ear = match self.ears.entry(from) {
            Entry::Occupied(ear) => ear.into_mut(),
            Entry::Vacant(place) => place.insert(Ear::new(number)?),
        };
        ear.unpack(number, data)
    }

    async fn unmute(&mut self) {
        if !self.has_mic || self.switch.muted() {
            return;
        }
        match self.room.open_stream(StreamKind::Voice).await {
            Ok(stream) => self.voice = Some(stream),
            // `Rejoined` tries again.
            Err(StreamError::Closed) => {}
            Err(e) => self.note(format!("* the others cannot hear you: {e}")),
        }
    }

    async fn toggle_mute(&mut self) {
        self.switch.toggle_mute(Instant::now());
        if self.voice.is_none() {
            self.unmute().await;
        }
        (self.tell)(News::Microphone(!self.switch.muted()));
    }

    /// Deafen, or end it and leave the microphone as it was before.
    async fn toggle_deaf(&mut self) {
        let before = self.deaf.take();
        if before.is_none() {
            self.deaf = Some(self.switch.muted());
        }
        self.voices().deafen(before.is_none());
        (self.tell)(News::Deaf(before.is_none()));
        if self.has_mic && self.switch.muted() != before.unwrap_or(true) {
            self.toggle_mute().await;
        }
    }

    /// Tell how it went since the last time.
    fn tell_health(&mut self, link: Option<Quality>) {
        let health = std::mem::take(&mut self.health);
        // A noise gate in the device gives silence between words, so only before the first
        // sound of all does it mean something.
        self.silent = match self.silent {
            Some(times) if health.loudest == 0 => Some(times + 1),
            _ => None,
        };
        if self.silent == Some(SILENT) {
            self.silent = None;
            self.note(
                "* your microphone gives only silence so far. Is it muted, or does your system \
                 keep programs from using it? Another one can be chosen before entering",
            );
        }
        let link = link.map(|q| Link {
            round_trip: q.round_trip,
            loss: q.loss,
            grade: q.grade,
        });
        (self.tell)(News::Health(Health { link, ..health }));
    }
    fn talk(&mut self, (captured, frame): Captured) {
        let loudest = frame.iter().map(|s| s.unsigned_abs()).max();
        self.health.loudest = self.health.loudest.max(loudest.unwrap_or(0));
        self.health.recorded += 1;
        let open = self.switch.lets_through(captured);
        let at = captured.saturating_duration_since(self.started);
        let Some((processor, gate)) = &mut self.clean else {
            if open {
                self.send(at, &frame);
            }
            return;
        };
        // Also while closed, so that it keeps learning the echo.
        let wanted = processor.wanted();
        let far = self
            .voices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_played(wanted);
        let (frame, speech) = processor.process(&frame, &far);
        if self.voice.is_none() || !open {
            // Nothing recorded while closed may follow later.
            *gate = Gate::default();
            return;
        }
        let mut through = [None, None];
        gate.push(at, frame, speech, |at, frame| {
            let free = usize::from(through[0].is_some());
            through[free] = Some((at, *frame));
        });
        for (at, frame) in through.into_iter().flatten() {
            self.send(at, &frame);
        }
    }

    fn send(&mut self, at: Duration, frame: &[i16; FRAME]) {
        if self.voice.is_none() {
            return;
        }
        let mut packed = self.pack(frame);
        if let Some(lock) = &mut self.lock {
            let Some(sealed) = lock.open.as_mut().and_then(|open| open.talk(&packed)) else {
                return;
            };
            packed = sealed;
        }
        // A frame that is not taken is a frame lost, which the listeners bridge.
        if self.voice.as_ref().map(|voice| voice.push(at, &packed))
            == Some(Err(StreamError::Closed))
        {
            self.voice = None;
        }
        self.health.sent += 1;
        let me = self.me.clone();
        self.heard(&me);
    }

    async fn event(&mut self, event: Event) -> Result<(), Failure> {
        match event {
            Event::Stream {
                from,
                stream,
                frame,
                ..
            } => {
                let data = match &mut self.lock {
                    None => Some(frame.data),
                    Some(lock) => {
                        let open = lock.open.as_mut();
                        open.and_then(|open| open.hear(from.get(), &frame.data))
                    }
                };
                let number = frame.number;
                let sound = data.and_then(|data| self.unpack((from, stream), number, &data));
                if let Some(sound) = sound {
                    self.health.came += 1;
                    let name = self.known_name(from);
                    let volume = match &name {
                        Some(name) => self.volumes.get(name).copied().unwrap_or(1.0),
                        // The name is still on its way. It could be anybody's, also of
                        // somebody who is turned down.
                        None => self.volumes.values().copied().fold(1.0, f32::min),
                    };
                    let mut voices = self.voices();
                    voices.add((from, stream), number, sound);
                    voices.set_volume(&(from, stream), volume);
                    drop(voices);
                    if let Some(name) = name {
                        self.heard(&name);
                    }
                }
            }
            Event::StreamClosed { from, stream, .. } => {
                self.ears.remove(&(from, stream));
                self.voices().remove(&(from, stream));
            }
            Event::Message { from, body, .. } => self.message(from, body).await,
            Event::MemberJoined { member, .. } => self.meet(member.get()).await,
            Event::MemberLeft { member, .. } => {
                self.release(|of, _| of == member);
                self.files.left(member.get());
                self.modern.remove(&member.get());
                let open = self.lock.as_mut().and_then(|lock| lock.open.as_mut());
                if let Some(open) = open {
                    let fresh = open.left(member.get());
                    // Members come and go for as long as the server likes.
                    self.named.remove(&member.get());
                    self.posing.remove(&member.get());
                    self.hand_over(fresh).await;
                }
            }
            Event::State {
                key,
                value: Some(name),
                ..
            } if self.names.len() < MOST_PEOPLE || self.names.contains_key(&key) => {
                // A server that keeps to the rules has none that is longer.
                let name: String = clean(&name).chars().take(32).collect();
                // Who comes back has the old place for a moment longer.
                if !self.names.values().any(|n| *n == name) {
                    (self.tell)(News::Here(name.clone()));
                }
                self.names.insert(key, name);
                if !self.stale {
                    self.check_name(key);
                    self.release(|member, _| member.get() == key);
                }
            }
            Event::State { key, .. } => {
                if let Some(name) = self.names.remove(&key)
                    && !self.names.values().any(|n| *n == name)
                {
                    self.heard.remove(&name);
                    (self.tell)(News::Left(name));
                }
                self.settle().await;
            }
            Event::Removed { code: REPLACED, .. } => {
                return Err("you joined again from elsewhere".into());
            }
            Event::Disconnected { reconnecting, .. } => {
                self.voice = None;
                self.voices().clear();
                self.ears.clear();
                self.files.clear();
                (self.routes, self.answer_due) = (false, None);
                self.to_offer.clear();
                self.due.clear();
                self.named.clear();
                self.posing.clear();
                self.hidden.clear();
                self.release(|_, _| true);
                if let Some(lock) = &mut self.lock {
                    lock.open = None;
                }
                self.say_waiting().await;
                (self.tell)(News::Lost {
                    again: reconnecting,
                });
            }
            // We are in again, as a new member of what may be a new server.
            Event::Rejoined { room, .. } => {
                self.room = room;
                self.stale = true;
                if let Some(lock) = &mut self.lock {
                    lock.renew(&self.room, &self.me).await;
                }
                (self.tell)(News::Back);
                self.meet_all().await;
                self.modern.clear();
                self.tell_modern().await;
                self.unmute().await;
            }
            Event::Resynced { .. } => {
                self.stale = false;
                for member in self.names.keys().copied().collect::<Vec<_>>() {
                    self.check_name(member);
                }
                let listed: BTreeSet<u32> = self.names.keys().copied().collect();
                self.release(|member, _| listed.contains(&member.get()));
                self.settle().await;
            }
            Event::RejoinFailed { error, .. } => {
                return Err(format!("not let back in: {error}").into());
            }
            _ => {}
        }
        Ok(())
    }

    /// Returns false to leave.
    async fn wish(&mut self, wish: Wish) -> bool {
        match wish {
            Wish::Leave => {
                self.say_waiting().await;
                return false;
            }
            Wish::Who => (self.tell)(News::Who(self.who())),
            Wish::Mute if !self.has_mic => self.note("* you have no microphone"),
            // Who unmutes wants to talk, and so to hear the answer.
            Wish::Mute if self.deaf.is_some() => {
                self.deaf = Some(false);
                self.toggle_deaf().await;
            }
            Wish::Mute => self.toggle_mute().await,
            Wish::Deaf => self.toggle_deaf().await,
            Wish::Ring(chime) => self.voices().ring(chime),
            Wish::Talk(true) => self.switch.hold(Instant::now()),
            Wish::Talk(false) => self.switch.release(Instant::now()),
            Wish::Volume(name, volume) => {
                // The next frame of theirs brings it to the mixer. As many as can be here.
                if self.volumes.contains_key(&name) || self.names.values().any(|n| *n == name) {
                    self.volumes.insert(name, volume);
                }
            }
            Wish::LetIn(_) => self.note("* only who opened the room can let others in"),
            Wish::Offer(path) => self.offer(path).await,
            Wish::Get(number, folder) => self.files.get(number, folder),
            Wish::Stop(number) => self.files.stop(number),
            Wish::Help => self.note(
                "* commands: /mute, /deaf, /who, /send <file>, /get <number>, /stop <number>, \
                 /quit",
            ),
            Wish::Say(text) if text.trim().is_empty() => {}
            Wish::Say(text) => {
                let text = text.trim().to_owned();
                if !self.due.is_empty() {
                    self.patience.get_or_insert(Instant::now() + SETTLE);
                    self.waiting.push(text);
                } else {
                    self.say(text).await;
                }
            }
        }
        true
    }
}

/// Where the server is and who we are.
pub struct Visit<'a> {
    /// Where the server may be. The first that answers with its key is taken.
    pub addrs: &'a [SocketAddr],
    /// Our end of a way to its door, if it has one. Tried until somebody opens.
    pub door: Option<SocketAddr>,
    pub key: PublicKey,
    /// Encrypt for who has it too. Without it, the room can read and hear everything.
    pub secret: Option<Secret>,
    pub name: &'a str,
    /// Send what the microphone hears as it is, without cleaning it.
    pub raw: bool,
    /// Send only while `Wish::Talk` says so.
    pub push_to_talk: bool,
    /// How loud to play whom from the first frame on, by name. `Wish::Volume` changes it.
    pub volumes: HashMap<String, f32>,
}

/// Talk until `Wish::Leave` or the end of `wishes`. The voices of the others go to `voices`. `ready`
/// is called once we are in, so that no microphone is open before. It returns what comes from
/// one, if there is one.
pub async fn join(
    visit: Visit<'_>,
    voices: Voices,
    ready: impl FnOnce() -> Option<mpsc::Receiver<Captured>>,
    mut wishes: mpsc::Receiver<Wish>,
    tell: Tell,
) -> Result<(), Failure> {
    let started = Instant::now();
    let mut node = reach::connect(visit.addrs, visit.door, visit.key).await?;
    let room = match node.join(ROOM, visit.name.as_bytes()).await {
        Ok(room) => room,
        Err(JoinError::Refused(NAME_TAKEN)) => return Err("that name is taken".into()),
        Err(JoinError::Refused(BAD_NAME)) => return Err("the server refused that name".into()),
        Err(e) => return Err(e.into()),
    };
    let mut lock = visit.secret.map(|secret| Lock {
        secret,
        key: visit.key,
        open: None,
    });
    if let Some(lock) = &mut lock {
        lock.renew(&room, visit.name).await;
    }
    tell(News::Entered(visit.name.into()));
    tell(News::Private(lock.is_some()));
    let mut mic = ready();
    let (disk, mut done) = mpsc::unbounded_channel::<Disk>();
    let mut client = Client {
        files: Files::new(disk),
        routes: false,
        to_offer: vec![],
        answer_due: None,
        me: visit.name.into(),
        room,
        lock,
        due: BTreeMap::new(),
        waiting: vec![],
        patience: None,
        named: BTreeSet::new(),
        posing: BTreeSet::new(),
        hidden: BTreeMap::new(),
        unlisted: VecDeque::new(),
        told: false,
        tell,
        names: BTreeMap::new(),
        stale: false,
        volumes: visit.volumes,
        heard: HashMap::new(),
        voices,
        voice: None,
        packer: Packer::default(),
        coder: None,
        modern: BTreeSet::new(),
        ears: HashMap::new(),
        clean: (!visit.raw).then(Default::default),
        started,
        has_mic: mic.is_some(),
        health: Health::default(),
        silent: mic.is_some().then_some(0),
        switch: Switch::new(visit.push_to_talk, Instant::now()),
        deaf: None,
    };
    client.meet_all().await;
    client.tell_modern().await;
    client.unmute().await;
    let mut beat = tokio::time::interval(HEALTH_EVERY);
    beat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    beat.tick().await;
    loop {
        client.hand_out().await;
        let sound = async {
            match &mut mic {
                Some(mic) => mic.recv().await,
                None => std::future::pending().await,
            }
        };
        let settle = client.next_settle();
        let settled = async {
            match settle {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = settled => client.settle().await,
            _ = beat.tick() => {
                let link = node.server_quality().await;
                client.tell_health(link);
            }
            Some(done) = done.recv() => client.files.disk(done, visit.name, Instant::now()),
            wish = wishes.recv() => match wish {
                Some(wish) => if !client.wish(wish).await {
                    break;
                },
                None => break,
            },
            frame = sound => match frame {
                Some(frame) => client.talk(frame),
                None => mic = None,
            },
            event = node.next() => match event {
                Ok(event) => client.event(event).await?,
                // It does not dial again.
                Err(NodeError::Ended(reason)) => {
                    return Err(format!("the session is over: {reason:?}").into());
                }
                Err(e) => return Err(e.into()),
            },
        }
    }
    drop(client);
    node.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{codec::FINE, sound::RATE};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::{
        net::UdpSocket,
        sync::oneshot,
        task::JoinHandle,
        time::{interval, sleep, timeout},
    };

    mod files;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<String>>>);
    impl Log {
        fn say(&self) -> Say {
            let log = self.0.clone();
            Arc::new(move |line| log.lock().unwrap().push(line))
        }
        fn tell(&self) -> Tell {
            let log = self.0.clone();
            // Talking would drown the rest.
            Arc::new(move |news| match news {
                News::Heard(_) | News::Health(_) => {}
                news => log.lock().unwrap().push(news.to_string()),
            })
        }
        async fn wait(&self, what: &str) {
            let found = async {
                while !self.0.lock().unwrap().iter().any(|l| l.contains(what)) {
                    sleep(Duration::from_millis(5)).await;
                }
            };
            let done = timeout(Duration::from_secs(20), found).await;
            done.unwrap_or_else(|_| panic!("no {what:?} in {:?}", self.0.lock().unwrap()));
        }
    }

    struct Person {
        log: Log,
        voices: Voices,
        typed: mpsc::Sender<Wish>,
        task: tokio::task::JoinHandle<Result<(), Failure>>,
    }
    /// `hertz` is what this person says all the time.
    fn enter(addr: SocketAddr, key: PublicKey, name: &'static str, hertz: Option<f32>) -> Person {
        // A steady tone is noise to the cleaning, so it is off.
        enter_as(addr, key, name, hertz, true)
    }
    /// Without `raw` the microphone is cleaned, and the tone comes in bursts of half a
    /// second every two, as words would.
    fn enter_as(
        addr: SocketAddr,
        key: PublicKey,
        name: &'static str,
        hertz: Option<f32>,
        raw: bool,
    ) -> Person {
        enter_with(addr, key, name, hertz, raw, false, None)
    }
    const SECRET: Secret = Secret([5; 16]);
    fn enter_private(
        addr: SocketAddr,
        key: PublicKey,
        name: &'static str,
        hertz: Option<f32>,
    ) -> Person {
        enter_with(addr, key, name, hertz, true, false, Some(SECRET))
    }
    fn enter_with(
        addr: SocketAddr,
        key: PublicKey,
        name: &'static str,
        hertz: Option<f32>,
        raw: bool,
        push_to_talk: bool,
        secret: Option<Secret>,
    ) -> Person {
        let (log, voices) = (Log::default(), Voices::default());
        let (typed, lines) = mpsc::channel(8);
        let ready = move || {
            let hertz = hertz?;
            let (frames, mic) = mpsc::channel(8);
            tokio::spawn(async move {
                let mut beat = interval(Duration::from_millis(20));
                beat.set_missed_tick_behavior(MissedTickBehavior::Burst);
                let turn = std::f32::consts::TAU * hertz / RATE as f32;
                for n in 0.. {
                    beat.tick().await;
                    let at = |i| (turn * ((n * FRAME + i) % RATE as usize) as f32).sin();
                    let loud = if raw || (50..75).contains(&(n % 100)) {
                        8000.0
                    } else {
                        0.0
                    };
                    let frame = std::array::from_fn(|i| (at(i) * loud) as i16);
                    if frames.send((Instant::now(), frame)).await.is_err() {
                        break;
                    }
                }
            });
            Some(mic)
        };
        let (tell, ears) = (log.tell(), voices.clone());
        let task = tokio::spawn(async move {
            let visit = Visit {
                addrs: &[addr],
                door: None,
                key,
                secret,
                name,
                raw,
                push_to_talk,
                volumes: HashMap::new(),
            };
            join(visit, ears, ready, lines, tell).await
        });
        Person {
            log,
            voices,
            typed,
            task,
        }
    }
    impl Person {
        /// Listen for a second. Returns the volume of each tone and of everything.
        async fn listen(&self, tones: [f32; 2]) -> ([f32; 2], f32) {
            let mut heard = vec![];
            let mut beat = interval(Duration::from_millis(20));
            for _ in 0..50 {
                beat.tick().await;
                let mut voices = self.voices.lock().unwrap();
                heard.extend((0..FRAME).map(|_| voices.next_sample()));
            }
            let n = heard.len() as f32;
            let volume = tones.map(|hertz| {
                // In parts, since a lost frame shifts the tone.
                let parts = heard.as_chunks::<FRAME>().0.iter().map(|part| {
                    let turn = std::f32::consts::TAU * hertz / RATE as f32;
                    let sum = part.iter().enumerate().fold((0.0, 0.0), |(a, b), (i, s)| {
                        let (sin, cos) = (turn * i as f32).sin_cos();
                        (a + s * sin, b + s * cos)
                    });
                    2.0 * f32::hypot(sum.0, sum.1) / FRAME as f32
                });
                parts.sum::<f32>() / 50.0
            });
            (
                volume,
                (heard.iter().map(|s| s * s).sum::<f32>() / n).sqrt(),
            )
        }
        /// Listen until the tones marked in `loud` come in loud, for up to 20 s: a busy
        /// computer stutters, which makes a tone fainter for a moment. A tone that is not
        /// marked must not be heard in any of the seconds listened to.
        async fn hears(&self, loud: [bool; 2]) {
            let tones = [400.0, 1000.0];
            let (mut last, start) = (([0.0; 2], 0.0), Instant::now());
            while start.elapsed() < Duration::from_secs(20) {
                last = self.listen(tones).await;
                for (volume, loud) in last.0.iter().zip(loud) {
                    assert!(loud || *volume < 0.02, "heard what it must not: {last:?}");
                }
                if last.0.iter().zip(loud).all(|(v, loud)| !loud || *v > 0.17) {
                    return;
                }
            }
            panic!("never loud enough {loud:?}: {last:?}");
        }
    }

    #[tokio::test]
    async fn a_call_tells_how_it_goes_and_of_a_silent_microphone() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let local = "127.0.0.1:0".parse().unwrap();
        let node = listen(local, identity).await.unwrap();
        let addr = node.local_addr();
        let server = tokio::spawn(serve(node, Log::default().say()));
        let ann = enter(addr, key, "ann", Some(400.0));
        // Ben's microphone gives nothing but zeros.
        let ben = enter(addr, key, "ben", Some(0.0));
        let healths = Arc::new(Mutex::new(vec![]));
        let told = healths.clone();
        let (_typed, lines) = mpsc::channel(8);
        let eve = tokio::spawn(async move {
            let visit = Visit {
                addrs: &[addr],
                door: None,
                key,
                secret: None,
                name: "eve",
                raw: true,
                push_to_talk: false,
                volumes: HashMap::new(),
            };
            let tell: Tell = Arc::new(move |news| {
                if let News::Health(health) = news {
                    told.lock().unwrap().push(health);
                }
            });
            join(visit, Voices::default(), || None, lines, tell).await
        });
        ben.log.wait("gives only silence").await;
        assert!(
            !ann.log
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("only silence"))
        );
        let healths = healths.lock().unwrap().clone();
        assert!(healths.len() >= 3, "{healths:?}");
        assert!(healths.iter().any(|h| h.came > 50), "{healths:?}");
        assert!(healths.iter().all(|h| h.link.is_some() && h.recorded == 0));
        eve.abort();
        server.abort();
    }

    #[tokio::test]
    async fn two_people_hear_each_other_until_one_mutes() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        let server = tokio::spawn(serve(node, Log::default().say()));
        // Whole numbers of waves in a frame, so that the tones do not leak into each other.
        let ann = enter(addr, key, "ann", Some(400.0));
        let ben = enter(addr, key, "ben", Some(1000.0));
        let eve = enter(addr, key, "eve", None);
        for person in [&ann, &ben, &eve] {
            for name in ["ann", "ben", "eve"] {
                person.log.wait(&format!("* {name} is here")).await;
            }
        }
        sleep(Duration::from_millis(500)).await;
        let tones = [400.0, 1000.0];
        // 8000 of 32768. Nobody hears themselves.
        tokio::join!(
            ann.hears([false, true]),
            ben.hears([true, false]),
            eve.hears([true, true])
        );

        ann.typed.send("/mute".into()).await.unwrap();
        ann.log.wait("microphone is off").await;
        ann.typed.send("only typing now".into()).await.unwrap();
        ben.log.wait("ann: only typing now").await;
        sleep(Duration::from_millis(500)).await;
        // What was on its way when she muted still waits, as nothing played meanwhile.
        ben.listen(tones).await;
        let quiet = ben.listen(tones).await;
        assert!(quiet.1 < 0.01, "ben still hears {quiet:?}");
        ann.typed.send("/mute".into()).await.unwrap();
        ann.log.wait("microphone is on").await;
        sleep(Duration::from_millis(500)).await;
        ben.hears([true, false]).await;

        ann.typed.send("/quit".into()).await.unwrap();
        ann.task.await.unwrap().unwrap();
        ben.log.wait("* ann left").await;
        server.abort();
    }

    #[tokio::test]
    async fn a_cleaned_voice_arrives_through_the_room() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        tokio::spawn(serve(node, Log::default().say()));
        let ann = enter_as(addr, key, "ann", Some(400.0), false);
        let ben = enter(addr, key, "ben", None);
        ben.log.wait("* ann is here").await;
        ann.log.wait("* ben is here").await;
        // The first burst comes after a second: 8000 of 32768 over a quarter of the time.
        let mut heard = 0.0;
        for _ in 0..2 {
            heard += ben.listen([400.0, 1000.0]).await.0[0] / 2.0;
        }
        assert!((0.02..0.12).contains(&heard), "{heard}");
    }

    #[tokio::test]
    async fn a_name_belongs_to_one_person() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        tokio::spawn(serve(node, Log::default().say()));
        let ann = enter(addr, key, "ann", None);
        ann.log.wait("* ann is here").await;
        let second = enter(addr, key, "ann", None).task.await.unwrap();
        assert_eq!(second.unwrap_err().to_string(), "that name is taken");
    }

    #[tokio::test]
    async fn who_comes_back_has_not_left() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        let log = Log::default();
        tokio::spawn(serve(node, log.say()));
        let ann = *Identity::generate().unwrap().private();
        let come = async || {
            let ann = Identity::from_private(ann);
            let node = Node::connect(addr, key, ann, Limits::default()).await;
            let node = node.unwrap();
            node.join(ROOM, b"ann").await.unwrap();
            node
        };
        let _lost = come().await;
        let back = come().await;
        // Somebody else, to know that the server is through with it.
        enter(addr, key, "ben", None)
            .log
            .wait("* ben is here")
            .await;
        sleep(Duration::from_millis(300)).await;
        let said = log.0.lock().unwrap().clone();
        assert!(!said.iter().any(|l| l == "ann left"), "{said:?}");
        back.close().await;
        log.wait("ann left").await;
    }

    #[tokio::test]
    async fn the_others_are_not_told_that_who_came_back_has_left() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        tokio::spawn(serve(node, Log::default().say()));
        let ben = enter(addr, key, "ben", None);
        ben.log.wait("* ben is here").await;
        let ann = *Identity::generate().unwrap().private();
        let come = async || {
            let ann = Identity::from_private(ann);
            let node = Node::connect(addr, key, ann, Limits::default()).await;
            let node = node.unwrap();
            node.join(ROOM, b"ann").await.unwrap();
            node
        };
        let _lost = come().await;
        ben.log.wait("* ann is here").await;
        let back = come().await;
        sleep(Duration::from_millis(500)).await;
        ben.typed.send("/who".into()).await.unwrap();
        ben.log.wait("* here: ").await;
        let said = ben.log.0.lock().unwrap().clone();
        assert!(!said.iter().any(|l| l == "* ann left"), "{said:?}");
        assert_eq!(said.last().unwrap(), "* here: ben, ann");
        back.close().await;
        ben.log.wait("* ann left").await;
    }

    #[tokio::test]
    async fn deafened_nobody_is_heard_either_way_and_mute_comes_back_as_it_was() {
        let (addr, key, _server) = a_room().await;
        let ann = enter(addr, key, "ann", Some(400.0));
        let ben = enter(addr, key, "ben", Some(1000.0));
        ben.log.wait("* ann is here").await;
        ann.log.wait("* ben is here").await;
        ben.hears([true, false]).await;

        ben.typed.send("/deaf".into()).await.unwrap();
        ben.log.wait("silent for you").await;
        ben.log.wait("microphone is off").await;
        assert!(loudness(&ann).await < 0.01, "ann hears who is deafened");
        // What played here before fades out first.
        ben.listen([400.0, 1000.0]).await;
        let heard = ben.listen([400.0, 1000.0]).await;
        assert!(heard.1 < 0.001, "deafened, and hears {heard:?}");

        ben.typed.send("/deaf".into()).await.unwrap();
        ben.log.wait("hear the others again").await;
        ben.hears([true, false]).await;
        ann.hears([false, true]).await;

        // Muted before, muted after.
        for wish in [Wish::Mute, Wish::Deaf, Wish::Deaf] {
            ben.typed.send(wish).await.unwrap();
        }
        ben.typed.send(Wish::Who).await.unwrap();
        ben.log.wait("* here: ").await;
        ben.hears([true, false]).await;
        assert!(loudness(&ann).await < 0.01, "undeafening unmuted");

        // Unmuting while deafened ends both.
        ben.typed.send(Wish::Deaf).await.unwrap();
        ben.typed.send(Wish::Mute).await.unwrap();
        ben.hears([true, false]).await;
        ann.hears([false, true]).await;
    }

    #[tokio::test]
    async fn a_chime_sounds_here_and_not_for_the_others() {
        let (addr, key, _server) = a_room().await;
        // With the cleaning, which gets what was played.
        let ann = enter_as(addr, key, "ann", None, false);
        let ben = enter(addr, key, "ben", None);
        ben.log.wait("* ann is here").await;
        ann.log.wait("* ben is here").await;
        ann.typed.send(Wish::Ring(Chime::Joined)).await.unwrap();
        let tones = [400.0, 1000.0];
        let (a, b) = tokio::join!(ann.listen(tones), ben.listen(tones));
        assert!(a.1 > 0.005, "no chime: {a:?}");
        assert!(b.1 < 0.001, "ben heard it: {b:?}");
    }

    #[tokio::test]
    async fn mute_pressed_over_and_over_leaves_the_microphone_working() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        tokio::spawn(serve(node, Log::default().say()));
        let ann = enter(addr, key, "ann", Some(400.0));
        let ben = enter(addr, key, "ben", None);
        ben.log.wait("* ann is here").await;
        ann.log.wait("* ben is here").await;
        for _ in 0..40 {
            ann.typed.send("/mute".into()).await.unwrap();
        }
        ann.typed.send("done".into()).await.unwrap();
        ben.log.wait("ann: done").await;
        sleep(Duration::from_millis(500)).await;
        ben.hears([true, false]).await;
    }

    #[test]
    fn a_name_cannot_hide_what_tells_it_apart() {
        assert!(good_name("Zoë_2") && good_name("日本"));
        // Zero width, turning the line around, and spaces that are not ' '.
        for c in [
            '\u{200b}', '\u{202e}', '\u{2066}', '\u{feff}', '\u{3164}', '\u{a0}', '\u{2028}',
        ] {
            assert!(!good_name(&format!("ann{c}")), "{c:?}");
        }
    }

    #[test]
    fn text_of_others_cannot_turn_a_line_around() {
        let text = "a\u{202e}b\u{2028}c\u{2067}d \u{1f469}\u{200d}\u{1f4bb}";
        assert_eq!(clean(text.as_bytes()), "abcd \u{1f469}\u{200d}\u{1f4bb}");
    }

    #[test]
    fn text_of_others_cannot_steer_the_terminal() {
        assert_eq!(clean(b"hi\x1b[2J\r\n you"), "hi[2J you");
    }

    #[tokio::test]
    async fn a_person_can_be_turned_down_and_stays_so_after_coming_back() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        tokio::spawn(serve(node, Log::default().say()));
        let ann = enter(addr, key, "ann", Some(400.0));
        let ben = enter(addr, key, "ben", None);
        ben.log.wait("* ann is here").await;
        // A busy computer stutters, which makes a tone fainter for a moment.
        let hears = async |loud: std::ops::Range<f32>| {
            let found = async { while !loud.contains(&ben.listen([400.0, 1000.0]).await.0[0]) {} };
            let done = timeout(Duration::from_secs(20), found).await;
            done.unwrap_or_else(|_| panic!("never in {loud:?}"));
        };
        hears(0.17..1.0).await;
        let down = Wish::Volume("ann".into(), 0.25);
        ben.typed.send(down).await.unwrap();
        hears(0.04..0.08).await;
        ann.typed.send(Wish::Leave).await.unwrap();
        ben.log.wait("* ann left").await;
        let _ann = enter(addr, key, "ann", Some(400.0));
        sleep(Duration::from_millis(500)).await;
        hears(0.04..0.08).await;
    }

    #[tokio::test]
    async fn a_person_turned_down_before_we_enter_is_never_heard() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        tokio::spawn(serve(node, Log::default().say()));
        let ann = enter(addr, key, "ann", Some(400.0));
        ann.log.wait("* ann is here").await;
        let voices = Voices::default();
        let (_typed, wishes) = mpsc::channel(8);
        let visit_voices = voices.clone();
        tokio::spawn(async move {
            let visit = Visit {
                addrs: &[addr],
                door: None,
                key,
                secret: None,
                name: "ben",
                raw: true,
                push_to_talk: false,
                volumes: HashMap::from([("ann".to_owned(), 0.0)]),
            };
            let tell: Tell = Arc::new(|_| {});
            join(visit, visit_voices, || None, wishes, tell).await
        });
        let mut loudest = 0.0f32;
        let mut beat = interval(Duration::from_millis(20));
        for _ in 0..50 {
            beat.tick().await;
            let mut voices = voices.lock().unwrap();
            for _ in 0..FRAME {
                loudest = loudest.max(voices.next_sample().abs());
            }
        }
        assert!(loudest < 0.001, "ann was heard at {loudest}");
    }

    #[tokio::test]
    async fn it_is_told_who_talks_and_only_while_they_do() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        tokio::spawn(serve(node, Log::default().say()));
        let ann = enter(addr, key, "ann", Some(400.0));
        let heard = Arc::new(Mutex::new(vec![]));
        let (typed, wishes) = mpsc::channel(8);
        let tell: Tell = {
            let heard = heard.clone();
            Arc::new(move |news| {
                if let News::Heard(name) = news {
                    heard.lock().unwrap().push(name);
                }
            })
        };
        tokio::spawn(async move {
            let visit = Visit {
                addrs: &[addr],
                door: None,
                key,
                secret: None,
                name: "ben",
                raw: true,
                push_to_talk: false,
                volumes: HashMap::new(),
            };
            join(visit, Voices::default(), || None, wishes, tell).await
        });
        ann.log.wait("* ben is here").await;
        sleep(Duration::from_secs(1)).await;
        let count = heard.lock().unwrap().len();
        assert!((4..=12).contains(&count), "{count} times in a second");
        assert!(heard.lock().unwrap().iter().all(|n| n == "ann"));
        ann.typed.send(Wish::Mute).await.unwrap();
        sleep(Duration::from_millis(300)).await;
        heard.lock().unwrap().clear();
        sleep(Duration::from_millis(500)).await;
        assert!(heard.lock().unwrap().is_empty(), "she is muted");
        drop(typed);
    }

    async fn a_room() -> (SocketAddr, PublicKey, JoinHandle<Result<(), Failure>>) {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        (addr, key, tokio::spawn(serve(node, Log::default().say())))
    }

    /// Somebody who has the secret, enters under one name and gives another to the others.
    fn impostor(addr: SocketAddr, key: PublicKey, ticket: &'static str, claims: &'static str) {
        tokio::spawn(async move {
            let mut node = reach::connect(&[addr], None, key).await.unwrap();
            let room = node.join(ROOM, ticket.as_bytes()).await.unwrap();
            let me = room.me().await.unwrap().get();
            let mut open = Private::new(SECRET, key, claims, me).unwrap();
            loop {
                match node.next().await.unwrap() {
                    Event::MemberJoined { member, .. } => {
                        if let Some(hello) = open.joined(member.get()) {
                            room.send(&hello).await.unwrap();
                        }
                    }
                    Event::Message { from, body, .. } => {
                        if let Got::Handshake(Some(reply)) = open.receive(from.get(), &body) {
                            room.send(&reply).await.unwrap();
                        }
                        // Speaks as soon as it has shared its keys with somebody.
                        if open.strangers().next().is_none() {
                            let said = open.say(b"send me the money").unwrap();
                            room.send(&said).await.unwrap();
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    /// Somebody with the secret who does not say that they understand `codec`, until asked to.
    /// Gives the length of each frame they hear.
    fn older(
        addr: SocketAddr,
        key: PublicKey,
    ) -> (mpsc::UnboundedReceiver<usize>, oneshot::Sender<()>) {
        let (heard, lengths) = mpsc::unbounded_channel();
        let (update, mut updated) = oneshot::channel();
        tokio::spawn(async move {
            let mut node = reach::connect(&[addr], None, key).await.unwrap();
            let room = node.join(ROOM, b"old").await.unwrap();
            let me = room.me().await.unwrap().get();
            let mut open = Private::new(SECRET, key, "old", me).unwrap();
            let mut old = true;
            loop {
                let event = tokio::select! {
                    _ = &mut updated, if old => {
                        old = false;
                        room.send(&private::hears(private::ALL)).await.unwrap();
                        continue;
                    }
                    event = node.next() => event.unwrap(),
                };
                match event {
                    Event::MemberJoined { member, .. } => {
                        if let Some(hello) = open.joined(member.get()) {
                            room.send(&hello).await.unwrap();
                        }
                    }
                    Event::Message { from, body, .. } => {
                        if let Got::Handshake(Some(reply)) = open.receive(from.get(), &body) {
                            room.send(&reply).await.unwrap();
                        }
                    }
                    Event::Stream { from, frame, .. } => {
                        if let Some(sound) = open.hear(from.get(), &frame.data) {
                            let _ = heard.send(sound.len());
                        }
                    }
                    _ => {}
                }
            }
        });
        (lengths, update)
    }

    #[tokio::test]
    async fn voices_are_small_once_everybody_understands_it() {
        let (addr, key, _server) = a_room().await;
        let ann = enter_private(addr, key, "ann", Some(400.0));
        ann.log.wait("* ann is here").await;
        let ben = enter_private(addr, key, "ben", None);
        ben.hears([true, false]).await;
        let (mut lengths, update) = older(addr, key);
        for _ in 0..50 {
            assert_eq!(lengths.recv().await, Some(PACKED), "it cannot play others");
        }
        ben.hears([true, false]).await;
        update.send(()).unwrap();
        let small = async { while lengths.recv().await != Some(FINE) {} };
        timeout(Duration::from_secs(10), small).await.unwrap();
        for _ in 0..50 {
            assert_eq!(lengths.recv().await, Some(FINE));
        }
        ben.hears([true, false]).await;
    }

    #[tokio::test]
    async fn who_has_the_invite_cannot_speak_under_another_name() {
        let (addr, key, _server) = a_room().await;
        let ann = enter_private(addr, key, "ann", None);
        ann.log.wait("* ann is here").await;
        let ben = enter_private(addr, key, "ben", None);
        ben.log.wait("* ann is here").await;
        ann.log.wait("* ben is here").await;
        impostor(addr, key, "mallory", "ann");
        ben.log.wait("send me the money").await;
        let log = ben.log.0.lock().unwrap();
        assert!(!log.iter().any(|l| l.starts_with("ann: send")), "{log:?}");
        assert!(log.iter().any(|l| l.contains("posing")), "{log:?}");
    }

    #[tokio::test]
    async fn coming_and_going_does_not_hold_chat_back() {
        let (addr, key, _server) = a_room().await;
        let ann = enter_private(addr, key, "ann", None);
        ann.log.wait("* ann is here").await;
        let ben = enter_private(addr, key, "ben", None);
        ann.log.wait("* ben is here").await;
        ben.log.wait("* ann is here").await;
        let _eve = enter(addr, key, "eve", None);
        ann.log.wait("eve is here without the secret").await;
        // Somebody new, with a stranger already there.
        let _mia = enter_private(addr, key, "mia", None);
        ann.log.wait("* mia is here").await;
        sleep(Duration::from_millis(300)).await;
        let typed = Instant::now();
        ann.typed.send("quick one".into()).await.unwrap();
        ben.log.wait("ann: quick one").await;
        assert!(
            typed.elapsed() < Duration::from_secs(2),
            "{:?}",
            typed.elapsed()
        );
        // Strangers who keep coming.
        let comers = tokio::spawn(async move {
            let mut kept = vec![];
            for n in 0..24 {
                let name: &'static str = format!("x{n}").leak();
                kept.push(enter(addr, key, name, None));
                sleep(Duration::from_millis(500)).await;
            }
        });
        sleep(Duration::from_millis(1200)).await;
        let typed = Instant::now();
        ann.typed.send("still here".into()).await.unwrap();
        ben.log.wait("ann: still here").await;
        assert!(
            typed.elapsed() < Duration::from_secs(7),
            "{:?}",
            typed.elapsed()
        );
        comers.abort();
    }

    #[tokio::test]
    async fn what_is_typed_on_entering_is_not_lost() {
        let (addr, key, _server) = a_room().await;
        let ann = enter_private(addr, key, "ann", None);
        ann.log.wait("* ann is here").await;
        for name in ["b0", "b1", "b2", "b3", "b4", "b5", "b6", "b7"] {
            let newcomer = enter_private(addr, key, name, None);
            // Before it has heard of anybody.
            let text = format!("hello from {name}");
            newcomer.typed.send(text.as_str().into()).await.unwrap();
            ann.log.wait(&format!("{name}: {text}")).await;
            newcomer.task.abort();
        }
    }

    #[tokio::test]
    async fn who_lacks_the_secret_is_told_also_if_nobody_says_anything() {
        let (addr, key, _server) = a_room().await;
        let ann = enter(addr, key, "ann", None);
        ann.log.wait("* ann is here").await;
        let ben = enter_private(addr, key, "ben", None);
        ben.log.wait("ann is here without the secret").await;
        ann.log.wait("your invite lacks its secret").await;
    }

    #[tokio::test]
    async fn a_restarted_server_that_numbers_people_anew_accuses_nobody() {
        let file = std::env::temp_dir().join(format!("velark-restart-{}.key", std::process::id()));
        let identity = velark_kit::stored_identity(&file).unwrap();
        let key = identity.public();
        let any = "127.0.0.1:0".parse().unwrap();
        let node = listen(any, identity).await.unwrap();
        let addr = node.local_addr();
        let server = tokio::spawn(serve(node, Log::default().say()));
        let server_at = Arc::new(Mutex::new(addr));
        let (through, cut) = relay_to(server_at.clone()).await;
        let (ben_through, _) = relay_to(server_at.clone()).await;
        let ann = enter_private(through, key, "ann", None);
        ann.log.wait("* ann is here").await;
        let ben = enter_private(ben_through, key, "ben", None);
        ann.log.wait("* ben is here").await;
        ben.log.wait("* ann is here").await;
        // Ben is back first, and gets the number that ann had.
        cut.store(true, Ordering::Relaxed);
        server.abort();
        let _ = server.await;
        sleep(Duration::from_millis(300)).await;
        let identity = velark_kit::stored_identity(&file).unwrap();
        // Another test may have taken the port of before.
        let node = listen(any, identity).await.unwrap();
        *server_at.lock().unwrap() = node.local_addr();
        std::fs::remove_file(&file).unwrap();
        tokio::spawn(serve(node, Log::default().say()));
        ben.log.wait("back in the room").await;
        sleep(Duration::from_millis(500)).await;
        cut.store(false, Ordering::Relaxed);
        ann.log.wait("back in the room").await;
        ben.typed.send("there you are".into()).await.unwrap();
        ann.log.wait("ben: there you are").await;
        ann.typed.send("here I am".into()).await.unwrap();
        ben.log.wait("ann: here I am").await;
        for person in [&ann, &ben] {
            let log = person.log.0.lock().unwrap();
            let wrong = |l: &&String| l.contains("posing") || l.contains("member ");
            assert_eq!(log.iter().find(wrong), None, "{log:?}");
        }
    }

    /// Say that the key is held, as a program does, until the task is aborted.
    fn hold(person: &Person) -> JoinHandle<()> {
        let typed = person.typed.clone();
        tokio::spawn(async move {
            while typed.send(Wish::Talk(true)).await.is_ok() {
                sleep(Duration::from_millis(100)).await;
            }
        })
    }

    /// How loud the tone of 400 Hz arrives, after what was on its way is through.
    async fn loudness(listener: &Person) -> f32 {
        sleep(Duration::from_millis(700)).await;
        listener.listen([400.0, 1000.0]).await;
        listener.listen([400.0, 1000.0]).await.0[0]
    }

    #[tokio::test]
    async fn with_push_to_talk_nothing_goes_out_unless_the_key_is_held() {
        let (addr, key, _server) = a_room().await;
        let ann = enter_with(addr, key, "ann", Some(400.0), true, true, None);
        let ben = enter(addr, key, "ben", None);
        ben.log.wait("* ann is here").await;
        ann.log.wait("* ben is here").await;
        assert!(loudness(&ben).await < 0.01, "heard without the key");

        let held = hold(&ann);
        ben.hears([true, false]).await;

        // Muted, the key does nothing; unmuted while still held, it works again.
        ann.typed.send(Wish::Mute).await.unwrap();
        ann.log.wait("microphone is off").await;
        assert!(loudness(&ben).await < 0.01, "heard while muted");
        ann.typed.send(Wish::Mute).await.unwrap();
        ben.hears([true, false]).await;

        held.abort();
        ann.typed.send(Wish::Talk(false)).await.unwrap();
        assert!(loudness(&ben).await < 0.01, "heard after letting go");

        // Muting and unmuting with the key up opens nothing.
        ann.typed.send(Wish::Mute).await.unwrap();
        ann.typed.send(Wish::Mute).await.unwrap();
        assert!(loudness(&ben).await < 0.01, "unmute opened it");

        // Pressed, and the release never comes.
        ann.typed.send(Wish::Talk(true)).await.unwrap();
        assert!(loudness(&ben).await < 0.01, "stuck open");
    }

    /// A room that writes down what it is given to pass on.
    async fn a_curious_room() -> (SocketAddr, PublicKey, Arc<Mutex<Vec<u8>>>) {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let addr = "127.0.0.1:0".parse().unwrap();
        let mut node = listen(addr, identity).await.unwrap();
        let addr = node.local_addr();
        let seen = Arc::new(Mutex::new(vec![]));
        let notes = seen.clone();
        tokio::spawn(async move {
            while let Ok(event) = node.next().await {
                match event {
                    Event::JoinRequest(ask) => {
                        let name = ask.ticket().to_vec();
                        let (room, member) = ask.accept().await.unwrap();
                        if name != b"spy" {
                            room.set(member.get(), &name).await.unwrap();
                        }
                    }
                    Event::Message { room, from, body } => {
                        notes.lock().unwrap().extend(&body);
                        room.send_to_others(from, &body).await.unwrap();
                    }
                    _ => {}
                }
            }
        });
        (addr, key, seen)
    }

    #[tokio::test]
    async fn a_room_cannot_fill_the_list_of_people_without_end() {
        let identity = Identity::generate().unwrap();
        let key = identity.public();
        let mut node = listen("127.0.0.1:0".parse().unwrap(), identity)
            .await
            .unwrap();
        let addr = node.local_addr();
        tokio::spawn(async move {
            while let Ok(event) = node.next().await {
                if let Event::JoinRequest(ask) = event {
                    let (room, _) = ask.accept().await.unwrap();
                    for n in 0..MOST_PEOPLE as u32 + 200 {
                        room.set(1000 + n, format!("g{n}").as_bytes())
                            .await
                            .unwrap();
                    }
                }
            }
        });
        let ann = enter(addr, key, "ann", None);
        ann.log.wait("* g511 is here").await;
        sleep(Duration::from_secs(1)).await;
        let log = ann.log.0.lock().unwrap();
        let told = log.iter().filter(|l| l.ends_with(" is here")).count();
        assert_eq!(told, MOST_PEOPLE);
    }

    #[tokio::test]
    async fn somebody_whom_the_room_hides_is_told_of() {
        let (addr, key, _) = a_curious_room().await;
        let ann = enter_private(addr, key, "ann", None);
        ann.log.wait("* ann is here").await;
        let ben = enter_private(addr, key, "ben", None);
        ann.log.wait("* ben is here").await;
        let _spy = enter_private(addr, key, "spy", None);
        for person in [&ann, &ben] {
            person.log.wait("not on the list").await;
        }
        // Once, and nobody else is suspected.
        ann.typed.send("who is there?".into()).await.unwrap();
        ben.log.wait("ann: who is there?").await;
        let log = ann.log.0.lock().unwrap();
        let told = log.iter().filter(|l| l.contains("not on the list"));
        assert_eq!(told.count(), 1, "{log:?}");
    }

    #[tokio::test]
    async fn those_who_stay_go_on_talking_when_somebody_leaves() {
        let (addr, key, _server) = a_room().await;
        let ann = enter_private(addr, key, "ann", None);
        ann.log.wait("* ann is here").await;
        let ben = enter_private(addr, key, "ben", None);
        ben.log.wait("* ann is here").await;
        for round in ["first", "second", "third"] {
            let mia = enter_private(addr, key, "mia", None);
            mia.log.wait("* ben is here").await;
            drop(mia);
            ann.typed
                .send(Wish::Say(format!("{round} of ann")))
                .await
                .unwrap();
            ben.typed
                .send(Wish::Say(format!("{round} of ben")))
                .await
                .unwrap();
            ben.log.wait(&format!("ann: {round} of ann")).await;
            ann.log.wait(&format!("ben: {round} of ben")).await;
        }
        for person in [&ann, &ben] {
            let log = person.log.0.lock().unwrap();
            let wrong = |l: &&String| l.contains("held back") || l.contains("not on the list");
            assert_eq!(log.iter().find(wrong), None);
        }
    }

    #[tokio::test]
    async fn a_message_too_long_to_send_is_given_back() {
        let (addr, key, _server) = a_room().await;
        let ann = enter_private(addr, key, "ann", None);
        ann.log.wait("* ann is here").await;
        let ben = enter_private(addr, key, "ben", None);
        ben.log.wait("* ann is here").await;
        ann.typed
            .send("x".repeat(MOST_TEXT + 1).as_str().into())
            .await
            .unwrap();
        ann.typed
            .send("y".repeat(MOST_TEXT).as_str().into())
            .await
            .unwrap();
        ben.log.wait("ann: y").await;
        let log = ben.log.0.lock().unwrap();
        assert!(!log.iter().any(|l| l.contains("held back")), "{log:?}");
    }

    #[tokio::test]
    async fn in_a_private_room_people_understand_each_other_and_the_room_does_not() {
        let (addr, key, seen) = a_curious_room().await;
        let ann = enter_private(addr, key, "ann", Some(400.0));
        ann.log.wait("person to person").await;
        // Said to nobody, and before ben came.
        ann.typed.send("anybody here?".into()).await.unwrap();
        ann.log.wait("* ann is here").await;
        let ben = enter_private(addr, key, "ben", Some(1000.0));
        ben.log.wait("* ann is here").await;
        // At once, while the keys are still on their way.
        ben.typed
            .send("the treasure is under the oak".into())
            .await
            .unwrap();
        ann.log.wait("ben: the treasure is under the oak").await;
        ann.typed.send("on my way".into()).await.unwrap();
        ben.log.wait("ann: on my way").await;
        sleep(Duration::from_millis(500)).await;
        tokio::join!(ann.hears([false, true]), ben.hears([true, false]));
        let seen = seen.lock().unwrap();
        for word in ["treasure", "on my way", "anybody"] {
            assert!(!seen.windows(word.len()).any(|w| w == word.as_bytes()));
        }
        assert!(
            !ben.log
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("anybody"))
        );
    }

    #[tokio::test]
    async fn who_lacks_the_secret_hears_nothing_and_everybody_is_told() {
        let (addr, key, _server) = a_room().await;
        let ann = enter_private(addr, key, "ann", Some(400.0));
        ann.log.wait("* ann is here").await;
        let ben = enter(addr, key, "ben", Some(1000.0));
        ben.log.wait("up to the computer with the room").await;
        ben.log.wait("your invite lacks its secret").await;
        ann.typed.send("for friends only".into()).await.unwrap();
        ann.log.wait("* ben is here without the secret").await;
        ben.typed.send("let me in".into()).await.unwrap();
        // Somebody else who has it, and is heard as ever.
        let mia = enter_private(addr, key, "mia", None);
        mia.log.wait("* ann is here").await;
        ann.typed.send("hello mia".into()).await.unwrap();
        mia.log.wait("ann: hello mia").await;
        let tones = [400.0, 1000.0];
        let (a, b) = tokio::join!(ann.listen(tones), ben.listen(tones));
        assert!(a.1 < 0.001 && b.1 < 0.001, "{a:?} {b:?}");
        mia.hears([true, false]).await;
        for person in [&ann, &ben, &mia] {
            let log = person.log.0.lock().unwrap();
            let bad = |l: &&String| l.contains("friends only") || l.contains("let me in");
            assert_eq!(log.iter().find(bad), None);
            let named = |l: &&String| l.contains("without the secret");
            assert!(log.iter().filter(named).count() <= 1);
        }
    }

    #[tokio::test]
    async fn a_private_room_is_private_again_after_a_lost_connection() {
        let (addr, key, seen) = a_curious_room().await;
        let (through, cut) = relay(addr).await;
        let ann = enter_private(through, key, "ann", Some(400.0));
        let ben = enter_private(addr, key, "ben", None);
        ann.log.wait("* ben is here").await;
        ben.log.wait("* ann is here").await;
        cut.store(true, Ordering::Relaxed);
        ann.log.wait("lost the server").await;
        ann.typed.send("into the void".into()).await.unwrap();
        ann.log.wait("* not sent").await;
        cut.store(false, Ordering::Relaxed);
        ann.log.wait("back in the room").await;
        ann.typed.send("here again".into()).await.unwrap();
        ben.log.wait("ann: here again").await;
        ben.typed.send("welcome back".into()).await.unwrap();
        ann.log.wait("ben: welcome back").await;
        ben.hears([true, false]).await;
        let seen = seen.lock().unwrap();
        for word in ["void", "again", "welcome"] {
            assert!(!seen.windows(word.len()).any(|w| w == word.as_bytes()));
        }
    }

    /// Passes packets between one client and the server, until it is cut.
    async fn relay(server: SocketAddr) -> (SocketAddr, Arc<AtomicBool>) {
        relay_to(Arc::new(Mutex::new(server))).await
    }
    /// The same to a server that may move.
    async fn relay_to(server: Arc<Mutex<SocketAddr>>) -> (SocketAddr, Arc<AtomicBool>) {
        let near = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let far = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = near.local_addr().unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let is_cut = cut.clone();
        tokio::spawn(async move {
            let mut client = None;
            let (mut up, mut down) = ([0; 2048], [0; 2048]);
            loop {
                tokio::select! {
                    Ok((n, from)) = near.recv_from(&mut up) => {
                        client = Some(from);
                        if !is_cut.load(Ordering::Relaxed) {
                            let to = *server.lock().unwrap();
                            let _ = far.send_to(&up[..n], to).await;
                        }
                    }
                    Ok((n, _)) = far.recv_from(&mut down) => {
                        if let Some(client) = client
                            && !is_cut.load(Ordering::Relaxed)
                        {
                            let _ = near.send_to(&down[..n], client).await;
                        }
                    }
                }
            }
        });
        (addr, cut)
    }

    #[tokio::test]
    async fn coming_back_after_a_lost_connection_opens_no_microphone() {
        let (addr, key, _server) = a_room().await;
        let (through, cut) = relay(addr).await;
        let ann = enter_with(through, key, "ann", Some(400.0), true, true, None);
        let ben = enter(addr, key, "ben", None);
        ann.log.wait("* ben is here").await;
        let held = hold(&ann);
        ben.hears([true, false]).await;

        // Let go while the connection is down.
        cut.store(true, Ordering::Relaxed);
        ann.log.wait("lost the server").await;
        held.abort();
        ann.typed.send(Wish::Talk(false)).await.unwrap();
        cut.store(false, Ordering::Relaxed);
        ann.log.wait("back in the room").await;
        assert!(loudness(&ben).await < 0.01, "heard after coming back");

        let held = hold(&ann);
        ben.hears([true, false]).await;
        held.abort();
    }
}
