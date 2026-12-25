//! Sending files. Somebody offers one, and it goes to each who asks for it.
//!
//! This part decides, and neither waits nor touches a disk: threads do that, and say so by
//! `Disk`. What is to be sent and told piles up in `out`.
use crate::{chat::News, private::ALL};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc as std_mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::mpsc::UnboundedSender;

/// The largest file, 1 GiB.
const LARGEST: u64 = 1 << 30;
/// How much of a file goes into one message. Voice and chat wait behind it, so it is short:
/// 33 ms on a line of 1 Mbit/s.
const CHUNK: u64 = 4 << 10;
/// How much may be on the way for one who gets a file.
const LEAST_WINDOW: u64 = CHUNK;
const FIRST_WINDOW: u64 = 2 * CHUNK;
/// Who gets a file says how much it takes. Those before 0.9.0 take this and do not say so.
const USUAL_WINDOW: u64 = 64 * CHUNK;
/// Enough for 36 Mbit/s at 100 ms.
const MOST_WINDOW: u64 = 112 * CHUNK;
/// And for all of them. At 512 KiB the kit makes us wait, and voice would wait too.
const MOST_ON_THE_WAY: u64 = MOST_WINDOW;
/// Reads that may be asked for and not heard of, also of transfers that are over. What the
/// disk has read waits in memory, and a new transfer is cheap to ask for.
const MOST_UNREAD: u64 = 2 * MOST_ON_THE_WAY / CHUNK;
/// What more than the shortest way may take before we slow down, and up to where we speed up.
/// Voice waits as long as that in a slow line, and is thrown away if it comes 150 ms late.
const LATE: Duration = Duration::from_millis(70);
const PROMPT: Duration = Duration::from_millis(35);
/// Files that may come at once, only one of them with `MOST_WINDOW`. A room puts out who is
/// 1 MiB behind.
const MOST_COMING: usize = 2;
/// Files that may go out at once, to all.
const MOST_GOING: usize = 64;
/// How long somebody may take nothing of what is on the way to them. It holds up the others.
const STALLED: Duration = Duration::from_secs(30);
/// How long to wait for more of a file. Longer, so that waiting behind a stalled one is fine.
const SILENT: Duration = Duration::from_secs(60);
/// Offers kept, of each member and of ours.
const MOST_OFFERS: usize = 16;
/// The longest name in bytes.
const LONGEST_NAME: usize = 120;
/// How long leaving waits for half a file to be deleted. A disk may hang.
const TIDYING: Duration = Duration::from_secs(2);
/// How often to tell how far a file is.
const TELL_EVERY: Duration = Duration::from_millis(100);

/// What the programs say to each other. `id` is a number of who offers the file, and `run` one
/// of who gets it: a new one each time, so that nothing late gets into the next try.
#[derive(Debug, Clone, PartialEq)]
enum Message {
    Offer {
        id: u32,
        size: u64,
        name: String,
    },
    Want {
        id: u32,
        run: u32,
        /// How much may be on the way.
        room: u32,
    },
    Data {
        run: u32,
        at: u64,
        bytes: Vec<u8>,
    },
    /// So much is on the disk.
    Have {
        run: u32,
        upto: u64,
    },
    /// From who offered it: there is no more of it.
    Gone {
        id: u32,
    },
    /// From who wanted it: no more of it, please.
    Enough {
        run: u32,
    },
}
impl Message {
    fn write(&self) -> Vec<u8> {
        let room;
        let (kind, id, number, rest): (u8, u32, Option<u64>, &[u8]) = match self {
            Self::Offer { id, size, name } => (1, *id, Some(*size), name.as_bytes()),
            Self::Want {
                id,
                run,
                room: most,
            } => {
                room = most.to_be_bytes();
                (2, *id, Some(u64::from(*run)), &room)
            }
            Self::Data { run, at, bytes } => (3, *run, Some(*at), bytes),
            Self::Have { run, upto } => (4, *run, Some(*upto), &[]),
            Self::Gone { id } => (5, *id, None, &[]),
            Self::Enough { run } => (6, *run, None, &[]),
        };
        let mut out = Vec::with_capacity(13 + rest.len());
        out.push(kind);
        out.extend(id.to_be_bytes());
        out.extend(number.map(u64::to_be_bytes).into_iter().flatten());
        out.extend(rest);
        out
    }
    fn read(body: &[u8]) -> Option<Self> {
        let (&kind, rest) = body.split_first()?;
        let (id, rest) = rest.split_first_chunk()?;
        let id = u32::from_be_bytes(*id);
        match kind {
            5 => return Some(Self::Gone { id }),
            6 => return Some(Self::Enough { run: id }),
            _ => {}
        }
        let (number, rest) = rest.split_first_chunk()?;
        let number = u64::from_be_bytes(*number);
        Some(match kind {
            1 => Self::Offer {
                id,
                size: number,
                name: String::from_utf8_lossy(rest).into_owned(),
            },
            2 => Self::Want {
                id,
                run: number.try_into().ok()?,
                room: match rest.first_chunk() {
                    Some(room) => u32::from_be_bytes(*room),
                    None => USUAL_WINDOW as u32,
                },
            },
            3 => Self::Data {
                run: id,
                at: number,
                bytes: rest.to_vec(),
            },
            4 => Self::Have {
                run: id,
                upto: number,
            },
            _ => return None,
        })
    }
}

/// What a thread at the disk has done. `run` says for which transfer.
#[derive(Debug)]
pub enum Disk {
    /// A file that we want to offer.
    Looked {
        /// How often the connection had been lost when it was wanted.
        lost: u32,
        path: PathBuf,
        found: Result<(u64, Option<SystemTime>), String>,
    },
    Read {
        run: u32,
        bytes: Result<Vec<u8>, String>,
    },
    /// There is a place for the file.
    Ready {
        run: u32,
    },
    Wrote {
        run: u32,
        upto: u64,
    },
    /// All of it.
    Saved {
        run: u32,
        path: PathBuf,
    },
    Failed {
        run: u32,
        why: String,
    },
}

#[derive(Debug, PartialEq)]
pub enum Out {
    /// To this member or to `ALL`.
    Send(u32, Vec<u8>),
    Tell(News),
}

struct Ours {
    path: PathBuf,
    name: String,
    size: u64,
    changed: Option<SystemTime>,
}

struct Theirs {
    member: u32,
    id: u32,
    name: String,
    size: u64,
    coming: Option<Coming>,
}

struct Coming {
    run: u32,
    /// How much we take that is not on the disk yet.
    room: u64,
    received: u64,
    written: u64,
    told: Instant,
    /// When something of it last came or was written.
    moved: Instant,
    /// Dropped to give up.
    writer: std_mpsc::Sender<Vec<u8>>,
}

struct Going {
    run: u32,
    to: u32,
    id: u32,
    /// Their `run`.
    theirs: u32,
    size: u64,
    /// What the disk was asked for, what was sent, and what they have.
    asked: u64,
    sent: u64,
    had: u64,
    /// Up to where, and when it was sent.
    under_way: VecDeque<(u64, Instant)>,
    /// When they last took something, or something was put on an empty way.
    moved: Instant,
    pace: Pace,
    reader: std_mpsc::Sender<()>,
}

impl Going {
    fn stalls(&self) -> Option<Instant> {
        (self.asked > self.had).then(|| self.moved + STALLED)
    }
}
impl Theirs {
    fn falls_silent(&self) -> Option<Instant> {
        // With all of it here, only the disk is waited for.
        let coming = self.coming.as_ref().filter(|c| c.received < self.size);
        coming.map(|c| c.moved + SILENT)
    }
}

/// How much may be on the way. As long as it takes no longer than the way itself, more. Voice
/// goes first at each computer, but not in what a slow line has already taken.
struct Pace {
    window: u64,
    most: u64,
    shortest: Duration,
    /// Judged again once this much has arrived, so that each change shows.
    next: u64,
    /// Whether to double what is on the way, until the line is full for the first time.
    starting: bool,
}
impl Pace {
    fn new(most: u64) -> Self {
        Self {
            window: FIRST_WINDOW,
            most: most.clamp(FIRST_WINDOW, MOST_WINDOW),
            shortest: Duration::MAX,
            // The last of the first ones, which has waited behind the others.
            next: FIRST_WINDOW,
            starting: true,
        }
    }
    fn arrived(&mut self, took: Duration, had: u64, sent: u64) {
        self.shortest = self.shortest.min(took);
        if had < self.next {
            return;
        }
        let extra = took - self.shortest;
        let step = match self.starting {
            true => self.window,
            // Or a wide one would take minutes on a long way.
            false => CHUNK.max(self.window / 16),
        };
        self.starting &= extra < PROMPT;
        if extra > LATE {
            self.window = (self.window / 2).max(LEAST_WINDOW);
        } else if extra < PROMPT {
            self.window = (self.window + step).min(self.most);
        } else {
            return;
        }
        // One that is sent from now on, with all the others of the new window before it.
        self.next = (had + self.window).max(sent + 1);
    }
}

pub struct Files {
    /// Numbers for the user, for our offers and for transfers. None is used twice.
    last: u32,
    /// How often the connection was lost.
    lost: u32,
    ours: BTreeMap<u32, Ours>,
    theirs: BTreeMap<u32, Theirs>,
    /// Transfers that are over for the others, but of which all is here and is being saved:
    /// `run` and our number.
    finishing: BTreeMap<u32, u32>,
    going: VecDeque<Going>,
    unread: u64,
    /// Each thread that writes holds one, so that we can wait for them at the end.
    writing: std_mpsc::Sender<()>,
    written: std_mpsc::Receiver<()>,
    disk: UnboundedSender<Disk>,
    out: Vec<Out>,
}
impl Files {
    pub fn new(disk: UnboundedSender<Disk>) -> Self {
        let (writing, written) = std_mpsc::channel();
        Self {
            writing,
            written,
            last: 0,
            lost: 0,
            ours: BTreeMap::new(),
            theirs: BTreeMap::new(),
            finishing: BTreeMap::new(),
            going: VecDeque::new(),
            unread: 0,
            disk,
            out: vec![],
        }
    }
    /// What there is to send and to tell.
    pub fn take_out(&mut self) -> Vec<Out> {
        std::mem::take(&mut self.out)
    }

    fn number(&mut self) -> u32 {
        self.last += 1;
        self.last
    }
    fn send(&mut self, to: u32, message: &Message) {
        self.out.push(Out::Send(to, message.write()));
    }
    fn tell(&mut self, news: News) {
        self.out.push(Out::Tell(news));
    }
    fn note(&mut self, text: String) {
        self.tell(News::Note(text));
    }
    fn over(&mut self, number: u32, why: impl Into<String>, gone: bool) {
        let why = why.into();
        self.tell(News::FileOver { number, why, gone });
    }

    // ---- what the user wants ----

    /// Offer it, once the disk has been asked.
    pub fn look_at(&self, path: PathBuf) {
        let (disk, lost) = (self.disk.clone(), self.lost);
        thread::spawn(move || {
            let found = look(&path);
            let _ = disk.send(Disk::Looked { lost, path, found });
        });
    }

    pub fn get(&mut self, number: u32, folder: PathBuf) {
        let run = self.number();
        let others = self.theirs.values().filter_map(|t| t.coming.as_ref());
        let (coming, spoken_for) = others.fold((0, false), |(n, most), c| {
            (n + 1, most || c.room > USUAL_WINDOW)
        });
        let Some(theirs) = self.theirs.get_mut(&number) else {
            self.over(number, "it is no longer offered", true);
            return;
        };
        if theirs.coming.is_some() {
            return;
        }
        if coming >= MOST_COMING {
            let why = format!("{MOST_COMING} files are coming already. Try again after them");
            self.over(number, why, false);
            return;
        }
        let (writer, chunks) = std_mpsc::channel();
        let (disk, name, size) = (self.disk.clone(), theirs.name.clone(), theirs.size);
        let writing = self.writing.clone();
        thread::spawn(move || {
            let _writing = writing;
            let done = match save(&folder, &name, size, run, &chunks, &disk) {
                Ok(Some(path)) => Disk::Saved { run, path },
                // Nobody waits for it any more.
                Ok(None) => return,
                Err(e) => Disk::Failed {
                    run,
                    why: e.to_string(),
                },
            };
            let _ = disk.send(done);
        });
        theirs.coming = Some(Coming {
            run,
            room: if spoken_for {
                USUAL_WINDOW
            } else {
                MOST_WINDOW
            },
            received: 0,
            written: 0,
            told: Instant::now(),
            moved: Instant::now(),
            writer,
        });
    }

    /// Stop getting a file, or take back one of ours.
    pub fn stop(&mut self, number: u32) {
        if self.ours.contains_key(&number) {
            self.take_back(number, "you took it back");
        } else if self.theirs.get(&number).is_some_and(|t| t.coming.is_some()) {
            self.give_up(number, "you stopped it");
        }
    }

    fn take_back(&mut self, number: u32, why: &str) {
        self.ours.remove(&number);
        self.going.retain(|going| going.id != number);
        self.send(ALL, &Message::Gone { id: number });
        self.over(number, why, true);
        self.pump();
    }

    fn give_up(&mut self, number: u32, why: impl Into<String>) {
        if let Some(theirs) = self.theirs.get_mut(&number)
            && let Some(run) = theirs.coming.as_ref().map(|c| c.run)
        {
            let member = theirs.member;
            self.finish(number);
            if let Some(theirs) = self.theirs.get_mut(&number) {
                theirs.coming = None;
            }
            self.send(member, &Message::Enough { run });
            self.over(number, why, false);
        }
    }

    /// If all of it is here, nothing stops the saving any more, and the user is told when it
    /// is done.
    fn finish(&mut self, number: u32) {
        let Some(theirs) = self.theirs.get(&number) else {
            return;
        };
        if let Some(coming) = theirs.coming.as_ref().filter(|c| c.received == theirs.size) {
            self.finishing.insert(coming.run, number);
        }
    }

    fn forget(&mut self, number: u32, why: impl Into<String>) {
        self.finish(number);
        self.theirs.remove(&number);
        self.over(number, why, true);
    }

    // ---- what the others say ----

    /// `name` is of who says it, as the user knows them.
    pub fn receive(&mut self, member: u32, name: &str, body: &[u8], now: Instant) {
        let Some(message) = Message::read(body) else {
            return;
        };
        match message {
            Message::Offer {
                id,
                size,
                name: file,
            } => self.offered(member, name, id, size, &file),
            Message::Want { id, run, room } => self.wanted(member, id, run, room),
            Message::Data { run, at, bytes } => self.came(member, run, at, bytes, now),
            Message::Have { run, upto } => self.arrived(member, name, run, upto, now),
            Message::Gone { id } => {
                if let Some(number) = self.theirs_of(member, id) {
                    self.forget(number, format!("{name} no longer offers it"));
                }
            }
            Message::Enough { run } => {
                self.going.retain(|g| (g.to, g.theirs) != (member, run));
                self.pump();
            }
        }
    }

    fn theirs_of(&self, member: u32, id: u32) -> Option<u32> {
        let same = |(_, t): &(&u32, &Theirs)| (t.member, t.id) == (member, id);
        self.theirs.iter().find(same).map(|(number, _)| *number)
    }

    fn offered(&mut self, member: u32, from: &str, id: u32, size: u64, name: &str) {
        if size == 0 || size > LARGEST || self.theirs_of(member, id).is_some() {
            return;
        }
        let of_them = || self.theirs.iter().filter(|(_, t)| t.member == member);
        if of_them().count() >= MOST_OFFERS {
            // Not one that is being fetched, so that nobody's offers push it out.
            let oldest = of_them().find(|(_, t)| t.coming.is_none());
            let Some(number) = oldest.map(|(number, _)| *number) else {
                return;
            };
            self.theirs.remove(&number);
            self.over(number, "newer ones took its place", true);
        }
        let (number, name) = (self.number(), safe_name(name));
        self.tell(News::Offered {
            number,
            from: from.into(),
            name: name.clone(),
            size,
        });
        let theirs = Theirs {
            member,
            id,
            name,
            size,
            coming: None,
        };
        self.theirs.insert(number, theirs);
    }

    fn wanted(&mut self, to: u32, id: u32, theirs: u32, room: u32) {
        // They have begun anew, and wait for nothing of before.
        self.going.retain(|g| (g.to, g.id) != (to, id));
        let Some(ours) = self.ours.get(&id).filter(|_| self.going.len() < MOST_GOING) else {
            self.send(to, &Message::Gone { id });
            return;
        };
        let (path, size, changed) = (ours.path.clone(), ours.size, ours.changed);
        let run = self.number();
        let (reader, asked) = std_mpsc::channel();
        let disk = self.disk.clone();
        thread::spawn(move || {
            let mut file = open(&path, size, changed);
            let mut left = size;
            while asked.recv().is_ok() {
                let mut bytes = vec![0; left.min(CHUNK) as usize];
                left -= bytes.len() as u64;
                let read = match &mut file {
                    Ok(file) => {
                        let read = file.read_exact(&mut bytes).map_err(|e| e.to_string());
                        // Or they would save a mix of before and after.
                        unchanged(file, size, changed).and(read)
                    }
                    Err(e) => Err(e.clone()),
                };
                // Each asking is answered, also after it has failed: they are counted.
                let bytes = read.map(|()| bytes);
                if disk.send(Disk::Read { run, bytes }).is_err() {
                    break;
                }
            }
        });
        self.going.push_back(Going {
            run,
            to,
            id,
            theirs,
            size,
            asked: 0,
            sent: 0,
            had: 0,
            under_way: VecDeque::new(),
            moved: Instant::now(),
            pace: Pace::new(room.into()),
            reader,
        });
        self.pump();
    }

    /// Read on where there is room on the way.
    fn pump(&mut self) {
        let mut on_the_way: u64 = self.going.iter().map(|g| g.asked - g.had).sum();
        // One after the other, so that all of them move.
        for _ in 0..self.going.len() {
            let Some(mut going) = self.going.pop_front() else {
                break;
            };
            while going.asked < going.size {
                let next = CHUNK.min(going.size - going.asked);
                let full = going.asked - going.had + next > going.pace.window;
                if full || on_the_way + next > MOST_ON_THE_WAY || self.unread >= MOST_UNREAD {
                    break;
                }
                if going.asked == going.had {
                    going.moved = Instant::now();
                }
                // If the thread is gone, it has said why.
                let _ = going.reader.send(());
                going.asked += next;
                on_the_way += next;
                self.unread += 1;
            }
            self.going.push_back(going);
        }
    }

    fn arrived(&mut self, member: u32, name: &str, run: u32, upto: u64, now: Instant) {
        let mine = |g: &Going| (g.to, g.theirs) == (member, run);
        let Some(at) = self.going.iter().position(mine) else {
            return;
        };
        let going = &mut self.going[at];
        if upto <= going.had || upto > going.sent {
            return;
        }
        let mut left = None;
        while let Some(&(end, sent)) = going.under_way.front()
            && end <= upto
        {
            going.under_way.pop_front();
            left = Some(sent);
        }
        going.had = upto;
        going.moved = now;
        if let Some(left) = left {
            let took = now.saturating_duration_since(left);
            going.pace.arrived(took, upto, going.sent);
        }
        if upto == going.size {
            let id = going.id;
            self.going.remove(at);
            if let Some(ours) = self.ours.get(&id) {
                let text = format!("* the file {} was saved by {name}", ours.name);
                self.note(text);
            }
        }
        self.pump();
    }

    fn came(&mut self, member: u32, run: u32, at: u64, bytes: Vec<u8>, now: Instant) {
        // Otherwise it was stopped, and this was on its way.
        let Some((number, theirs)) = self.coming(run).filter(|(_, t)| t.member == member) else {
            return;
        };
        let Some(coming) = &mut theirs.coming else {
            return;
        };
        let end = at.saturating_add(bytes.len() as u64);
        // Whoever sends more than we have asked for would fill the memory.
        let sound = at == coming.received && end > at && end <= theirs.size;
        if !sound || end - coming.written > coming.room {
            self.give_up(number, "what came was damaged");
            return;
        }
        coming.received = end;
        coming.moved = now;
        // If the thread is gone, it has said why.
        let _ = coming.writer.send(bytes);
    }

    // ---- what takes too long ----

    /// When to call `tick` next.
    pub fn next_tick(&self) -> Option<Instant> {
        let going = self.going.iter().filter_map(Going::stalls);
        let coming = self.theirs.values().filter_map(Theirs::falls_silent);
        going.chain(coming).min()
    }

    /// Give up what has not moved for too long, and say so.
    pub fn tick(&mut self, now: Instant) {
        let late = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        let silent = self.theirs.iter().filter(|(_, t)| late(t.falls_silent()));
        for number in silent.map(|(number, _)| *number).collect::<Vec<_>>() {
            self.give_up(number, "nothing more of it came for a minute");
        }
        let stalled = self.going.iter().filter(|g| late(g.stalls()));
        let stalled: Vec<(u32, u32)> = stalled.map(|g| (g.run, g.id)).collect();
        for (run, id) in stalled {
            self.going.retain(|g| g.run != run);
            if let Some(ours) = self.ours.get(&id) {
                let text = format!(
                    "* somebody takes nothing more of the file {}, so it is no longer sent \
                     to them. They can ask for it again.",
                    ours.name
                );
                self.note(text);
            }
        }
        self.pump();
    }

    /// Somebody is gone, and what they offered with them.
    pub fn left(&mut self, member: u32) {
        self.going.retain(|g| g.to != member);
        let theirs = self.theirs.iter().filter(|(_, t)| t.member == member);
        for number in theirs.map(|(number, _)| *number).collect::<Vec<_>>() {
            self.forget(number, "who offered it is gone");
        }
        self.pump();
    }

    /// The connection is lost. Everybody will have other numbers.
    pub fn clear(&mut self) {
        self.lost += 1;
        self.going.clear();
        for number in self.theirs.keys().copied().collect::<Vec<_>>() {
            self.forget(
                number,
                "the connection was lost. It has to be offered again",
            );
        }
        for number in std::mem::take(&mut self.ours).into_keys() {
            self.over(number, "the connection was lost. Offer it again", true);
        }
    }

    // ---- what the disk says ----

    fn coming(&mut self, run: u32) -> Option<(u32, &mut Theirs)> {
        let mine = |t: &Theirs| t.coming.as_ref().is_some_and(|c| c.run == run);
        let mut all = self.theirs.iter_mut();
        all.find(|(_, t)| mine(t)).map(|(number, t)| (*number, t))
    }

    /// `me` is our name.
    pub fn disk(&mut self, done: Disk, me: &str, now: Instant) {
        match done {
            Disk::Looked { lost, path, found } if lost == self.lost => self.looked(path, found, me),
            // The others are not who they were, and may not have been told of it.
            Disk::Looked { .. } => {
                self.note("* the connection was lost, so offer the file again".into());
            }
            Disk::Read { run, bytes } => self.read(run, bytes, now),
            Disk::Ready { run } => {
                if let Some((_, theirs)) = self.coming(run) {
                    let (member, id) = (theirs.member, theirs.id);
                    let room = theirs.coming.as_ref().map_or(0, |c| c.room) as u32;
                    self.send(member, &Message::Want { id, run, room });
                }
            }
            Disk::Wrote { run, upto } => {
                let Some((number, theirs)) = self.coming(run) else {
                    return;
                };
                let (member, size) = (theirs.member, theirs.size);
                let Some(coming) = &mut theirs.coming else {
                    return;
                };
                coming.written = upto;
                coming.moved = now;
                let tell = now.saturating_duration_since(coming.told) >= TELL_EVERY;
                if tell {
                    coming.told = now;
                }
                self.send(member, &Message::Have { run, upto });
                if tell {
                    let done = upto;
                    self.tell(News::FileMoves { number, done, size });
                }
            }
            Disk::Saved { run, path } => {
                if let Some((number, theirs)) = self.coming(run) {
                    theirs.coming = None;
                    let (member, upto) = (theirs.member, theirs.size);
                    // Only now, so that they are not told too early.
                    self.send(member, &Message::Have { run, upto });
                    self.tell(News::Saved { number, path });
                } else if let Some(number) = self.finishing.remove(&run) {
                    // It was said to be over, but here it is.
                    self.tell(News::Saved { number, path });
                }
            }
            Disk::Failed { run, why } => {
                self.finishing.remove(&run);
                if let Some((number, _)) = self.coming(run) {
                    self.give_up(number, format!("it could not be saved: {why}"));
                }
            }
        }
    }

    fn looked(
        &mut self,
        path: PathBuf,
        found: Result<(u64, Option<SystemTime>), String>,
        me: &str,
    ) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let name = safe_name(&name);
        let (size, changed) = match found {
            Ok(found) => found,
            Err(why) => {
                self.note(format!("* the file {name} was not offered: {why}"));
                return;
            }
        };
        if self.ours.len() >= MOST_OFFERS
            && let Some(&oldest) = self.ours.keys().next()
        {
            self.take_back(oldest, "newer ones took its place");
        }
        let id = self.number();
        let offer = Message::Offer {
            id,
            size,
            name: name.clone(),
        };
        self.send(ALL, &offer);
        self.tell(News::Offered {
            number: id,
            from: me.into(),
            name: name.clone(),
            size,
        });
        let ours = Ours {
            path,
            name,
            size,
            changed,
        };
        self.ours.insert(id, ours);
    }

    fn read(&mut self, run: u32, bytes: Result<Vec<u8>, String>, now: Instant) {
        self.unread -= 1;
        let Some(at) = self.going.iter().position(|g| g.run == run) else {
            // There may be room for the others now.
            self.pump();
            return;
        };
        let going = &mut self.going[at];
        let (to, id, theirs) = (going.to, going.id, going.theirs);
        match bytes {
            Ok(bytes) => {
                let at = going.sent;
                going.sent += bytes.len() as u64;
                going.under_way.push_back((going.sent, now));
                let data = Message::Data {
                    run: theirs,
                    at,
                    bytes,
                };
                self.send(to, &data);
            }
            // It fails for everybody else too.
            Err(why) => {
                self.going.retain(|g| g.id != id);
                self.ours.remove(&id);
                self.send(ALL, &Message::Gone { id });
                self.over(id, format!("it could not be read: {why}"), true);
                self.pump();
            }
        }
    }
}

/// A program that ends would take the threads with it, and half a file would stay.
impl Drop for Files {
    fn drop(&mut self) {
        // Each then deletes what it has, and ends.
        self.theirs.clear();
        self.writing = std_mpsc::channel().0;
        let _ = self.written.recv_timeout(TIDYING);
    }
}

// ---- the threads ----

fn look(path: &Path) -> Result<(u64, Option<SystemTime>), String> {
    let about = fs::metadata(path).map_err(|e| e.to_string())?;
    match about.len() {
        _ if !about.is_file() => Err("it is not a file. Pack a folder into one first".into()),
        0 => Err("it is empty".into()),
        size if size > LARGEST => Err(format!(
            "it is larger than {}, which is the most",
            size_text(LARGEST)
        )),
        size => Ok((size, about.modified().ok())),
    }
}

/// The file as it was when it was offered.
fn open(path: &Path, size: u64, changed: Option<SystemTime>) -> Result<File, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    unchanged(&file, size, changed)?;
    Ok(file)
}

fn unchanged(file: &File, size: u64, changed: Option<SystemTime>) -> Result<(), String> {
    let about = file.metadata().map_err(|e| e.to_string())?;
    if about.len() != size || about.modified().ok() != changed {
        return Err("it has changed since".into());
    }
    Ok(())
}

/// The empty file that keeps a name for us, and the one that is written beside it. Both are
/// deleted unless all is done.
struct Unfinished {
    path: PathBuf,
    part: PathBuf,
    done: bool,
}
impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.done {
            let _ = fs::remove_file(&self.part);
            // Not if somebody has put something of their own there meanwhile.
            if is_empty(&self.path) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

fn is_empty(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|about| about.is_file() && about.len() == 0)
}

/// Writes what comes to a new file. Nothing if nobody waits for it any more.
fn save(
    folder: &Path,
    name: &str,
    size: u64,
    run: u32,
    chunks: &std_mpsc::Receiver<Vec<u8>>,
    disk: &UnboundedSender<Disk>,
) -> io::Result<Option<PathBuf>> {
    fs::create_dir_all(folder)?;
    // Closed before `unfinished` deletes it.
    let (mut unfinished, mut file) = reserve(folder, name)?;
    mark_as_foreign(&unfinished.part);
    let _ = disk.send(Disk::Ready { run });
    let mut upto = 0;
    while upto < size {
        let Ok(bytes) = chunks.recv() else {
            return Ok(None);
        };
        file.write_all(&bytes)?;
        upto += bytes.len() as u64;
        if upto < size {
            let _ = disk.send(Disk::Wrote { run, upto });
        }
    }
    file.sync_all()?;
    drop(file);
    // Over the empty file that keeps the name for us, so never over another. If it is no
    // longer that, another name is taken.
    let mut other = None;
    if !is_empty(&unfinished.path) {
        let (taken, _) = reserve(folder, name)?;
        // Only the name is wanted: ours is written already.
        let _ = fs::remove_file(&taken.part);
        other = Some(taken);
    }
    let path = other.as_ref().map_or(&unfinished.path, |o| &o.path).clone();
    fs::rename(&unfinished.part, &path)?;
    unfinished.done = true;
    if let Some(other) = &mut other {
        other.done = true;
    }
    Ok(Some(path))
}

/// Takes this name, or one with a number if there is a file or half of one already.
fn reserve(folder: &Path, name: &str) -> io::Result<(Unfinished, File)> {
    let (stem, end) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    let new = |path: &Path| OpenOptions::new().write(true).create_new(true).open(path);
    // Windows says that access is denied for a name whose file is just being deleted.
    let taken = |e: &io::Error| {
        use io::ErrorKind::{AlreadyExists, PermissionDenied};
        matches!(e.kind(), AlreadyExists | PermissionDenied)
    };
    let mut nth = 1;
    loop {
        let path = folder.join(match nth {
            1 => name.to_owned(),
            nth => format!("{stem} ({nth}){end}"),
        });
        let mut part = path.clone().into_os_string();
        part.push(".part");
        let part = PathBuf::from(part);
        let made = new(&path).and_then(|_| match new(&part) {
            Ok(file) => Ok(file),
            Err(e) => {
                let _ = fs::remove_file(&path);
                Err(e)
            }
        });
        match made {
            Ok(file) => {
                let done = false;
                return Ok((Unfinished { path, part, done }, file));
            }
            Err(e) if taken(&e) && nth < 1000 => nth += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Windows then warns before it runs a program that came from somebody else, as it does for
/// what a browser saves. Not every disk can keep that.
fn mark_as_foreign(path: &Path) {
    if cfg!(windows) {
        let mut mark = path.as_os_str().to_owned();
        mark.push(":Zone.Identifier");
        let _ = fs::write(mark, "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
}

/// A name that stays in its folder and works on every system, whatever somebody sent.
fn safe_name(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut safe: String = crate::chat::clean(name.as_bytes())
        .chars()
        // Invisible ones make two names look the same. Joiners and selectors are part of
        // emoji and of some scripts.
        .filter(|&c| {
            matches!(c, '\u{200c}' | '\u{200d}' | '\u{fe0e}' | '\u{fe0f}')
                || !crate::chat::unseen(c)
        })
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_whitespace() => ' ',
            c => c,
        })
        .collect();
    // Many spaces would push the kind of file out of sight.
    safe = safe
        .split(' ')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    // Windows drops these, and what is left could be another kind of file.
    let kept = safe.trim_end_matches(['.', ' ']).len();
    safe.truncate(kept);
    if safe.len() > LONGEST_NAME {
        // What kind of file it is stays visible.
        let end = safe.rfind('.').filter(|dot| safe.len() - dot <= 20);
        let end = safe.split_off(end.unwrap_or(safe.len()));
        let mut length = LONGEST_NAME - end.len();
        while !safe.is_char_boundary(length) {
            length -= 1;
        }
        safe.truncate(length);
        safe.truncate(safe.trim_end_matches([' ']).len());
        safe += &end;
        safe.truncate(safe.trim_end_matches(['.', ' ']).len());
    }
    // Names of devices on Windows, with any ending.
    let stem = safe.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    let numbered = ["COM", "LPT"].iter().any(|d| {
        let rest = stem.strip_prefix(d);
        rest.is_some_and(|rest| rest.chars().count() == 1)
    });
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    );
    // One that begins with a dot is hidden on the others, and an empty one is none.
    if numbered || device || safe.is_empty() || safe.starts_with('.') {
        safe.insert(0, '_');
    }
    safe
}

/// How large it is, for people.
pub fn size_text(bytes: u64) -> String {
    match bytes {
        0..1000 => format!("{bytes} bytes"),
        1000..1_000_000 => format!("{:.0} kB", bytes as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

#[cfg(test)]
mod tests;
