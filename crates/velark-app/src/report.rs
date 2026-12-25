//! What happened in a call, for whoever looks for the reason when one goes wrong. The user
//! copies it and sends it by themselves. It holds no names, messages, invites or addresses.
use std::{
    collections::VecDeque,
    fmt::Write,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};
use velark_voice::{
    chat::{Grade, Health, News},
    session::Devices,
};

/// The most lines kept. The oldest go first, but never how the call began.
const LINES: usize = 200;
const BEGINNING: usize = 40;

/// Notes that may be repeated, by how they begin. All others could name somebody.
const TELLING: [&str; 21] = [
    "* sound:",
    "* no speakers",
    "* no microphone",
    "* lost your",
    "* found your",
    "* your microphone gives",
    "* the others cannot hear you",
    "* that is not a whole code",
    "* letting them in",
    "* too many codes",
    "* that code is not needed",
    "* your router",
    "* asking",
    "* that did not work",
    "* not reachable",
    "* the router",
    "* the port",
    "* could not close",
    "* `find` will not",
    "* this room is private",
    "* no file was offered",
];

pub struct Report {
    began: Instant,
    head: String,
    lines: VecDeque<(Duration, String)>,
    grade: Option<Grade>,
    /// How often we were told of the connection, and what adds up over the call.
    told: u32,
    slowest: Duration,
    most_lost: u16,
    recorded: u64,
    sent: u64,
    came: u64,
    loudest: u16,
}
impl Report {
    pub fn new(what: &str, devices: &Devices) -> Self {
        let chosen = |device: &Option<String>| match device {
            Some(_) => "chosen by hand",
            None => "the usual one",
        };
        let yes = |is| if is { "yes" } else { "no" };
        let head = format!(
            "Velark {} on {} {}\n{what}. Microphone: {}. Speakers: {}. Cleaned: {}. Hold a key \
             to talk: {}.",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            chosen(&devices.mic),
            chosen(&devices.speakers),
            yes(!devices.raw),
            yes(devices.push_to_talk),
        );
        Self {
            began: Instant::now(),
            head,
            lines: VecDeque::new(),
            grade: None,
            told: 0,
            slowest: Duration::ZERO,
            most_lost: 0,
            recorded: 0,
            sent: 0,
            came: 0,
            loudest: 0,
        }
    }

    fn line(&mut self, text: impl Into<String>) {
        if self.lines.len() == LINES {
            self.lines.remove(BEGINNING);
        }
        self.lines.push_back((self.began.elapsed(), text.into()));
    }

    pub fn news(&mut self, news: &News) {
        let text = match news {
            News::Health(health) => return self.health(health),
            News::Sound(formats) => formats.clone(),
            News::Private(true) => "end-to-end encrypted".into(),
            News::Private(false) => "encrypted to the host".into(),
            News::Entered(_) => "in the room".into(),
            News::Here(_) => "somebody is here".into(),
            News::Left(_) => "somebody left".into(),
            News::Unsent { .. } => "a message was not sent".into(),
            News::Microphone(true) => "microphone on".into(),
            News::Microphone(false) => "microphone off".into(),
            News::Deaf(true) => "everybody muted".into(),
            News::Deaf(false) => "hears everybody again".into(),
            News::Lost { again: true } => "connection lost, dialing again".into(),
            News::Lost { again: false } => "connection lost".into(),
            News::Back => "back in the room".into(),
            News::Invite { anywhere: true, .. } => "invite for friends anywhere".into(),
            News::Invite { .. } => "invite for the same network".into(),
            News::Door { .. } => "invite for friends anywhere who send a code".into(),
            News::Knock(_) => "needs to be let in with a code".into(),
            News::NoNetwork { .. } => "in no network".into(),
            News::Findable { .. } => "shown in this network".into(),
            News::Note(text) if TELLING.iter().any(|start| text.starts_with(start)) => {
                without_addresses(text.trim_start_matches("* "))
            }
            News::Heard(_)
            | News::Said { .. }
            | News::Who(_)
            | News::Offered { .. }
            | News::FileMoves { .. }
            | News::Saved { .. }
            | News::FileOver { .. }
            | News::Note(_) => return,
        };
        self.line(text);
    }

    fn health(&mut self, health: &Health) {
        self.recorded += u64::from(health.recorded);
        self.sent += u64::from(health.sent);
        self.came += u64::from(health.came);
        self.loudest = self.loudest.max(health.loudest);
        let Some(link) = health.link else { return };
        self.told += 1;
        self.slowest = self.slowest.max(link.round_trip);
        self.most_lost = self.most_lost.max(link.loss);
        if self.grade.replace(link.grade) != Some(link.grade) {
            self.line(format!(
                "connection {}: {} ms, {} % lost",
                match link.grade {
                    Grade::Good => "good",
                    Grade::Fair => "fair",
                    Grade::Poor => "poor",
                },
                link.round_trip.as_millis(),
                percent(link.loss)
            ));
        }
    }

    /// The call is over.
    pub fn over(&mut self, done: &Result<(), String>) {
        match done {
            Ok(()) => self.line("left"),
            Err(why) => self.line(format!("ended: {}", without_addresses(why))),
        }
    }

    pub fn text(&self) -> String {
        let mut text = format!("{}\n\n", self.head);
        for (at, line) in &self.lines {
            let at = at.as_secs();
            let _ = writeln!(text, "{:3}:{:02}  {line}", at / 60, at % 60);
        }
        let seconds = |frames: u64| frames / 50;
        let _ = writeln!(
            text,
            "\nRecorded {} s, loudest {} %. Sent {} s, received {} s of voices.",
            seconds(self.recorded),
            u32::from(self.loudest) * 100 / 32768,
            seconds(self.sent),
            seconds(self.came),
        );
        if self.told > 0 {
            let _ = writeln!(
                text,
                "Slowest round trip {} ms, most lost {} %.",
                self.slowest.as_millis(),
                percent(self.most_lost)
            );
        }
        text
    }
}

/// From thousandths, with one digit after the point.
pub fn percent(thousandths: u16) -> String {
    format!("{}.{}", thousandths / 10, thousandths % 10)
}

/// The same text on one line, with `<address>` for everything that is one.
fn without_addresses(text: &str) -> String {
    let is_address = |word: &str| {
        word.parse::<SocketAddr>().is_ok()
            || word.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()
    };
    let words = text.split_whitespace().map(|word| {
        let core = word.trim_matches(|c: char| "().,;:!?'\"".contains(c) && c != '[');
        // `::1` begins with what else ends a sentence.
        let core = if is_address(word) { word } else { core };
        if is_address(core) {
            word.replacen(core, "<address>", 1)
        } else {
            word.to_owned()
        }
    });
    words.collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use velark_voice::chat::Link;

    #[test]
    fn addresses_are_left_out_wherever_they_stand() {
        let told = without_addresses(
            "no answer from the room at 192.168.0.7:7000 or [2001:db8::7]:7000 (timed out).\nIs \
             203.0.113.9, or fe80::1. or ::1 there? UDP 7000, at 12:30.",
        );
        assert_eq!(
            told,
            "no answer from the room at <address> or <address> (timed out). Is <address>, or \
             <address>. or <address> there? UDP 7000, at 12:30."
        );
    }

    #[test]
    fn a_report_tells_nothing_about_anybody() {
        let mut report = Report::new("Opened a room", &Devices::default());
        let secret = || "Karla".to_owned();
        for news in [
            News::Entered(secret()),
            News::Here(secret()),
            News::Left(secret()),
            News::Heard(secret()),
            News::Said {
                from: secret(),
                text: secret(),
            },
            News::Unsent {
                text: secret(),
                why: secret(),
            },
            News::Who(vec![secret()]),
            News::Invite {
                invite: secret(),
                anywhere: true,
            },
            News::Door { invite: secret() },
            News::Knock(secret()),
            News::NoNetwork {
                port: 7000,
                key: secret(),
            },
            News::Findable {
                name: secret(),
                code: secret(),
            },
            News::Offered {
                number: 1,
                from: secret(),
                name: secret(),
                size: 1,
            },
            News::Saved {
                number: 1,
                path: secret().into(),
            },
            News::FileOver {
                number: 1,
                why: secret(),
                gone: true,
            },
            News::Note("* Karla is here without the secret of this room".into()),
            News::Note("* the file Karla was saved by Karla".into()),
        ] {
            report.news(&news);
        }
        report.news(&News::Note(
            "* your router forwards UDP port 7000 to this computer, by UPnP".into(),
        ));
        report.over(&Err("no answer from the room at 203.0.113.9:7000".into()));
        let text = report.text();
        assert!(!text.contains("Karla") && !text.contains("203.0"), "{text}");
        assert!(text.contains("by UPnP") && text.contains("ended: no answer"));
    }

    #[test]
    fn a_long_call_keeps_its_beginning_and_its_end() {
        let mut report = Report::new("Joined a room", &Devices::default());
        report.line("first");
        for _ in 0..10_000 {
            report.news(&News::Back);
        }
        report.over(&Ok(()));
        assert_eq!(report.lines.len(), LINES);
        assert_eq!(report.lines.front().unwrap().1, "first");
        assert_eq!(report.lines.back().unwrap().1, "left");
    }

    #[test]
    fn a_connection_is_told_when_it_changes_and_summed_up() {
        let mut report = Report::new("Joined a room", &Devices::default());
        let health = |grade, ms, loss| {
            News::Health(Health {
                link: Some(Link {
                    round_trip: Duration::from_millis(ms),
                    loss,
                    grade,
                }),
                recorded: 100,
                sent: 50,
                came: 100,
                loudest: 16384,
            })
        };
        for _ in 0..3 {
            report.news(&health(Grade::Good, 40, 0));
        }
        report.news(&health(Grade::Poor, 600, 125));
        assert_eq!(report.lines.len(), 2);
        let text = report.text();
        for part in [
            "connection poor: 600 ms, 12.5 % lost",
            "Recorded 8 s, loudest 50 %. Sent 4 s, received 8 s",
            "Slowest round trip 600 ms",
        ] {
            assert!(text.contains(part), "no {part:?} in {text}");
        }
    }
}
