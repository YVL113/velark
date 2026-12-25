//! The window.
use crate::{
    chimes::Chimes,
    engine::{Call, Engine, Order, Update, Wake},
    files::{self, Shared, State},
    ptt::{self, Chosen, Ptt, TalkKey},
    report::{Report, percent},
    settings::Settings,
    sound_check::SoundCheck,
};
use eframe::egui::{
    self, Align, Button, CentralPanel, Color32, ComboBox, Context, CornerRadius, Frame, Key,
    Layout, Margin, Modal, Modifiers, Panel, RichText, ScrollArea, Sense, Slider, Stroke, TextEdit,
    Ui, UserAttentionType, ViewportCommand, vec2,
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};
use velark_voice::{
    chat::{Grade, Link, News, Wish, good_name},
    invite::{self, Invite},
    nearby::{self, Known, Room},
    session::Devices,
    sound::{Chime, LOUDEST},
};

pub const GREEN: Color32 = Color32::from_rgb(0x3d, 0xd6, 0x8c);
const DEEP_GREEN: Color32 = Color32::from_rgb(0x1f, 0x7a, 0x52);
pub const RED: Color32 = Color32::from_rgb(0xff, 0x7b, 0x72);
const DEEP_RED: Color32 = Color32::from_rgb(0x9c, 0x2f, 0x2f);
pub const AMBER: Color32 = Color32::from_rgb(0xf2, 0xc1, 0x4e);
pub const QUIET: Color32 = Color32::from_rgb(0x9a, 0xa4, 0xb2);
pub const CARD: Color32 = Color32::from_rgb(0x20, 0x25, 0x2d);
const GROUND: Color32 = Color32::from_rgb(0x16, 0x1a, 0x20);

/// Somebody counts as talking for this long after we last heard them.
const TALKING: Duration = Duration::from_millis(300);
/// The most lines of chat kept, and the most bytes in them.
const LINES: usize = 1000;
const KEPT: usize = 100_000;
/// The most characters of one message. What is longer is cut.
const LONGEST: usize = 2000;

struct Line {
    /// Nobody for what the program has to say.
    from: Option<String>,
    text: String,
    /// The file that is offered here.
    file: Option<Shared>,
}

/// The room we are in, or on the way to.
struct InRoom {
    call: Call,
    me: String,
    own: bool,
    entered: bool,
    /// Encrypted from person to person.
    private: bool,
    leaving: bool,
    lost: bool,
    /// How good the connection was a moment ago.
    link: Option<Link>,
    /// Who is here, and when we last heard them.
    people: BTreeMap<String, Option<Instant>>,
    lines: VecDeque<Line>,
    /// Bytes of text in `lines`.
    kept: usize,
    draft: String,
    /// Nothing without a microphone.
    microphone: Option<bool>,
    /// Everybody is silenced for us.
    deaf: bool,
    chimes: Chimes,
    invite: Option<(String, bool)>,
    /// The codes that friends elsewhere send us, being typed. Only if they need one.
    code: Option<String>,
    /// What we have to send to the host to be let in.
    knock: Option<String>,
    /// The invite that we came with, until it is remembered.
    came_with: Option<String>,
    findable: Option<(String, String)>,
    copied: Option<Instant>,
    /// The files that are being chosen.
    choosing: Option<Receiver<Vec<PathBuf>>>,
    /// The key to hold, with push to talk.
    talk_key: Option<&'static TalkKey>,
    /// From when we are in.
    ptt: Option<Ptt>,
}
impl InRoom {
    fn say(&mut self, from: Option<String>, text: impl Into<String>) {
        let mut text = text.into();
        // Every line is laid out for every picture, and others decide how long they are.
        if let Some((end, _)) = text.char_indices().nth(LONGEST) {
            text.truncate(end);
            text.shrink_to_fit();
            text.push('…');
        }
        self.kept += text.len();
        while self.lines.len() == LINES || self.kept > KEPT {
            let Some(old) = self.lines.pop_front() else {
                break;
            };
            self.kept -= old.text.len();
        }
        self.lines.push_back(Line {
            from,
            text,
            file: None,
        });
    }

    fn file(&mut self, number: u32, state: State) {
        let mut files = self.lines.iter_mut().filter_map(|l| l.file.as_mut());
        // Its line may be too old to be there.
        if let Some(file) = files.find(|file| file.number == number) {
            file.state = state;
        }
    }

    fn offer(&mut self, files: Vec<PathBuf>) {
        for path in files {
            if !self.call.wish(Wish::Offer(path)) {
                self.say(None, "That was too much at once. Offer the rest again.");
                break;
            }
        }
    }

    /// Returns the chime that this is worth, if any.
    fn news(&mut self, news: News) -> Option<Chime> {
        match news {
            News::Entered(_) => {
                self.entered = true;
                self.chimes.settle(Instant::now());
            }
            News::Private(private) => self.private = private,
            News::Here(name) => {
                let other = name != self.me;
                if other {
                    self.say(None, format!("{name} is here."));
                }
                self.people.insert(name, None);
                return other.then_some(Chime::Joined);
            }
            News::Left(name) => {
                self.people.remove(&name);
                self.say(None, format!("{name} left."));
                return Some(Chime::Left);
            }
            News::Heard(name) => {
                if let Some(last) = self.people.get_mut(&name) {
                    *last = Some(Instant::now());
                }
            }
            News::Said { from, text } => {
                self.say(Some(from), text);
                return Some(Chime::Message);
            }
            News::Offered {
                number,
                from,
                name,
                size,
            } => {
                let ours = from == self.me;
                self.say(Some(from), name);
                if let Some(line) = self.lines.back_mut() {
                    line.file = Some(Shared::new(number, size, ours));
                }
                return (!ours).then_some(Chime::Message);
            }
            News::FileMoves { number, done, .. } => self.file(number, State::Coming(done)),
            News::Saved { number, path } => self.file(number, State::Saved(path)),
            News::FileOver { number, why, gone } => self.file(number, State::Over { why, gone }),
            News::Unsent { text, why } => self.take_back(&text, &why),
            News::Microphone(on) => self.microphone = Some(on),
            News::Deaf(deaf) => self.deaf = deaf,
            News::Lost { again } => {
                self.lost = true;
                let next = if again { ", trying again" } else { "" };
                self.say(None, format!("The connection is gone{next}."));
            }
            News::Back => {
                self.lost = false;
                self.chimes.settle(Instant::now());
                self.say(None, "Back in the room.");
            }
            News::Invite { invite, anywhere } => self.invite = Some((invite, anywhere)),
            News::Door { invite } => {
                if self.code.is_none() {
                    self.code = Some(String::new());
                    self.say(
                        None,
                        "Your router keeps friends elsewhere out, but there is another way. \
                         Send them the invite. They get a code to send back to you: paste it \
                         under \"Let a friend in\".",
                    );
                } else if self.invite.as_ref().is_some_and(|(old, _)| *old != invite) {
                    self.say(
                        None,
                        "Your address has changed, so the old invite no longer works. Send the \
                         new one to whoever is not here.",
                    );
                }
                self.invite = Some((invite, true));
            }
            News::Knock(code) => {
                // Once we are in, only the chat can show it.
                if self.entered {
                    let text = format!(
                        "If you are not back in a minute, send your friend this code to paste \
                         again: {code}"
                    );
                    self.say(None, text);
                }
                self.knock = Some(code);
            }
            News::NoNetwork { .. } => {
                self.say(
                    None,
                    "This computer is in no network, so nobody can join yet.",
                );
            }
            News::Findable { name, code } => self.findable = Some((name, code)),
            News::Note(text) => self.say(None, sentence(&text)),
            News::Health(health) => self.link = health.link,
            News::Who(_) | News::Sound(_) => {}
        }
        None
    }

    /// Ring for news. A message only when the window is not looked at.
    fn ring(&mut self, chime: Chime, away: bool, wanted: bool) {
        let somebody = chime != Chime::Message;
        // Who hears nobody wants no sound at all.
        if wanted && !self.deaf && (somebody || away) && self.chimes.may(somebody, Instant::now()) {
            self.call.wish(Wish::Ring(chime));
        }
    }

    /// What nobody got goes back to where it was typed, unless something else is there by now.
    fn take_back(&mut self, text: &str, why: &str) {
        let ours = |line: &Line| {
            line.file.is_none() && line.from.as_ref() == Some(&self.me) && line.text == text
        };
        let at = self.lines.iter().rposition(ours);
        if self.draft.trim().is_empty() {
            self.draft = text.to_owned();
            if let Some(line) = at.and_then(|at| self.lines.remove(at)) {
                self.kept -= line.text.len();
            }
            self.say(
                None,
                format!("Not sent: {why}. Your message is back below."),
            );
        } else {
            self.say(None, format!("Not sent: {why}. That was: {text}"));
        }
    }

    fn leave(&mut self) {
        self.leaving |= self.call.wish(Wish::Leave);
    }

    fn send(&mut self) {
        let text = self.draft.trim().to_owned();
        // While it cannot be sent, it stays where it was typed.
        if !text.is_empty() && !self.lost && self.call.wish(Wish::Say(text.clone())) {
            self.say(Some(self.me.clone()), text);
            self.draft.clear();
        }
    }
}

/// What a search came back with.
#[derive(Default)]
enum Search {
    #[default]
    Idle,
    Running(Receiver<Result<(Vec<Room>, Known), String>>),
    Done(Vec<Room>, Known),
    Failed(String),
}

#[derive(Default)]
enum Names {
    #[default]
    Unasked,
    Asked(Receiver<[Vec<String>; 2]>),
    Here([Vec<String>; 2]),
}

pub struct App {
    engine: Engine,
    settings: Settings,
    wake: Wake,
    room: Option<InRoom>,
    /// Why the last room ended or could not be entered.
    trouble: Option<String>,
    /// How the last call went, and when it was copied.
    report: Option<(Report, Option<Instant>)>,
    pasted: String,
    internet: bool,
    nearby: bool,
    search: Search,
    /// A room whose code is to be compared, and whether it had another key before.
    doubt: Option<(Room, bool)>,
    names: Names,
    sound_check: SoundCheck,
    /// How far the Sound card is unfolded, from 0 to 1.
    unfolded: f32,
    /// Waiting for the key to be pressed that is to be used.
    choosing_key: bool,
    /// How a key is seen while another window is in front.
    keys: fn(&'static TalkKey) -> Option<Box<dyn ptt::Keys>>,
    /// Where files are saved, and how the ones to send are chosen.
    downloads: PathBuf,
    choose: fn() -> Vec<PathBuf>,
    /// How loud to play whom, also if they come back.
    volumes: HashMap<String, f32>,
    /// Messages that came while the user looked elsewhere.
    unread: usize,
    /// The window goes as soon as we are out of the room.
    closing: bool,
}

impl App {
    pub fn new(ctx: &Context, engine: Engine) -> Self {
        dress(ctx);
        let settings = Settings::load(&engine.folder);
        let ctx = ctx.clone();
        Self {
            engine,
            settings,
            wake: Arc::new(move || ctx.request_repaint()),
            room: None,
            trouble: None,
            report: None,
            pasted: String::new(),
            internet: false,
            nearby: false,
            search: Search::Idle,
            doubt: None,
            names: Names::Unasked,
            sound_check: SoundCheck::default(),
            unfolded: 0.0,
            choosing_key: false,
            keys: ptt::system,
            downloads: files::downloads(),
            choose: files::choose,
            volumes: HashMap::new(),
            unread: 0,
            closing: false,
        }
    }

    fn save(&mut self) {
        if let Err(e) = self.settings.save(&self.engine.folder) {
            self.trouble = Some(format!("Your settings could not be saved: {e}"));
        }
    }

    fn go(&mut self, order: Order) {
        self.trouble = None;
        self.doubt = None;
        // No microphone is left open beside the call.
        self.sound_check.stop();
        self.choosing_key = false;
        self.forget_devices();
        self.save();
        let me = self.settings.name.clone();
        let own = matches!(order, Order::Open { .. });
        let what = match &order {
            Order::Open { internet: true, .. } => "Opened a room for friends anywhere",
            Order::Open { .. } => "Opened a room",
            Order::Join(_) => "Joined with an invite",
            Order::Enter(_) => "Joined a room nearby",
        };
        self.report = Some((Report::new(what, &self.settings.devices), None));
        // Known to the call from the start, or they would be heard before it is asked for.
        let mut devices = self.settings.devices.clone();
        devices.volumes = self.volumes.clone();
        let call = self.engine.start(order, &me, &devices, self.wake.clone());
        let chosen = self.settings.talk_key.as_deref().unwrap_or_default();
        let talk_key = devices.push_to_talk.then(|| TalkKey::named(chosen));
        self.room = Some(InRoom {
            call,
            me,
            own,
            entered: false,
            private: false,
            leaving: false,
            lost: false,
            link: None,
            people: BTreeMap::new(),
            lines: VecDeque::new(),
            kept: 0,
            draft: String::new(),
            microphone: None,
            deaf: false,
            chimes: Chimes::default(),
            invite: None,
            code: None,
            knock: None,
            came_with: None,
            findable: None,
            copied: None,
            choosing: None,
            talk_key,
            ptt: None,
        });
    }

    fn join(&mut self, text: &str) {
        match read_invite(text) {
            Ok(invite) => {
                self.pasted.clear();
                let text = invite.to_text();
                self.go(Order::Join(invite));
                if let Some(room) = &mut self.room {
                    room.came_with = Some(text);
                }
            }
            Err(e) => self.trouble = Some(e),
        }
    }

    /// Rooms we have been in open at once. Of others, anybody may have made up the name.
    fn pick(&mut self, room: Room, known: &Known) {
        if nearby::vouched(&room, &room.name, known) {
            self.go(Order::Enter(room));
        } else {
            let changed = known.contains_key(&room.name.to_lowercase());
            self.doubt = Some((room, changed));
        }
    }

    fn catch_up(&mut self, ctx: &Context) {
        if let Search::Running(found) = &self.search
            && let Ok(found) = found.try_recv()
        {
            self.search = match found {
                Ok((rooms, known)) => Search::Done(rooms, known),
                Err(e) => Search::Failed(e),
            };
        }
        if let Names::Asked(names) = &self.names
            && let Ok(names) = names.try_recv()
        {
            self.names = Names::Here(names);
        }
        let Some(room) = &mut self.room else { return };
        let mut messages = 0;
        // The raw input is current also while nothing is drawn.
        let away = !ctx.input(|i| i.raw.focused);
        while let Ok(update) = room.call.updates.try_recv() {
            match update {
                Update::News(news) => {
                    if let Some((report, _)) = &mut self.report {
                        report.news(&news);
                    }
                    if let Some(chime) = room.news(news) {
                        messages += usize::from(chime == Chime::Message);
                        room.ring(chime, away, !self.settings.quiet);
                    }
                }
                Update::Over(done) => {
                    if let Some((report, _)) = &mut self.report {
                        report.over(&done);
                    }
                    self.trouble = done.err().map(|e| sentence(&e));
                    self.room = None;
                    return;
                }
            }
        }
        match room.choosing.as_ref().map(Receiver::try_recv) {
            Some(Ok(chosen)) => {
                room.choosing = None;
                room.offer(chosen);
            }
            Some(Err(TryRecvError::Disconnected)) => room.choosing = None,
            Some(Err(TryRecvError::Empty)) | None => {}
        }
        let came_with = room.came_with.take_if(|_| room.entered);
        if came_with.is_some() && came_with != self.settings.last {
            self.settings.last = came_with;
            self.save();
        }
        if messages > 0 && away {
            self.unread += messages;
            ctx.send_viewport_cmd(ViewportCommand::Title(title(self.unread)));
            let attention = UserAttentionType::Informational;
            ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(attention));
        }
    }

    fn push_to_talk(&mut self, ctx: &Context) {
        let Some(room) = &mut self.room else { return };
        if !room.entered || room.leaving {
            room.ptt = None;
            return;
        }
        if let Some(key) = room.talk_key {
            let ptt = room.ptt.get_or_insert_with(|| {
                Ptt::new(key, (self.keys)(key), room.call.talker(), self.wake.clone())
            });
            ptt.update(ctx);
        }
    }

    // ---- the first screen ----

    fn start_screen(&mut self, ui: &mut Ui) {
        CentralPanel::default().show(ui, |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                let width = ui.available_width().min(560.0);
                ui.vertical_centered(|ui| {
                    ui.set_max_width(width);
                    ui.with_layout(Layout::top_down(Align::Min), |ui| {
                        ui.add_space(12.0);
                        ui.label(RichText::new("Velark").size(30.0).strong());
                        ui.label(
                            RichText::new("Talk with friends. No account needed.").color(QUIET),
                        );
                        ui.add_space(8.0);
                        if let Some(trouble) = &self.trouble {
                            card(ui, |ui| ui.colored_label(RED, trouble));
                        }
                        self.who_you_are(ui);
                        let ready = good_name(&self.settings.name);
                        self.open_a_room(ui, ready);
                        self.join_a_room(ui, ready);
                        self.rooms_nearby(ui, ready);
                        self.sound(ui);
                        self.last_call(ui);
                        ui.add_space(12.0);
                    });
                });
            });
        });
    }

    /// For when a call went wrong and somebody else is to find out why.
    fn last_call(&mut self, ui: &mut Ui) {
        let Some((report, copied)) = &mut self.report else {
            return;
        };
        card(ui, |ui| {
            ui.horizontal(|ui| {
                let just = copied.is_some_and(|at| at.elapsed().as_secs() < 2);
                let text = if just { "Copied" } else { "Copy report" };
                if ui.button(text).clicked() {
                    ui.ctx().copy_text(report.text());
                    *copied = Some(Instant::now());
                }
                if just {
                    ui.ctx().request_repaint_after(Duration::from_millis(500));
                }
                ui.label("Something wrong with the last call?");
            });
            ui.label(
                RichText::new(
                    "The report says how the connection and the sound were. It holds no names, \
                     messages, invites or addresses, and goes nowhere by itself.",
                )
                .color(QUIET),
            );
        });
    }

    fn who_you_are(&mut self, ui: &mut Ui) {
        card(ui, |ui| {
            let label = ui.label("Your name");
            let name = &mut self.settings.name;
            let edit = TextEdit::singleline(name).desired_width(f32::INFINITY);
            ui.add(edit).labelled_by(label.id);
            if !name.is_empty() && !good_name(name) {
                let text = "A name has up to 32 letters and no spaces. Accented and non-Latin \
                            letters count as two or more.";
                ui.colored_label(AMBER, text);
            } else if name.is_empty() {
                ui.label(RichText::new("Pick a name to begin.").color(QUIET));
            }
        });
    }

    fn open_a_room(&mut self, ui: &mut Ui, ready: bool) {
        let mut go = false;
        card(ui, |ui| {
            ui.label(RichText::new("Start a room").strong());
            ui.checkbox(&mut self.internet, "Friends outside my home can join")
                .on_hover_text(
                    "Asks your router to let them in, until you leave. If it refuses, asks \
                     servers of Google, Cloudflare and Nextcloud which address you have, and \
                     you let each friend in with a code.",
                );
            ui.checkbox(&mut self.nearby, "Show it to everybody in this network")
                .on_hover_text(
                    "They see your name and can enter without an invite. Such a room is not \
                     end-to-end encrypted, since they do not get its secret.",
                );
            go = main_button(ui, ready, "Start");
        });
        if go {
            self.go(Order::Open {
                internet: self.internet,
                nearby: self.nearby,
            });
        }
    }

    fn join_a_room(&mut self, ui: &mut Ui, named: bool) {
        let (mut go, mut again, mut forget) = (false, false, false);
        card(ui, |ui| {
            let label = ui.label(RichText::new("Join with an invite").strong());
            let edit = TextEdit::singleline(&mut self.pasted)
                .hint_text("Paste what your friend sent you")
                .desired_width(f32::INFINITY);
            let edit = ui.add(edit).labelled_by(label.id);
            let ready = named && !self.pasted.trim().is_empty();
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            ui.horizontal(|ui| {
                go = main_button(ui, ready, "Join") || (enter && ready);
                if self.settings.last.is_some() {
                    let button = Button::new("Join the last room again");
                    again = ui.add_enabled(named, button).clicked();
                    forget = ui
                        .button("Forget it")
                        .on_hover_text("Deletes its invite from this computer.")
                        .clicked();
                }
            });
        });
        if go {
            let pasted = self.pasted.clone();
            self.join(&pasted);
        } else if again && let Some(last) = self.settings.last.clone() {
            self.join(&last);
        } else if forget {
            self.settings.last = None;
            self.save();
        }
    }

    fn rooms_nearby(&mut self, ui: &mut Ui, ready: bool) {
        let mut picked = None;
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Rooms in this network").strong());
                let running = matches!(self.search, Search::Running(_));
                if ui.add_enabled(!running, Button::new("Search")).clicked() {
                    self.search = Search::Running(self.engine.find(self.wake.clone()));
                }
                if running {
                    ui.spinner();
                }
            });
            match &self.search {
                Search::Done(rooms, _) if rooms.is_empty() => {
                    let text = "None found. The host has to choose to show the room.";
                    ui.label(RichText::new(text).color(QUIET));
                }
                Search::Done(rooms, known) => {
                    for room in rooms {
                        ui.horizontal(|ui| {
                            let enter = Button::new(format!("Enter {}", room.name));
                            if ui.add_enabled(ready, enter).clicked() {
                                picked = Some((room.clone(), known.clone()));
                            }
                            let code = format!("code {}", nearby::code(&room.key));
                            ui.label(RichText::new(code).color(QUIET));
                        });
                    }
                }
                Search::Failed(e) => {
                    ui.colored_label(RED, format!("The search failed: {e}"));
                }
                Search::Idle | Search::Running(_) => {}
            }
        });
        if let Some((room, known)) = picked {
            self.pick(room, &known);
        }
    }

    /// Ask for the devices anew next time: a headset may have been plugged in.
    fn forget_devices(&mut self) {
        if matches!(self.names, Names::Here(_)) {
            self.names = Names::Unasked;
        }
    }

    fn sound(&mut self, ui: &mut Ui) {
        let mut changed = false;
        card(ui, |ui| {
            let shown = ui.collapsing("Sound", |ui| {
                if matches!(self.names, Names::Unasked) {
                    self.names = Names::Asked(self.engine.devices(self.wake.clone()));
                }
                let none = [vec![], vec![]];
                let [mics, speakers] = match &self.names {
                    Names::Here(names) => names,
                    _ => &none,
                };
                let devices = &mut self.settings.devices;
                changed |= choice(ui, "Microphone", &mut devices.mic, mics);
                changed |= choice(ui, "Speakers", &mut devices.speakers, speakers);
                let mut clean = !devices.raw;
                let text = "Remove echo and noise from my microphone";
                changed |= ui.checkbox(&mut clean, text).changed();
                devices.raw = !clean;
                if changed {
                    self.sound_check.stop();
                }
                let key = &mut self.settings.talk_key;
                changed |= how_to_talk(ui, devices, key, &mut self.choosing_key, self.keys);
                self.sound_check.show(ui, devices, &self.wake);
                let mut sounds = !self.settings.quiet;
                let text = "Chime when somebody comes or goes, or writes while I look away";
                if ui.checkbox(&mut sounds, text).changed() {
                    self.settings.quiet = !sounds;
                    changed = true;
                }
            });
            // It is the last card, and would unfold below the edge.
            if shown.openness > self.unfolded
                && let Some(body) = &shown.body_response
            {
                body.scroll_to_me(None);
            }
            self.unfolded = shown.openness;
            // What cannot be seen does not go on.
            if shown.body_returned.is_none() {
                self.sound_check.stop();
                self.choosing_key = false;
                self.forget_devices();
            }
        });
        if changed {
            self.save();
        }
    }

    fn doubt_dialog(&mut self, ctx: &Context) {
        let Some((room, changed)) = &self.doubt else {
            return;
        };
        let (mut yes, mut no) = (false, false);
        let shown = Modal::new(egui::Id::unique("doubt")).show(ctx, |ui| {
            ui.set_max_width(400.0);
            ui.label(RichText::new(format!("Is this really {}?", room.name)).size(20.0));
            ui.add_space(6.0);
            if *changed {
                ui.colored_label(
                    RED,
                    "Careful: this is not the room you entered under this name before. \
                     Somebody may be posing as it.",
                );
            } else {
                ui.label("Anybody in this network can give a room this name.");
            }
            ui.label("Ask your friend which code their window shows. It has to be:");
            ui.add_space(6.0);
            let code = nearby::code(&room.key);
            ui.label(RichText::new(code).monospace().size(22.0).color(GREEN));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                yes = main_button(ui, true, "The code is the same");
                no = ui.button("Cancel").clicked();
            });
        });
        if yes {
            if let Some((room, _)) = self.doubt.take() {
                self.go(Order::Enter(room));
            }
        } else if no || shown.should_close() {
            self.doubt = None;
        }
    }

    // ---- in a room ----

    fn room_screen(&mut self, ui: &mut Ui) {
        let Some(room) = &mut self.room else { return };
        if !room.entered || room.leaving {
            let mut give_up = false;
            let knock = room.knock.as_ref().filter(|_| !room.leaving);
            CentralPanel::default().show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() * 0.35);
                    ui.add(egui::Spinner::new().size(32.0));
                    ui.add_space(8.0);
                    ui.label(if room.leaving {
                        "Leaving"
                    } else {
                        "Connecting"
                    });
                    ui.add_space(8.0);
                    if let Some(code) = knock {
                        ui.label("Your friend has to let you in. Send them this code:");
                        ui.label(RichText::new(code).monospace().size(18.0).color(GREEN));
                        let copied = room.copied.is_some_and(|at| at.elapsed().as_secs() < 2);
                        if ui
                            .button(if copied { "Copied" } else { "Copy code" })
                            .clicked()
                        {
                            ui.ctx().copy_text(code.clone());
                            room.copied = Some(Instant::now());
                        }
                        ui.label(
                            RichText::new("Keep this window open until they have pasted it.")
                                .color(QUIET),
                        );
                        ui.add_space(8.0);
                        ui.ctx().request_repaint_after(Duration::from_millis(500));
                    }
                    give_up = !room.leaving && ui.button("Cancel").clicked();
                });
            });
            if give_up {
                if room.own {
                    // The router may have been asked already.
                    room.leave();
                } else {
                    self.room = None;
                }
            }
            return;
        }
        let mut leave = false;
        Panel::top("bar")
            .frame(
                Frame::new()
                    .fill(CARD)
                    .inner_margin(Margin::symmetric(14, 10)),
            )
            .show(ui, |ui| {
                leave = bar(ui, room);
                talk_hint(ui, room);
            });
        Panel::left("people")
            .exact_size(250.0)
            .resizable(false)
            .frame(Frame::new().fill(GROUND).inner_margin(12))
            .show(ui, |ui| people(ui, room, &mut self.volumes));
        let dropped = ui.input(|i| i.raw.dropped_files.clone());
        room.offer(dropped.iter().map(|file| file.path().into()).collect());
        let mut choose = false;
        CentralPanel::default().show(ui, |ui| choose = chat(ui, room, &self.downloads));
        if choose {
            room.choosing = Some(files::ask(self.choose, self.wake.clone()));
        }
        if leave {
            room.leave();
        }
    }

    /// Leaving can take the router a moment, and the window stays to say so. Whoever closes
    /// it a second time does not want to wait.
    fn close(&mut self, ctx: &Context) {
        let asked = ctx.input(|i| i.viewport().close_requested());
        if asked {
            self.sound_check.stop();
        }
        if let Some(room) = &mut self.room
            && asked
            && !self.closing
            && (room.own || room.entered)
        {
            room.leave();
            self.closing = true;
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        } else if self.closing && self.room.is_none() {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }
}

impl eframe::App for App {
    /// Also called while the window is minimized, when `ui` is not.
    fn logic(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.catch_up(ctx);
        self.close(ctx);
        if self.unread > 0 && ctx.input(|i| i.raw.focused) {
            self.unread = 0;
            ctx.send_viewport_cmd(ViewportCommand::Title(title(0)));
        }
        self.push_to_talk(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.room.is_some() {
            self.room_screen(ui);
        } else {
            self.start_screen(ui);
            self.doubt_dialog(&ctx);
        }
    }

    fn on_exit(&mut self) {
        self.sound_check.stop();
        let _ = self.settings.save(&self.engine.folder);
        // On the way into another's room there is nothing to tidy up, and nobody listens for
        // a wish to leave yet: waiting for that would hang the closing window.
        if let Some(room) = self.room.take()
            && (room.own || room.entered)
            && !self.closing
        {
            room.call.finish();
        }
    }
}

/// The bar at the top. Returns whether to leave.
fn bar(ui: &mut Ui, room: &mut InRoom) -> bool {
    // In a small window the buttons get a line of their own, or they would cover the state.
    if ui.available_width() < 780.0 {
        ui.horizontal(|ui| state(ui, room));
        ui.horizontal(|ui| buttons(ui, room)).inner
    } else {
        ui.horizontal(|ui| {
            state(ui, room);
            buttons(ui, room)
        })
        .inner
    }
}

/// Whether we are connected, and who can listen.
fn state(ui: &mut Ui, room: &InRoom) {
    // Who opened the room is always close to it.
    let link = room.link.filter(|_| !room.own);
    let (color, text) = match link.map(|link| link.grade) {
        _ if room.lost => (AMBER, "Connecting again"),
        Some(Grade::Poor) => (RED, "Bad connection"),
        Some(Grade::Fair) => (AMBER, "Weak connection"),
        Some(Grade::Good) | None => (GREEN, "Connected"),
    };
    dot(ui, color);
    let shown = ui.label(RichText::new(text).strong());
    if let Some(link) = link.filter(|_| !room.lost) {
        shown.on_hover_text(format!(
            "There and back takes {} ms. {} % of what you send is lost.",
            link.round_trip.as_millis(),
            percent(link.loss)
        ));
    }
    let (color, text, hint) = match room.private {
        true => (
            GREEN,
            "End-to-end encrypted",
            "Only who has the invite can read and hear you. Nothing keeps a person in the \
                 room from recording it.",
        ),
        false => (
            QUIET,
            "Encrypted to the host",
            "The computer with the room can read and hear everything.",
        ),
    };
    ui.label(RichText::new(text).color(color))
        .on_hover_text(hint);
}

/// From the right. Returns whether to leave.
fn buttons(ui: &mut Ui, room: &mut InRoom) -> bool {
    let mut leave = false;
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (text, hint) = if room.own {
                ("End the room", "You opened it, so it ends for everybody.")
            } else {
                ("Leave", "")
            };
            let button = Button::new(RichText::new(text).color(Color32::WHITE)).fill(DEEP_RED);
            let button = ui.add(button);
            leave = button.clicked();
            if !hint.is_empty() {
                button.on_hover_text(hint);
            }
            // Held down, the key repeats, which would turn it on and off again and again.
            let shortcut = |ui: &Ui, wanted: Key| {
                ui.input(|i| {
                    i.events.iter().any(|e| {
                        matches!(e, egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. }
                            if *key == wanted && modifiers.matches_logically(Modifiers::COMMAND))
                    })
                })
            };
            let command = if cfg!(target_os = "macos") {
                "Cmd"
            } else {
                "Ctrl"
            };
            let (mute, deafen) = (shortcut(ui, Key::M), shortcut(ui, Key::D));
            let button = if room.deaf {
                let text = RichText::new("Hear everyone").color(Color32::BLACK);
                Button::new(text).fill(AMBER)
            } else {
                Button::new("Mute everyone")
            };
            let hint = format!("Silences all voices and your microphone. {command}+D");
            if ui.add(button).on_hover_text(hint).clicked() || deafen {
                room.call.wish(Wish::Deaf);
            }
            match room.microphone {
                Some(on) => {
                    let text = if on { "Mute" } else { "Unmute" };
                    let button = if on {
                        Button::new(text)
                    } else {
                        Button::new(RichText::new(text).color(Color32::BLACK)).fill(AMBER)
                    };
                    let hint = format!("{command}+M");
                    if ui.add(button).on_hover_text(hint).clicked() || mute {
                        room.call.wish(Wish::Mute);
                    }
                }
                None => {
                    ui.label(RichText::new("No microphone").color(AMBER));
                }
            }
            if let Some((invite, anywhere)) = &room.invite {
                let copied = room.copied.is_some_and(|at| at.elapsed().as_secs() < 2);
                let text = if copied { "Copied" } else { "Copy invite" };
                let hint = if *anywhere {
                    "Works for friends anywhere."
                } else {
                    "Works for friends in the same network."
                };
                if ui.button(text).on_hover_text(hint).clicked() {
                    ui.ctx().copy_text(invite.clone());
                    room.copied = Some(Instant::now());
                }
                if copied {
                    ui.ctx().request_repaint_after(Duration::from_millis(500));
                }
            }
        });
    leave
}

fn people(ui: &mut Ui, room: &mut InRoom, volumes: &mut HashMap<String, f32>) {
    // Above the people, so that nobody who comes pushes the button away from the mouse.
    if let Some(code) = &mut room.code {
        let label = ui.label(RichText::new("Let a friend in").strong());
        let edit = TextEdit::singleline(code)
            .hint_text("Paste the code they sent you")
            .desired_width(f32::INFINITY);
        let edit = ui.add(edit).labelled_by(label.id);
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let ready = !code.trim().is_empty();
        if (main_button(ui, ready, "Let in") || (enter && ready))
            && room.call.wish(Wish::LetIn(code.clone()))
        {
            code.clear();
        }
        ui.separator();
    }
    let title = format!("In the room: {}", room.people.len());
    ui.label(RichText::new(title).strong());
    ui.add_space(6.0);
    ScrollArea::vertical().show(ui, |ui| {
        for (name, heard) in &room.people {
            // By name, not by place: the list moves while a slider is held.
            ui.push_id(name, |ui| {
                let me = *name == room.me;
                let left = heard.and_then(|at| TALKING.checked_sub(at.elapsed()));
                if let Some(left) = left {
                    ui.ctx().request_repaint_after(left);
                }
                let muted = me && room.microphone == Some(false);
                ui.horizontal(|ui| {
                    face(ui, name, left.is_some());
                    let shown = if me {
                        format!("{name} (you)")
                    } else {
                        name.clone()
                    };
                    ui.add(egui::Label::new(shown).truncate());
                    if me && room.deaf {
                        ui.label(RichText::new("hears nobody").color(AMBER));
                    } else if muted {
                        ui.label(RichText::new("muted").color(AMBER));
                    }
                });
                if !me {
                    let mut percent = volumes.get(name).copied().unwrap_or(1.0) * 100.0;
                    let slider = Slider::new(&mut percent, 0.0..=LOUDEST * 100.0)
                        .step_by(5.0)
                        .suffix(" %")
                        .show_value(true);
                    let slider = ui
                        .add(slider)
                        .on_hover_text(format!("How loud you hear {name}"));
                    if slider.changed() {
                        volumes.insert(name.clone(), percent / 100.0);
                        room.call.wish(Wish::Volume(name.clone(), percent / 100.0));
                    }
                }
                ui.add_space(8.0);
            });
        }
        if let Some((name, code)) = &room.findable {
            ui.separator();
            ui.label(RichText::new(format!("Found in this network as {name}. Code:")).color(QUIET));
            ui.label(RichText::new(code).monospace().color(GREEN));
        }
    });
}

/// Returns whether to choose a file to send.
fn chat(ui: &mut Ui, room: &mut InRoom, downloads: &Path) -> bool {
    let mut choose = false;
    Panel::bottom("typing")
        .frame(Frame::new().inner_margin(Margin::symmetric(0, 8)))
        .show_separator_line(false)
        .show(ui, |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let ready = !room.lost && !room.draft.trim().is_empty();
                let clicked = main_button(ui, ready, "Send");
                let free = room.private && !room.lost && room.choosing.is_none();
                choose = ui
                    .add_enabled(free, Button::new("File"))
                    .on_hover_text(
                        "Offer a file to everybody here. You can also drop it on this window.",
                    )
                    .on_disabled_hover_text(
                        "Files need a room that is end-to-end encrypted, and a connection.",
                    )
                    .clicked();
                let edit = TextEdit::singleline(&mut room.draft)
                    .hint_text("Write to the room")
                    .char_limit(LONGEST)
                    .desired_width(f32::INFINITY);
                let edit = ui.add(edit);
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if clicked || enter {
                    room.send();
                    edit.request_focus();
                }
            });
        });
    if room.private && ui.input(|i| !i.raw.hovered_files.is_empty()) {
        ui.label(RichText::new("Let go to offer it to everybody here.").color(GREEN));
    }
    let call = &room.call;
    ScrollArea::vertical()
        .auto_shrink(false)
        .stick_to_bottom(true)
        .show(ui, |ui| {
            for line in &mut room.lines {
                match &line.from {
                    None => {
                        ui.label(RichText::new(&line.text).color(QUIET).italics());
                    }
                    Some(from) => {
                        let color = if *from == room.me {
                            GREEN
                        } else {
                            Color32::WHITE
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(from).strong().color(color));
                            if line.file.is_none() {
                                words(ui, &line.text);
                            }
                        });
                        if let Some(file) = &mut line.file {
                            file.show(ui, &line.text, call, downloads);
                        }
                    }
                }
            }
            if room.people.len() < 2
                && let Some((_, anywhere)) = &room.invite
            {
                let friends = if *anywhere {
                    "friends"
                } else {
                    "friends in your network"
                };
                let text = format!("You are alone here. Copy the invite and send it to {friends}.");
                ui.label(RichText::new(text).color(AMBER));
            }
        });
    choose
}

/// With push to talk, whether we are heard right now and what to hold.
fn talk_hint(ui: &mut Ui, room: &InRoom) {
    let (Some(ptt), Some(on)) = (&room.ptt, room.microphone) else {
        return;
    };
    let key = ptt.key.name;
    let (color, text) = if !on {
        (
            AMBER,
            format!("Muted: holding {key} does nothing until you unmute."),
        )
    } else if room.lost {
        (AMBER, "Nobody hears you while connecting.".into())
    } else if ptt.held() {
        (GREEN, format!("{key} is held: your microphone is on."))
    } else if ptt.key.types() && ui.ctx().text_edit_focused() && ui.input(|i| i.focused) {
        let text = format!("While you write here, {key} does not turn your microphone on.");
        (QUIET, text)
    } else {
        let place = if ptt.anywhere() {
            "Works in other windows too."
        } else {
            "Works only while this window is in front."
        };
        (
            QUIET,
            format!("Your microphone is off. Hold {key} to talk. {place}"),
        )
    };
    ui.label(RichText::new(text).color(color));
}

/// Always on, or only while a key is held. Returns whether that changed.
fn how_to_talk(
    ui: &mut Ui,
    devices: &mut Devices,
    key: &mut Option<String>,
    choosing: &mut bool,
    keys: fn(&'static TalkKey) -> Option<Box<dyn ptt::Keys>>,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        let hold = &mut devices.push_to_talk;
        changed |= ui.radio_value(hold, false, "Always on").changed();
        changed |= ui.radio_value(hold, true, "Hold a key to talk").changed();
    });
    if !devices.push_to_talk {
        *choosing = false;
        return changed;
    }
    let now = TalkKey::named(key.as_deref().unwrap_or_default());
    ui.horizontal(|ui| {
        if *choosing {
            ui.label(RichText::new("Press the key now (Esc keeps the old one).").color(AMBER));
            match ptt::chosen(ui.ctx()) {
                Some(Chosen::Key(new)) => {
                    *key = Some(new.name.into());
                    (changed, *choosing) = (true, false);
                }
                Some(Chosen::Cancel) => *choosing = false,
                Some(Chosen::Refused) | None => {}
            }
        } else {
            ui.label(format!("Key: {}", now.name));
            *choosing = ui.button("Change key").clicked();
        }
    });
    let text = if keys(now).is_some() {
        "Also works while a game is in front, and the game gets the key too."
    } else {
        "On this system it works only while the Velark window is in front."
    };
    ui.label(RichText::new(text).color(QUIET));
    changed
}

// ---- small things ----

fn dress(ctx: &Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = vec2(8.0, 8.0);
        style.spacing.button_padding = vec2(12.0, 6.0);
        for font in style.text_styles.values_mut() {
            font.size *= 1.15;
        }
        let looks = &mut style.visuals;
        looks.panel_fill = GROUND;
        looks.window_fill = CARD;
        looks.extreme_bg_color = Color32::from_rgb(0x0f, 0x12, 0x16);
        looks.selection.bg_fill = DEEP_GREEN;
        looks.override_text_color = Some(Color32::from_rgb(0xe6, 0xea, 0xf0));
        let round = CornerRadius::same(7);
        for state in [
            &mut looks.widgets.noninteractive,
            &mut looks.widgets.inactive,
            &mut looks.widgets.hovered,
            &mut looks.widgets.active,
            &mut looks.widgets.open,
        ] {
            state.corner_radius = round;
        }
        // Buttons and the boxes to tick stand out from the cards.
        let edge = Stroke::new(1.0, Color32::from_rgb(0x4b, 0x55, 0x63));
        looks.widgets.inactive.bg_stroke = edge;
        looks.widgets.inactive.bg_fill = Color32::from_rgb(0x2d, 0x34, 0x3e);
        looks.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x2d, 0x34, 0x3e);
        looks.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x3a, 0x43, 0x50);
        style.spacing.window_margin = Margin::same(18);
    });
}

fn card<R>(ui: &mut Ui, content: impl FnOnce(&mut Ui) -> R) {
    Frame::new()
        .fill(CARD)
        .corner_radius(10)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui)
        });
    ui.add_space(4.0);
}

pub fn main_button(ui: &mut Ui, ready: bool, text: &str) -> bool {
    let text = RichText::new(text).color(Color32::WHITE).strong();
    let button = Button::new(text).fill(DEEP_GREEN);
    ui.add_enabled(ready, button).clicked()
}

fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 5.0, color);
}

/// The first letter of a name, with a ring while they talk.
fn face(ui: &mut Ui, name: &str, talking: bool) {
    let (rect, response) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
    let painter = ui.painter();
    painter.circle_filled(rect.center(), 12.0, CARD);
    let ring = if talking {
        GREEN
    } else {
        Color32::from_rgb(0x3a, 0x42, 0x4e)
    };
    painter.circle_stroke(rect.center(), 13.0, Stroke::new(2.0, ring));
    let letter: String = name.chars().take(1).flat_map(char::to_uppercase).collect();
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        letter,
        egui::FontId::proportional(14.0),
        Color32::WHITE,
    );
    // Not by color alone, and for screen readers too.
    let state = if talking { "is talking" } else { "is quiet" };
    let text = format!("{name} {state}");
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, &text));
    response.on_hover_text(text);
}

/// A device out of `all`, or the usual one. Returns whether that changed.
fn choice(ui: &mut Ui, what: &str, chosen: &mut Option<String>, all: &[String]) -> bool {
    const USUAL: &str = "The usual one";
    let before = chosen.clone();
    ComboBox::from_label(what)
        .width(300.0)
        .truncate()
        .selected_text(chosen.as_deref().unwrap_or(USUAL))
        .show_ui(ui, |ui| {
            ui.selectable_value(chosen, None, USUAL);
            for name in all {
                ui.selectable_value(chosen, Some(name.clone()), name);
            }
        });
    *chosen != before
}

/// The invite in what was pasted, which may be a whole message.
fn read_invite(text: &str) -> Result<Invite, String> {
    if invite::read_code(text).is_some() {
        let text = "This is a friend's code. Start your room first, then paste it there.";
        return Err(text.into());
    }
    if let Some(invite) = wrapped_invite(text) {
        return Ok(invite);
    }
    let word = text.split_whitespace().find(|w| invite::looks_like_one(w));
    Invite::from_text(word.unwrap_or(text.trim())).map_err(|e| sentence(&e.to_string()))
}

/// The first whole invite in a text, also one that a mail has broken over several lines. Its
/// checksum tells when all of its parts are together.
fn wrapped_invite(text: &str) -> Option<Invite> {
    /// Well over the longest invite, with what may stand between its parts.
    const LONGEST: usize = 400;
    let words: Vec<&str> = text.split_whitespace().collect();
    let starts = |word: &str| {
        let mut letters = word.chars().filter(char::is_ascii_alphanumeric);
        "vlk"
            .chars()
            .all(|c| letters.next().is_some_and(|l| l.eq_ignore_ascii_case(&c)))
    };
    let from = words.iter().enumerate().filter(|(_, word)| starts(word));
    from.map(|(at, _)| &words[at..]).find_map(|rest| {
        let mut joined = String::new();
        rest.iter().find_map(|word| {
            (joined.len() < LONGEST).then(|| joined.push_str(word))?;
            Invite::from_text(&joined).ok()
        })
    })
}

/// The title of the window, which is all that shows of it in the bar of the system.
fn title(unread: usize) -> String {
    match unread {
        0 => "Velark".into(),
        n => format!("({n}) Velark"),
    }
}

/// The text in parts, and which of them are links. Only to websites: whatever else a computer
/// can open is not for others to offer.
fn parts(text: &str) -> Vec<(&str, bool)> {
    let (mut all, mut plain, mut at) = (vec![], 0, 0);
    for word in text.split_inclusive(char::is_whitespace) {
        let start = at;
        at += word.len();
        let is_site = |scheme: &str| {
            let head = word.get(..scheme.len());
            head.is_some_and(|h| h.eq_ignore_ascii_case(scheme))
                && word[scheme.len()..].starts_with(char::is_alphanumeric)
        };
        if !is_site("https://") && !is_site("http://") {
            continue;
        }
        // What ends a sentence is no part of the link.
        let link = link_of(word);
        all.push((&text[plain..start], false));
        all.push((link, true));
        plain = start + link.len();
    }
    all.push((&text[plain..], false));
    all.retain(|(part, _)| !part.is_empty());
    all
}

/// The word without the marks after it. A bracket that the link itself opened is part of it,
/// as in addresses of Wikipedia.
fn link_of(word: &str) -> &str {
    let mut link = word.trim_end();
    while let Some(last) = link.chars().next_back()
        && ".,;:!?)\"'".contains(last)
        && !(last == ')' && link.matches('(').count() >= link.matches(')').count())
    {
        link = &link[..link.len() - 1];
    }
    link
}

/// What somebody wrote. A link shows where it leads, since it is its own text.
fn words(ui: &mut Ui, text: &str) {
    let parts = parts(text);
    if parts.len() > 1 {
        ui.spacing_mut().item_spacing.x = 0.0;
    }
    for (part, is_link) in parts {
        if is_link {
            ui.hyperlink(part);
        } else {
            ui.label(part);
        }
    }
}

/// What the core says, as a sentence of its own.
fn sentence(text: &str) -> String {
    let text = text.trim_start_matches("* ");
    let mut chars = text.chars();
    let first = chars.next().into_iter().flat_map(char::to_uppercase);
    let end = if text.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    first.chain(chars).collect::<String>() + end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine::tests::fresh_folder, ptt::tests::Finger};
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };
    use std::{
        any::Any,
        sync::atomic::{AtomicUsize, Ordering},
        thread::{self, sleep},
    };
    use velark_voice::{
        chat::Tell,
        check::{Check, Hardware, Playback},
        device::Captured,
    };

    /// A window on loopback, with devices that do not exist so that it opens none.
    fn window(name: &str) -> Harness<'static, App> {
        let folder = fresh_folder(&format!("window-{name}"));
        let mut settings = Settings {
            name: name.into(),
            ..Default::default()
        };
        settings.devices.mic = Some("no such device".into());
        settings.devices.speakers = Some("no such device".into());
        settings.save(&folder).unwrap();
        let mut engine = Engine::new(folder).unwrap();
        engine.addr = "127.0.0.1:0".parse().unwrap();
        Harness::builder()
            .with_size([860.0, 900.0])
            .allow_missing_glyphs()
            .build_eframe(|cc| App {
                // Not where the user has theirs.
                downloads: fresh_folder("downloads"),
                ..App::new(&cc.egui_ctx, engine)
            })
    }
    /// Draw all windows until something shows in the first.
    fn wait(windows: &mut [&mut Harness<App>], what: &str) {
        for _ in 0..1000 {
            for window in &mut *windows {
                window.step();
            }
            if windows[0]
                .query_all_by_label_contains(what)
                .next()
                .is_some()
            {
                return;
            }
            sleep(Duration::from_millis(10));
        }
        let trouble = &windows[0].state().trouble;
        panic!("no {what:?} in the window, trouble: {trouble:?}");
    }
    fn click(window: &mut Harness<App>, what: &str) {
        window.get_by_label(what).click();
        window.run_steps(2);
    }

    #[test]
    fn two_windows_meet_in_a_room() {
        let (mut ann, mut ben) = (window("ann"), window("ben"));
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let invite = ann.state().room.as_ref().unwrap().invite.clone();
        // With the words around it that a message would have.
        let message = format!("velark-voice join {} <name>", invite.unwrap().0);
        ben.state_mut().pasted = message;
        ben.run_steps(2);
        click(&mut ben, "Join");
        wait(&mut [&mut ben, &mut ann], "ann is quiet");
        wait(&mut [&mut ann, &mut ben], "ben is here");
        wait(&mut [&mut ann, &mut ben], "In the room: 2");

        ben.state_mut().room.as_mut().unwrap().draft = "hello ann".into();
        ben.run_steps(2);
        click(&mut ben, "Send");
        wait(&mut [&mut ann, &mut ben], "hello ann");
        wait(&mut [&mut ben, &mut ann], "hello ann");
        assert_eq!(ben.state().room.as_ref().unwrap().draft, "");

        click(&mut ben, "Leave");
        wait(&mut [&mut ben, &mut ann], "Start a room");
        assert_eq!(ben.state().trouble, None);
        wait(&mut [&mut ann, &mut ben], "ben left");
        wait(&mut [&mut ann, &mut ben], "In the room: 1");

        // Also after the program was closed, the way back is one press.
        let kept = |ben: &Harness<App>| Settings::load(&ben.state().engine.folder).last;
        assert!(kept(&ben).is_some());
        click(&mut ben, "Join the last room again");
        wait(&mut [&mut ann, &mut ben], "In the room: 2");
        wait(&mut [&mut ben, &mut ann], "ann is quiet");
        click(&mut ben, "Leave");
        wait(&mut [&mut ben, &mut ann], "Start a room");
        click(&mut ben, "Forget it");
        assert_eq!(kept(&ben), None);
        assert!(ben.query_by_label("Join the last room again").is_none());

        click(&mut ann, "End the room");
        wait(&mut [&mut ann], "Start a room");
    }

    #[test]
    fn a_file_is_offered_and_saved() {
        let folder = fresh_folder("files");
        let path = folder.join("holiday photos.zip");
        std::fs::write(&path, vec![7; 300_000]).unwrap();
        let (mut ann, mut ben) = (window("ann"), window("ben"));
        ben.state_mut().downloads = folder.join("downloads");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let invite = ann.state().room.as_ref().unwrap().invite.clone();
        ben.state_mut().join(&invite.unwrap().0);
        wait(&mut [&mut ben, &mut ann], "ann is quiet");
        wait(&mut [&mut ann, &mut ben], "ben is here");

        // As if it was dropped on the window. Nothing is saved before Ben says so.
        #[derive(Debug)]
        struct Dropped(PathBuf);
        impl egui::DroppedFile for Dropped {
            fn path(&self) -> &Path {
                &self.0
            }
            fn bytes(&self) -> Result<Vec<u8>, String> {
                unreachable!("the core reads it")
            }
        }
        let file = Arc::new(Dropped(path));
        // Until they have each other's keys, there is nobody to offer it to.
        ann.state_mut().room.as_mut().unwrap().draft = "look".into();
        ann.run_steps(2);
        click(&mut ann, "Send");
        wait(&mut [&mut ben, &mut ann], "look");
        ann.input_mut().dropped_files.push(file);
        wait(&mut [&mut ben, &mut ann], "holiday photos.zip");
        wait(&mut [&mut ben, &mut ann], "300 kB");
        wait(&mut [&mut ann, &mut ben], "Take back");
        assert!(!folder.join("downloads").exists());
        click(&mut ben, "Save");
        wait(
            &mut [&mut ben, &mut ann],
            "Saved in your downloads as holiday photos.zip",
        );
        wait(
            &mut [&mut ann, &mut ben],
            "holiday photos.zip was saved by ben",
        );
        let saved = std::fs::read(folder.join("downloads/holiday photos.zip"));
        assert_eq!(saved.unwrap(), vec![7; 300_000]);

        click(&mut ann, "Take back");
        wait(&mut [&mut ann, &mut ben], "you took it back");
        wait(&mut [&mut ben, &mut ann], "ann no longer offers it");
        assert!(ben.query_by_label("Save").is_none());
        // By the button, where nothing is chosen.
        ann.state_mut().choose = Vec::new;
        click(&mut ann, "File");
        ann.run_steps(3);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_bad_connection_shows_and_the_last_call_can_be_reported() {
        let (mut ann, mut ben) = (window("Annabel"), window("Benedict"));
        assert!(ben.query_by_label("Copy report").is_none(), "no call yet");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let invite = ann.state().room.as_ref().unwrap().invite.clone();
        let invite = invite.unwrap().0;
        ben.state_mut().pasted = invite.clone();
        ben.run_steps(2);
        click(&mut ben, "Join");
        wait(&mut [&mut ben, &mut ann], "Annabel is quiet");
        for (grade, text) in [
            (Grade::Poor, "Bad connection"),
            (Grade::Fair, "Weak connection"),
            (Grade::Good, "Connected"),
        ] {
            ben.state_mut().room.as_mut().unwrap().link = Some(Link {
                round_trip: Duration::from_millis(300),
                loss: 50,
                grade,
            });
            ben.step();
            assert!(ben.query_by_label(text).is_some(), "{text}");
        }
        click(&mut ben, "Leave");
        wait(&mut [&mut ben, &mut ann], "Copy report");
        let text = ben.state().report.as_ref().unwrap().0.text();
        for part in [
            "Joined with an invite",
            "in the room",
            "somebody is here",
            "left",
        ] {
            assert!(text.contains(part), "no {part:?} in {text}");
        }
        for secret in ["Annabel", "Benedict", "127.0.0.1", invite.as_str()] {
            assert!(!text.contains(secret), "{secret:?} is in {text}");
        }
        click(&mut ben, "Copy report");
        assert!(ben.query_by_label("Copied").is_some());
    }

    #[test]
    fn it_says_how_private_a_room_is() {
        let (mut ann, mut ben) = (window("private"), window("friend"));
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "End-to-end encrypted");
        let invite = ann.state().room.as_ref().unwrap().invite.clone();
        let mut invite = Invite::from_text(&invite.unwrap().0).unwrap();
        assert!(invite.secret.is_some());
        // An invite from before the room was private.
        invite.secret = None;
        ben.state_mut().go(Order::Join(invite));
        wait(&mut [&mut ben, &mut ann], "lacks its secret");
        assert!(ben.query_by_label("Encrypted to the host").is_some());
        assert!(ben.query_by_label("End-to-end encrypted").is_none());
        wait(&mut [&mut ann, &mut ben], "without the secret");
    }

    #[test]
    fn the_sound_card_unfolds_into_view() {
        let mut ann = window("small");
        ann.set_size(vec2(860.0, 620.0));
        click(&mut ann, "Sound");
        ann.run_steps(120);
        let test = ann.get_by_label("Test my microphone").rect();
        assert!(test.max.y <= 620.0, "{test}");
        // It stays where the user scrolls to afterwards.
        ann.input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::pos2(430.0, 300.0)));
        ann.input_mut().events.push(egui::Event::MouseWheel {
            source: egui::MouseWheelSource::Wheel,
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, 1000.0),
            phase: egui::TouchPhase::Move,
            modifiers: Modifiers::NONE,
        });
        ann.run_steps(120);
        assert!(ann.get_by_label("Your name").rect().min.y >= 0.0);
    }

    #[test]
    fn an_invite_that_a_mail_broke_into_lines_is_still_read() {
        let sent = Invite {
            addrs: vec!["192.168.1.2:7000".parse().unwrap()],
            key: [1; 32],
            door: None,
            secret: None,
        };
        let text = sent.to_text();
        let (a, rest) = text.split_at(20);
        let (b, c) = rest.split_at(30);
        for pasted in [
            format!("vlk friends, here: {a} {b} {c} <name>"),
            format!("velark-voice join {a}\n> {b}\n> {c}. See you"),
        ] {
            assert_eq!(read_invite(&pasted).as_ref(), Ok(&sent), "{pasted}");
        }
        assert!(read_invite(&format!("{a} {b}")).is_err(), "cut off");
        assert!(read_invite(&"vlk ".repeat(20_000)).is_err());
    }

    #[test]
    fn a_link_keeps_the_brackets_that_are_its_own() {
        let link = |text: &str| {
            let found = parts(text).into_iter().find(|(_, is_link)| *is_link);
            found.map(|(part, _)| part.to_owned()).unwrap()
        };
        let wiki = "https://en.wikipedia.org/wiki/Rust_(language)";
        assert_eq!(link(&format!("see {wiki} now")), wiki);
        assert_eq!(link(&format!("(see {wiki}).")), wiki);
        assert_eq!(link("(see https://a.example/x)!"), "https://a.example/x");
    }

    #[test]
    fn a_headset_plugged_in_later_is_listed_when_sound_is_opened_again() {
        let mut ann = window("replug");
        click(&mut ann, "Sound");
        ann.run_steps(30);
        ann.state_mut().names = Names::Here([vec!["old".into()], vec![]]);
        click(&mut ann, "Sound");
        ann.run_steps(120);
        assert!(matches!(ann.state().names, Names::Unasked));
    }

    #[test]
    fn only_websites_become_links() {
        let site = "https://example.org/a?b=(c)";
        let text = format!("see {site}x, or HTTP://b.example. bye");
        let expected = [
            ("see ", false),
            ("https://example.org/a?b=(c)x", true),
            (", or ", false),
            ("HTTP://b.example", true),
            (". bye", false),
        ];
        assert_eq!(parts(&text), expected);
        for plain in [
            "",
            "hello  you ",
            "file:///c:/x.exe",
            "javascript:alert(1)",
            "https://",
            "https://.",
            "ms-settings:x",
            "https://\u{202e}x",
            "日本http://a.example",
        ] {
            assert!(parts(plain).iter().all(|(_, link)| !link), "{plain}");
            let whole: String = parts(plain).iter().map(|(part, _)| *part).collect();
            assert_eq!(whole, plain);
        }
    }

    #[test]
    fn a_message_that_nobody_got_comes_back() {
        let mut ann = window("sender");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let unsent = || News::Unsent {
            text: "hello".into(),
            why: "gone".into(),
        };
        let room = ann.state_mut().room.as_mut().unwrap();
        room.say(Some("sender".into()), "hello");
        let kept = room.kept;
        room.news(unsent());
        let said = |room: &InRoom| room.lines.iter().filter(|l| l.from.is_some()).count();
        assert_eq!((room.draft.as_str(), said(room)), ("hello", 0));
        assert_eq!(room.kept, kept - 5 + room.lines.back().unwrap().text.len());
        // Something else is being typed by now, which stays.
        room.say(Some("sender".into()), "hello");
        room.draft = "and now".into();
        room.news(unsent());
        assert_eq!((room.draft.as_str(), said(room)), ("and now", 1));
        assert!(room.lines.back().unwrap().text.ends_with("hello"));
    }

    #[test]
    fn the_title_counts_what_was_missed() {
        let titles = |ann: &Harness<App>| -> Vec<String> {
            let output = &ann.output().viewport_output[&egui::ViewportId::ROOT];
            let title = |c: &ViewportCommand| match c {
                ViewportCommand::Title(title) => Some(title.clone()),
                _ => None,
            };
            output.commands.iter().filter_map(title).collect()
        };
        let mut ann = window("away");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        ann.input_mut().focused = false;
        ann.step();
        for n in 1..=2 {
            let call = &ann.state().room.as_ref().unwrap().call;
            assert!(call.wish(Wish::Say("psst".into())));
            // The server passes it on to the others only, so it is said by hand.
            let (update, updates) = std::sync::mpsc::channel();
            let from = "ben".into();
            let text = "psst".into();
            update
                .send(Update::News(News::Said { from, text }))
                .unwrap();
            let call = &mut ann.state_mut().room.as_mut().unwrap().call;
            let real = std::mem::replace(&mut call.updates, updates);
            ann.step();
            assert_eq!(titles(&ann), [format!("({n}) Velark")]);
            ann.state_mut().room.as_mut().unwrap().call.updates = real;
            drop(update);
        }
        ann.input_mut().focused = true;
        ann.step();
        assert_eq!(titles(&ann), ["Velark"]);
    }

    /// Hand the window news as the call would, and say whether that rang a chime.
    fn rings(ann: &mut Harness<App>, news: News) -> bool {
        let (update, updates) = std::sync::mpsc::channel();
        update.send(Update::News(news)).unwrap();
        let room = ann.state_mut().room.as_mut().unwrap();
        // As if long after entering and after the last chime.
        room.chimes = Chimes::default();
        let real = std::mem::replace(&mut room.call.updates, updates);
        ann.step();
        let room = ann.state_mut().room.as_mut().unwrap();
        room.call.updates = real;
        room.chimes.rang().is_some()
    }

    #[test]
    fn chimes_tell_of_others_and_of_what_is_written_while_away() {
        let mut ann = window("chimed");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let here = |name: &str| News::Here(name.into());
        let said = || News::Said {
            from: "ben".into(),
            text: "psst".into(),
        };
        assert!(!rings(&mut ann, here("chimed")), "for ourselves");
        assert!(rings(&mut ann, here("ben")));
        assert!(rings(&mut ann, News::Left("ben".into())));
        assert!(!rings(&mut ann, said()), "while we look");
        ann.input_mut().focused = false;
        assert!(rings(&mut ann, said()));
        ann.state_mut().settings.quiet = true;
        assert!(!rings(&mut ann, here("eve")), "switched off");
        ann.state_mut().settings.quiet = false;
        ann.state_mut().room.as_mut().unwrap().deaf = true;
        assert!(!rings(&mut ann, here("mia")), "deafened");

        // Who is there when we come in is no news.
        let room = ann.state_mut().room.as_mut().unwrap();
        (room.deaf, room.chimes) = (false, Chimes::default());
        room.news(News::Back);
        let chime = room.news(here("old")).unwrap();
        room.ring(chime, true, true);
        assert_eq!(room.chimes.rang(), None);
    }

    #[test]
    fn the_sounds_can_be_switched_off_for_good() {
        let mut ann = window("hush");
        ann.set_size(vec2(860.0, 900.0));
        click(&mut ann, "Sound");
        ann.run_steps(120);
        click(
            &mut ann,
            "Chime when somebody comes or goes, or writes while I look away",
        );
        assert!(Settings::load(&ann.state().engine.folder).quiet);
    }

    #[test]
    fn everyone_can_be_muted_and_it_shows() {
        let mut ann = window("deaf");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        assert!(ann.query_by_label("hears nobody").is_none());
        click(&mut ann, "Mute everyone");
        wait(&mut [&mut ann], "hears nobody");
        assert!(ann.query_by_label("Mute everyone").is_none());
        click(&mut ann, "Hear everyone");
        wait(&mut [&mut ann], "Mute everyone");
        assert!(ann.query_by_label("hears nobody").is_none());
        ann.key_press_modifiers(Modifiers::COMMAND, Key::D);
        wait(&mut [&mut ann], "Hear everyone");
    }

    #[test]
    fn a_small_window_keeps_the_bar_apart() {
        let mut ann = window("narrow");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        // The smallest there is, with every button the bar can have.
        ann.set_size(vec2(560.0, 420.0));
        let room = ann.state_mut().room.as_mut().unwrap();
        room.microphone = Some(false);
        room.deaf = true;
        ann.run_steps(3);
        let buttons = ["End the room", "Hear everyone", "Unmute", "Copy invite"];
        let shown = ["Connected", "End-to-end encrypted"].iter().chain(&buttons);
        let rects: Vec<_> = shown.map(|l| (*l, ann.get_by_label(l).rect())).collect();
        for (i, (a, one)) in rects.iter().enumerate() {
            assert!(one.min.x >= 0.0 && one.max.x <= 560.0, "{a}: {one}");
            for (b, other) in &rects[i + 1..] {
                assert!(!one.shrink(1.0).intersects(*other), "{a} {one} {b} {other}");
            }
        }
    }

    #[test]
    fn a_friend_at_the_door_is_let_in_with_a_code() {
        let code = invite::code("93.184.7.1:7001".parse().unwrap());
        let mut ann = window("doorkeeper");
        assert!(ann.query_by_label("Let a friend in").is_none());
        // Pasted in the wrong place, it says where it goes.
        ann.state_mut().pasted = code.clone();
        ann.run_steps(2);
        click(&mut ann, "Join");
        assert!(
            ann.query_by_label_contains("Start your room first")
                .is_some()
        );
        ann.state_mut().pasted.clear();
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let room = |ann: &mut Harness<App>, news| {
            ann.state_mut().room.as_mut().unwrap().news(news);
            ann.run_steps(2);
        };
        let invite = "vlk0".to_owned();
        room(&mut ann, News::Door { invite });
        let field = ann.state_mut().room.as_mut().unwrap().code.as_mut();
        *field.unwrap() = "hello".into();
        ann.run_steps(2);
        click(&mut ann, "Let in");
        wait(&mut [&mut ann], "not a whole code");
        assert_eq!(ann.state().room.as_ref().unwrap().code.as_deref(), Some(""));

        // A new address makes a new invite, which has to be sent again.
        let changed = |ann: &Harness<App>| {
            ann.query_by_label_contains("Your address has changed")
                .is_some()
        };
        let invite = "vlk0".to_owned();
        room(&mut ann, News::Door { invite });
        assert!(!changed(&ann));
        let invite = "vlk1".to_owned();
        room(&mut ann, News::Door { invite });
        assert!(changed(&ann));
        // A guest who lost the room sees the code in the chat.
        room(&mut ann, News::Knock(code.clone()));
        assert!(ann.query_by_label_contains(&code).is_some());

        // The friend, who is not in yet.
        ann.state_mut().room.as_mut().unwrap().entered = false;
        room(&mut ann, News::Knock(code.clone()));
        assert!(ann.query_by_label(&code).is_some());
        assert!(ann.query_by_label("Copy code").is_some());
    }

    #[test]
    fn a_window_says_why_it_is_not_let_in() {
        let (mut ann, mut other) = (window("eva"), window("eva"));
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let invite = ann.state().room.as_ref().unwrap().invite.clone();
        other.state_mut().pasted = invite.unwrap().0;
        other.run_steps(2);
        click(&mut other, "Join");
        wait(&mut [&mut other, &mut ann], "That name is taken.");
        assert_eq!(other.state().settings.last, None, "it never let us in");
        other.state_mut().pasted = "hello".into();
        other.run_steps(2);
        click(&mut other, "Join");
        assert!(other.state().room.is_none() && other.state().trouble.is_some());
    }

    #[test]
    fn nobody_enters_without_a_good_name() {
        let mut ann = window("two words");
        ann.run_steps(2);
        assert!(ann.get_by_label("Start").accesskit_node().is_disabled());
        assert!(ann.query_by_label_contains("no spaces").is_some());
        // Eleven letters, but too long.
        ann.state_mut().settings.name = "\u{65e5}".repeat(11);
        ann.run_steps(2);
        assert!(ann.query_by_label_contains("count as two").is_some());
        ann.state_mut().settings.name = "ann".into();
        ann.run_steps(2);
        assert!(!ann.get_by_label("Start").accesskit_node().is_disabled());
    }

    #[test]
    fn a_room_that_is_not_known_has_to_be_compared_first() {
        let mut ann = window("doubter");
        let room = |key| Room {
            name: "ben".into(),
            key: [key; 32],
            addrs: vec!["127.0.0.1:9".parse().unwrap()],
        };
        ann.state_mut().pick(room(1), &Known::new());
        ann.run_steps(2);
        assert!(ann.state().room.is_none(), "it went in unasked");
        assert!(ann.query_by_label(&nearby::code(&[1; 32])).is_some());
        assert!(ann.query_by_label_contains("Careful").is_none());
        click(&mut ann, "Cancel");
        assert!(ann.state().doubt.is_none() && ann.state().room.is_none());

        let known = Known::from([("ben".to_owned(), [1; 32])]);
        ann.state_mut().pick(room(2), &known);
        ann.run_steps(2);
        assert!(ann.state().room.is_none(), "it took another key");
        assert!(ann.query_by_label_contains("Careful").is_some());
        click(&mut ann, "The code is the same");
        assert!(ann.state().room.is_some());
        click(&mut ann, "Cancel");
        assert!(ann.state().room.is_none());

        ann.state_mut().pick(room(1), &known);
        assert!(ann.state().room.is_some(), "asked again");
    }

    #[test]
    fn talking_shows_and_the_volume_of_a_person_is_kept() {
        let mut ann = window("listener");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let news = |ann: &mut Harness<App>, news| {
            let app = ann.state_mut();
            app.room.as_mut().unwrap().news(news);
            ann.step();
        };
        news(&mut ann, News::Here("ben".into()));
        assert!(ann.query_by_label("ben is quiet").is_some());
        news(&mut ann, News::Heard("ben".into()));
        assert!(ann.query_by_label("ben is talking").is_some());
        sleep(TALKING);
        ann.run_steps(2);
        assert!(ann.query_by_label("ben is quiet").is_some());
        // Whom we never saw does not appear by being heard.
        news(&mut ann, News::Heard("ghost".into()));
        assert!(ann.query_by_label_contains("ghost").is_none());
        for n in 0..LINES + 50 {
            let app = ann.state_mut();
            app.room.as_mut().unwrap().say(None, n.to_string());
        }
        assert_eq!(ann.state().room.as_ref().unwrap().lines.len(), LINES);
    }

    /// While minimized nothing is drawn, only `logic` is called. What waits for `ui` piles up
    /// without end, and nobody is told that there is a message.
    #[test]
    fn news_is_taken_while_the_window_is_minimized() {
        let mut ann = window("hidden");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let ctx = ann.ctx.clone();
        let call = &ann.state().room.as_ref().unwrap().call;
        assert!(call.wish(Wish::Say("while minimized".into())));
        assert!(call.wish(Wish::Who));
        sleep(Duration::from_millis(300));
        let mut frame = eframe::Frame::_new_kittest();
        eframe::App::logic(ann.state_mut(), &ctx, &mut frame);
        let room = ann.state().room.as_ref().unwrap();
        assert!(room.call.updates.try_recv().is_err(), "left waiting");
    }

    #[test]
    fn closing_the_window_while_connecting_does_not_hang() {
        // Takes what comes and says nothing.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut ann = window("closer");
        ann.state_mut().go(Order::Join(Invite {
            addrs: vec![silent.local_addr().unwrap()],
            key: [9; 32],
            door: None,
            secret: None,
        }));
        ann.run_steps(2);
        let before = Instant::now();
        eframe::App::on_exit(ann.state_mut());
        let took = before.elapsed();
        assert!(took < Duration::from_secs(1), "took {took:?}");
    }

    /// Anybody in the room can send 64 KiB at once, and again. Laid out in full, a few
    /// dozen such messages froze the window for seconds.
    #[test]
    fn huge_messages_do_not_fill_the_window() {
        let mut ann = window("flooded");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let room = ann.state_mut().room.as_mut().unwrap();
        for _ in 0..LINES {
            room.say(Some("eve".into()), "ü ".repeat(30_000));
        }
        let kept: usize = room.lines.iter().map(|line| line.text.len()).sum();
        assert!(kept <= KEPT, "{kept} bytes kept");
        let last = &room.lines.back().unwrap().text;
        assert!(last.starts_with("ü ü") && last.ends_with('…'), "not cut");
        // What we write ourselves has to fit, or it would look sent and not be all there.
        room.draft.clear();
        let field = ann.get_by_role(egui::accesskit::Role::TextInput);
        field.focus();
        field.type_text(&"a".repeat(LONGEST + 100));
        ann.run_steps(2);
        assert_eq!(ann.state().room.as_ref().unwrap().draft.len(), LONGEST);
        let before = Instant::now();
        ann.step();
        ann.step();
        println!("two steps took {:?}", before.elapsed());
    }

    /// The list is sorted by name, so who joins may push the others down while a slider is
    /// held. The hand must not take hold of the newcomer's.
    #[test]
    fn a_slider_held_stays_with_its_person_when_others_join() {
        let mut ann = window("mixer");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let news = |ann: &mut Harness<App>, news| {
            ann.state_mut().room.as_mut().unwrap().news(news);
            ann.run_steps(2);
        };
        news(&mut ann, News::Here("zed".into()));
        let held = ann
            .get_by_role(egui::accesskit::Role::Slider)
            .rect()
            .center();
        ann.hover_at(held);
        ann.drag_at(held);
        ann.run_steps(2);
        news(&mut ann, News::Here("bob".into()));
        ann.hover_at(held + vec2(20.0, 0.0));
        ann.run_steps(2);
        ann.drop_at(held + vec2(20.0, 0.0));
        ann.run_steps(2);
        let volumes = &ann.state().volumes;
        assert_eq!(volumes.get("bob"), None, "{volumes:?}");
    }

    #[test]
    fn a_held_key_mutes_only_once() {
        let mut ann = window("holder");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        // The core would answer a wish with this note, as there is no microphone.
        let count = |ann: &Harness<App>| {
            let lines = &ann.state().room.as_ref().unwrap().lines;
            let asked = |l: &&Line| l.text.contains("You have no microphone");
            lines.iter().filter(asked).count()
        };
        ann.state_mut().room.as_mut().unwrap().microphone = Some(true);
        for repeat in [false, true, true, true] {
            ann.input_mut().events.push(egui::Event::Key {
                key: Key::M,
                physical_key: None,
                pressed: true,
                repeat,
                modifiers: Modifiers::COMMAND,
            });
            ann.step();
        }
        wait(&mut [&mut ann], "You have no microphone");
        sleep(Duration::from_millis(100));
        ann.run_steps(2);
        assert_eq!(count(&ann), 1);
    }

    #[test]
    fn closing_the_window_leaves_the_room_first() {
        let mut ann = window("closer");
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        let root = egui::ViewportId::ROOT;
        let viewport = ann.input_mut().viewports.entry(root).or_default();
        viewport.events.push(egui::ViewportEvent::Close);
        ann.step();
        assert!(ann.state().closing);
        assert!(ann.state().room.as_ref().is_none_or(|r| r.leaving));
        wait(&mut [&mut ann], "Start a room");
    }

    // ---- the sound check ----

    /// Devices of a test that are made up: they hear a voice-sized tone, and count how many
    /// are open.
    #[derive(Clone, Default)]
    struct FakeSound(Arc<AtomicUsize>);
    struct Held(Arc<AtomicUsize>);
    impl Drop for Held {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    impl Hardware for FakeSound {
        fn record(
            &mut self,
            frames: tokio::sync::mpsc::Sender<Captured>,
            _: &Tell,
        ) -> Result<Box<dyn Any>, String> {
            thread::spawn(move || {
                let frame = std::array::from_fn(|i| if i % 2 == 0 { 3000 } else { -3000 });
                while frames.blocking_send((Instant::now(), frame)).is_ok() {
                    sleep(Duration::from_millis(5));
                }
            });
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Held(self.0.clone())))
        }
        fn play(&mut self, _: Playback, _: &Tell) -> Result<Box<dyn Any>, String> {
            Err("not in this test".into())
        }
    }

    /// A window whose sound card is open, with made-up devices for the test.
    fn testing(name: &str) -> (Harness<'static, App>, FakeSound) {
        let mut ann = window(name);
        let fake = FakeSound::default();
        let theirs = fake.clone();
        ann.state_mut().sound_check = SoundCheck::with(Box::new(move |_, _, wake| {
            Check::listen(theirs.clone(), wake)
        }));
        click(&mut ann, "Sound");
        ann.run_steps(30);
        assert_eq!(fake.0.load(Ordering::SeqCst), 0, "opened without a click");
        click(&mut ann, "Test my microphone");
        wait(&mut [&mut ann], "We hear you.");
        assert_eq!(fake.0.load(Ordering::SeqCst), 1);
        (ann, fake)
    }
    fn all_closed(fake: &FakeSound) {
        for _ in 0..500 {
            if fake.0.load(Ordering::SeqCst) == 0 {
                return;
            }
            sleep(Duration::from_millis(10));
        }
        panic!("the microphone stayed open");
    }

    #[test]
    fn the_microphone_test_stops_when_asked() {
        let (mut ann, fake) = testing("tester");
        click(&mut ann, "Stop");
        all_closed(&fake);
        assert!(ann.query_by_label("Test my microphone").is_some());
    }

    #[test]
    fn the_microphone_test_stops_when_a_room_is_started() {
        let (mut ann, fake) = testing("starter");
        click(&mut ann, "Start");
        all_closed(&fake);
    }

    #[test]
    fn the_microphone_test_stops_when_the_card_or_the_window_closes() {
        let (mut ann, fake) = testing("folder");
        click(&mut ann, "Sound");
        ann.run_steps(30);
        all_closed(&fake);

        let (mut ben, fake) = testing("leaver");
        let root = egui::ViewportId::ROOT;
        let viewport = ben.input_mut().viewports.entry(root).or_default();
        viewport.events.push(egui::ViewportEvent::Close);
        ben.step();
        all_closed(&fake);
    }

    #[test]
    fn a_microphone_that_cannot_be_opened_is_said() {
        let mut ann = window("deaf");
        click(&mut ann, "Sound");
        ann.run_steps(30);
        // The real devices, asked for one that does not exist.
        click(&mut ann, "Test my microphone");
        wait(&mut [&mut ann], "The microphone cannot be used");
    }

    // ---- push to talk ----

    /// A window in a room of its own with push to talk on `key`, and a microphone as far as
    /// the window knows.
    fn talking(name: &str, key: &str) -> Harness<'static, App> {
        let mut ann = window(name);
        ann.state_mut().settings.devices.push_to_talk = true;
        ann.state_mut().settings.talk_key = Some(key.into());
        ann.input_mut().focused = true;
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        ann.state_mut().room.as_mut().unwrap().microphone = Some(true);
        ann.run_steps(2);
        ann
    }
    fn press(ann: &mut Harness<App>, key: Key, pressed: bool) {
        ann.input_mut().events.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        ann.run_steps(2);
    }
    fn held(ann: &Harness<App>) -> bool {
        let shown = ann.query_by_label_contains("is held").is_some();
        let room = ann.state().room.as_ref().unwrap();
        assert_eq!(shown, room.ptt.as_ref().unwrap().held(), "shown wrong");
        shown
    }

    #[test]
    fn in_the_window_the_key_is_held_only_while_the_window_has_it() {
        let mut ann = talking("talker", "V");
        assert!(ann.query_by_label_contains("Hold V to talk").is_some());
        assert!(
            ann.query_by_label_contains("only while this window")
                .is_some()
        );
        press(&mut ann, Key::V, true);
        assert!(held(&ann));
        press(&mut ann, Key::V, false);
        assert!(!held(&ann));

        // Another window takes over and the release never comes.
        press(&mut ann, Key::V, true);
        ann.input_mut().focused = false;
        ann.run_steps(2);
        assert!(!held(&ann));
        ann.input_mut().focused = true;
        ann.run_steps(2);
        assert!(!held(&ann), "it came back by itself");

        // Minimized, only `logic` is called.
        press(&mut ann, Key::V, true);
        let ctx = ann.ctx.clone();
        ann.input_mut().focused = false;
        ann.step();
        let mut frame = eframe::Frame::_new_kittest();
        eframe::App::logic(ann.state_mut(), &ctx, &mut frame);
        assert!(!held(&ann));
    }

    #[test]
    fn writing_the_key_in_the_chat_box_does_not_turn_the_microphone_on() {
        let mut ann = talking("writer", "V");
        let field = ann.get_by_role(egui::accesskit::Role::TextInput);
        field.focus();
        ann.run_steps(2);
        press(&mut ann, Key::V, true);
        assert!(!held(&ann));
        assert!(
            ann.query_by_label_contains("While you write here")
                .is_some()
        );

        // A key that writes nothing does count there.
        let mut ben = talking("presser", "Right Ctrl");
        ben.get_by_role(egui::accesskit::Role::TextInput).focus();
        ben.run_steps(2);
        press(&mut ben, Key::ControlRight, true);
        assert!(held(&ben));
    }

    #[test]
    fn a_muted_person_is_told_that_the_key_does_nothing() {
        let mut ann = talking("muted", "V");
        ann.state_mut().room.as_mut().unwrap().microphone = Some(false);
        press(&mut ann, Key::V, true);
        assert!(ann.query_by_label_contains("Muted: holding V").is_some());
        assert!(ann.query_by_label_contains("microphone is on").is_none());
    }

    #[test]
    fn a_key_seen_by_the_system_is_followed_while_the_window_is_elsewhere() {
        static DOWN: std::sync::LazyLock<Finger> = std::sync::LazyLock::new(Finger::default);
        let mut ann = window("gamer");
        ann.state_mut().keys = |_| Some(Box::new(DOWN.clone()));
        ann.state_mut().settings.devices.push_to_talk = true;
        click(&mut ann, "Start");
        wait(&mut [&mut ann], "Copy invite");
        ann.state_mut().room.as_mut().unwrap().microphone = Some(true);
        ann.input_mut().focused = false;
        DOWN.0.store(true, Ordering::SeqCst);
        wait(&mut [&mut ann], "is held");
        DOWN.0.store(false, Ordering::SeqCst);
        wait(&mut [&mut ann], "Hold V to talk");
        assert!(ann.query_by_label_contains("other windows too").is_some());

        click(&mut ann, "End the room");
        wait(&mut [&mut ann], "Start a room");
    }

    #[test]
    fn the_key_is_chosen_by_pressing_it_and_kept() {
        let mut ann = window("chooser");
        click(&mut ann, "Sound");
        ann.run_steps(30);
        click(&mut ann, "Hold a key to talk");
        assert!(ann.query_by_label("Key: V").is_some());
        click(&mut ann, "Change key");
        // Space presses buttons, so it cannot be it.
        press(&mut ann, Key::Space, true);
        assert!(ann.state().choosing_key);
        press(&mut ann, Key::CapsLock, true);
        assert!(ann.query_by_label("Key: Caps Lock").is_some());
        click(&mut ann, "Change key");
        press(&mut ann, Key::Escape, true);
        let kept = Settings::load(&ann.state().engine.folder);
        assert!(kept.devices.push_to_talk);
        assert_eq!(kept.talk_key.as_deref(), Some("Caps Lock"));
        click(&mut ann, "Always on");
        assert!(ann.query_by_label_contains("Key:").is_none());
    }
}
