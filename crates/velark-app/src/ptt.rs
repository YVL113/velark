//! Push to talk: which key, and whether it is down.
//!
//! On Windows the system is asked whether that one key is down, which also works while a game
//! is in front, and the game still gets the key. Elsewhere only the window's own key events
//! are used, so it works only while the window is in front.
use eframe::egui::{Context, Event, Key, PointerButton};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// How often it is said again that the key is held. The core closes the microphone when it
/// has not heard so for half a second.
const AGAIN: Duration = Duration::from_millis(100);
/// How often the key is looked at.
const LOOK: Duration = Duration::from_millis(15);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Input {
    Key(Key),
    Button(PointerButton),
}

/// A key that can be chosen.
#[derive(Debug, PartialEq)]
pub struct TalkKey {
    pub name: &'static str,
    input: Input,
    /// It writes something, so it does not count while writing in the chat box.
    types: bool,
    #[cfg(windows)]
    code: winsafe::co::VK,
}

macro_rules! keys {
    ($($name:literal, $input:expr, $types:literal, $code:ident;)*) => {
        &[$(TalkKey {
            name: $name,
            input: $input,
            types: $types,
            #[cfg(windows)]
            code: winsafe::co::VK::$code,
        }),*]
    };
}

use Input::{Button, Key as K};
/// The first is the one to start with. Not M, which mutes with Ctrl, nor what presses the
/// button that has the focus.
pub static KEYS: &[TalkKey] = keys![
    "V", K(Key::V), true, CHAR_V;
    "A", K(Key::A), true, CHAR_A;
    "B", K(Key::B), true, CHAR_B;
    "C", K(Key::C), true, CHAR_C;
    "D", K(Key::D), true, CHAR_D;
    "E", K(Key::E), true, CHAR_E;
    "F", K(Key::F), true, CHAR_F;
    "G", K(Key::G), true, CHAR_G;
    "H", K(Key::H), true, CHAR_H;
    "I", K(Key::I), true, CHAR_I;
    "J", K(Key::J), true, CHAR_J;
    "K", K(Key::K), true, CHAR_K;
    "L", K(Key::L), true, CHAR_L;
    "N", K(Key::N), true, CHAR_N;
    "O", K(Key::O), true, CHAR_O;
    "P", K(Key::P), true, CHAR_P;
    "Q", K(Key::Q), true, CHAR_Q;
    "R", K(Key::R), true, CHAR_R;
    "S", K(Key::S), true, CHAR_S;
    "T", K(Key::T), true, CHAR_T;
    "U", K(Key::U), true, CHAR_U;
    "W", K(Key::W), true, CHAR_W;
    "X", K(Key::X), true, CHAR_X;
    "Y", K(Key::Y), true, CHAR_Y;
    "Z", K(Key::Z), true, CHAR_Z;
    "0", K(Key::Num0), true, CHAR_0;
    "1", K(Key::Num1), true, CHAR_1;
    "2", K(Key::Num2), true, CHAR_2;
    "3", K(Key::Num3), true, CHAR_3;
    "4", K(Key::Num4), true, CHAR_4;
    "5", K(Key::Num5), true, CHAR_5;
    "6", K(Key::Num6), true, CHAR_6;
    "7", K(Key::Num7), true, CHAR_7;
    "8", K(Key::Num8), true, CHAR_8;
    "9", K(Key::Num9), true, CHAR_9;
    "F1", K(Key::F1), false, F1;
    "F2", K(Key::F2), false, F2;
    "F3", K(Key::F3), false, F3;
    "F4", K(Key::F4), false, F4;
    "F5", K(Key::F5), false, F5;
    "F6", K(Key::F6), false, F6;
    "F7", K(Key::F7), false, F7;
    "F8", K(Key::F8), false, F8;
    "F9", K(Key::F9), false, F9;
    "F10", K(Key::F10), false, F10;
    "F11", K(Key::F11), false, F11;
    "F12", K(Key::F12), false, F12;
    "Left Shift", K(Key::ShiftLeft), true, LSHIFT;
    "Right Shift", K(Key::ShiftRight), true, RSHIFT;
    "Left Ctrl", K(Key::ControlLeft), false, LCONTROL;
    "Right Ctrl", K(Key::ControlRight), false, RCONTROL;
    "Left Alt", K(Key::AltLeft), false, LMENU;
    // AltGr writes signs.
    "Right Alt", K(Key::AltRight), true, RMENU;
    "Caps Lock", K(Key::CapsLock), false, CAPITAL;
    "Mouse button 4", Button(PointerButton::Extra1), false, XBUTTON1;
    "Mouse button 5", Button(PointerButton::Extra2), false, XBUTTON2;
];

impl TalkKey {
    /// The one of this name, or the first.
    pub fn named(name: &str) -> &'static Self {
        KEYS.iter().find(|k| k.name == name).unwrap_or(&KEYS[0])
    }

    pub fn types(&self) -> bool {
        self.types
    }

    /// Whether this event is about this key, and whether it went down.
    fn pressed_by(&self, event: &Event) -> Option<bool> {
        match (self.input, event) {
            // By what is written on it or by where it is: with Shift, 1 is let go as "!".
            (
                Input::Key(wanted),
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    ..
                },
            ) if *key == wanted || *physical_key == Some(wanted) => Some(*pressed),
            (
                Input::Button(wanted),
                Event::PointerButton {
                    button, pressed, ..
                },
            ) if *button == wanted => Some(*pressed),
            _ => None,
        }
    }
}

/// What the user pressed to choose a key.
pub enum Chosen {
    Key(&'static TalkKey),
    Cancel,
    /// Something that cannot be used.
    Refused,
}

pub fn chosen(ctx: &Context) -> Option<Chosen> {
    ctx.input(|i| {
        i.events.iter().find_map(|event| {
            let found = KEYS.iter().find(|k| k.pressed_by(event) == Some(true));
            match event {
                Event::Key {
                    key: Key::Escape,
                    pressed: true,
                    ..
                } => Some(Chosen::Cancel),
                Event::Key { pressed: true, .. } => {
                    Some(found.map_or(Chosen::Refused, Chosen::Key))
                }
                _ => found.map(Chosen::Key),
            }
        })
    })
}

/// Asks the system about one key, whatever is in front.
pub trait Keys: Send + 'static {
    fn down(&mut self) -> bool;
}

/// Nothing where only the window's events can be used.
pub fn system(key: &'static TalkKey) -> Option<Box<dyn Keys>> {
    // Tests never look at the real keyboard.
    #[cfg(all(windows, not(test)))]
    {
        struct System(winsafe::co::VK);
        impl Keys for System {
            fn down(&mut self) -> bool {
                winsafe::GetAsyncKeyState(self.0)
            }
        }
        Some(Box::new(System(key.code)))
    }
    #[cfg(not(all(windows, not(test))))]
    {
        let _ = key;
        None
    }
}

/// Says to the core whether the key is held. Returns false if that did not get through.
pub type Say = Box<dyn FnMut(bool) -> bool + Send>;

/// Turns "is held" into what is said, again and again while it is, and once when it ends.
struct Pulse {
    send: Say,
    /// When the core was last told that it is held, and not since that it is not.
    held_since: Option<Instant>,
}
impl Pulse {
    fn step(&mut self, held: bool, now: Instant) {
        if held {
            let due = self.held_since.is_none_or(|at| now - at >= AGAIN);
            if due && (self.send)(true) {
                self.held_since = Some(now);
            }
        } else if self.held_since.is_some() && (self.send)(false) {
            self.held_since = None;
        }
    }
}

/// What the window and the thread that looks at the key tell each other.
#[derive(Default)]
struct Flags {
    /// The key writes into the chat box right now.
    writing: AtomicBool,
    held: AtomicBool,
    stop: AtomicBool,
}

enum Source {
    /// A thread asks the system, so a minimized or slow window makes no difference.
    System,
    Window {
        down: bool,
        pulse: Pulse,
    },
}

/// Push to talk while in a room. Dropping it lets go.
pub struct Ptt {
    pub key: &'static TalkKey,
    source: Source,
    flags: Arc<Flags>,
}
impl Ptt {
    /// With `keys` it works whatever window is in front. `wake` is called when `held` changes.
    pub fn new(
        key: &'static TalkKey,
        keys: Option<Box<dyn Keys>>,
        send: Say,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let flags = Arc::new(Flags::default());
        let pulse = Pulse {
            send,
            held_since: None,
        };
        let source = match keys {
            Some(keys) => {
                let flags = flags.clone();
                thread::spawn(move || watch(keys, pulse, &flags, &*wake));
                Source::System
            }
            None => Source::Window { down: false, pulse },
        };
        Self { key, source, flags }
    }

    /// Whether it works while another window is in front.
    pub fn anywhere(&self) -> bool {
        matches!(self.source, Source::System)
    }

    pub fn held(&self) -> bool {
        self.flags.held.load(Ordering::Relaxed)
    }

    /// To be called for every picture, and while the window is hidden.
    pub fn update(&mut self, ctx: &Context) {
        let focused = ctx.input(|i| i.raw.focused);
        let writing = focused && self.key.types && ctx.text_edit_focused();
        self.flags.writing.store(writing, Ordering::Relaxed);
        let Source::Window { down, pulse } = &mut self.source else {
            return;
        };
        ctx.input(|i| {
            for event in &i.events {
                if let Some(pressed) = self.key.pressed_by(event) {
                    *down = pressed;
                } else if matches!(event, Event::WindowFocused(false)) {
                    *down = false;
                }
            }
            // macOS keeps the release of a key to itself while Cmd is down.
            if cfg!(target_os = "macos") && i.modifiers.mac_cmd {
                *down = false;
            }
        });
        // What is pressed while writing, or elsewhere, has to be pressed again.
        if writing || !focused {
            *down = false;
        }
        pulse.step(*down, Instant::now());
        self.flags.held.store(*down, Ordering::Relaxed);
        if *down {
            ctx.request_repaint_after(AGAIN);
        }
    }
}
impl Drop for Ptt {
    fn drop(&mut self) {
        self.flags.stop.store(true, Ordering::Relaxed);
        if let Source::Window { pulse, .. } = &mut self.source {
            pulse.step(false, Instant::now());
        }
    }
}

fn watch(mut keys: Box<dyn Keys>, mut pulse: Pulse, flags: &Flags, wake: &dyn Fn()) {
    let mut was = false;
    // A key that was pressed while writing does not count until it is pressed again.
    let mut spent = false;
    while !flags.stop.load(Ordering::Relaxed) {
        let down = keys.down();
        spent = down && (spent || flags.writing.load(Ordering::Relaxed));
        let held = down && !spent;
        pulse.step(held, Instant::now());
        if held != was {
            was = held;
            flags.held.store(held, Ordering::Relaxed);
            wake();
        }
        thread::sleep(LOOK);
    }
    pulse.step(false, Instant::now());
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::{Mutex, atomic::AtomicUsize};

    /// A keyboard of one key that the test presses.
    #[derive(Clone, Default)]
    pub struct Finger(pub Arc<AtomicBool>, Arc<AtomicUsize>);
    impl Finger {
        /// Wait until what is so now has been looked at and acted upon, however slow the
        /// computer is. That is so once a look that began after this is over.
        fn seen(&self) {
            let before = self.1.load(Ordering::SeqCst);
            until(|| self.1.load(Ordering::SeqCst) >= before + 2);
        }
    }
    impl Keys for Finger {
        fn down(&mut self) -> bool {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.load(Ordering::Relaxed)
        }
    }

    #[derive(Clone, Default)]
    struct Said(Arc<Mutex<Vec<bool>>>, Arc<AtomicBool>);
    impl Said {
        /// A channel to the core that is full while the second is set.
        fn send(&self) -> Say {
            let said = self.clone();
            Box::new(move |held| {
                let full = said.1.load(Ordering::Relaxed);
                if !full {
                    said.0.lock().unwrap().push(held);
                }
                !full
            })
        }
        fn take(&self) -> Vec<bool> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    #[test]
    fn a_held_key_is_said_again_and_again_and_let_go_once() {
        let said = Said::default();
        let mut pulse = Pulse {
            send: said.send(),
            held_since: None,
        };
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        pulse.step(false, at(0));
        for ms in [10, 20, 110, 120, 210] {
            pulse.step(true, at(ms));
        }
        pulse.step(false, at(220));
        pulse.step(false, at(400));
        assert_eq!(said.take(), [true, true, true, false]);
    }

    #[test]
    fn a_release_that_did_not_get_through_is_said_again() {
        let said = Said::default();
        let mut pulse = Pulse {
            send: said.send(),
            held_since: None,
        };
        let now = Instant::now();
        pulse.step(true, now);
        said.1.store(true, Ordering::Relaxed);
        pulse.step(false, now);
        said.1.store(false, Ordering::Relaxed);
        pulse.step(false, now);
        assert_eq!(said.take(), [true, false]);
    }

    fn until(what: impl Fn() -> bool) {
        for _ in 0..1000 {
            if what() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("never");
    }

    #[test]
    fn a_key_seen_by_the_system_needs_no_window() {
        let (finger, said) = (Finger::default(), Said::default());
        let keys = Box::new(finger.clone());
        let ptt = Ptt::new(&KEYS[0], Some(keys), said.send(), Arc::new(|| {}));
        assert!(ptt.anywhere());
        finger.0.store(true, Ordering::Relaxed);
        until(|| ptt.held());
        finger.0.store(false, Ordering::Relaxed);
        until(|| !ptt.held());
        finger.seen();
        let heard = said.take();
        assert_eq!((heard.first(), heard.last()), (Some(&true), Some(&false)));

        // Pressed while writing in the chat box, it stays without effect until pressed anew.
        ptt.flags.writing.store(true, Ordering::Relaxed);
        finger.0.store(true, Ordering::Relaxed);
        finger.seen();
        ptt.flags.writing.store(false, Ordering::Relaxed);
        finger.seen();
        assert!(!ptt.held() && said.take().is_empty());
        finger.0.store(false, Ordering::Relaxed);
        finger.seen();
        finger.0.store(true, Ordering::Relaxed);
        until(|| ptt.held());

        // Dropped while held, it lets go.
        drop(ptt);
        until(|| said.0.lock().unwrap().last() == Some(&false));
    }

    fn key(key: Key, physical: Option<Key>, pressed: bool) -> Event {
        Event::Key {
            key,
            physical_key: physical,
            pressed,
            repeat: false,
            modifiers: Default::default(),
        }
    }

    #[test]
    fn a_key_is_known_by_its_letter_or_its_place() {
        let one = TalkKey::named("1");
        assert_eq!(one.pressed_by(&key(Key::Num1, None, true)), Some(true));
        let shifted = key(Key::Exclamationmark, Some(Key::Num1), false);
        assert_eq!(one.pressed_by(&shifted), Some(false));
        assert_eq!(one.pressed_by(&key(Key::Num2, None, true)), None);
        assert_eq!(TalkKey::named("no such key").name, "V");
        let names: std::collections::HashSet<_> = KEYS.iter().map(|k| k.name).collect();
        assert_eq!(names.len(), KEYS.len());
    }
}
