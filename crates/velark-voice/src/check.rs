//! Testing the microphone before entering a room: how loud it hears, and how a short take
//! sounds after the cleaning that a call uses. Only `Real` touches devices; the rest takes
//! whatever samples it is given.
use crate::{
    chat::{News, Tell},
    device::{self, Captured},
    process::{Gate, Processor},
    sound::FRAME,
};
use std::{
    any::Any,
    collections::VecDeque,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::mpsc::{self, error::TryRecvError};

/// A test ends by itself, so that no microphone stays open for having been forgotten.
pub const LONGEST: Duration = Duration::from_secs(60);
/// Frames of a take, 3 s.
const TAKE: usize = 150;
/// Frames that are judged together, 1.5 s, so that the words do not flicker.
const JUDGED: usize = 75;
/// A microphone that delivers nothing for this long is said to.
const DEAF: Duration = Duration::from_secs(2);

/// What the microphone hears, judged by the loudest of the last moments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Not a sound at all, not even hiss: switched off, or the system holds it back.
    Dead,
    /// Only the noise of a room.
    Nothing,
    Quiet,
    Good,
    Loud,
}

#[derive(Default)]
struct Meter {
    /// Loudness in dB below the loudest, and whether it hit the ceiling.
    recent: VecDeque<(f32, bool)>,
}
impl Meter {
    /// Returns the loudness of this frame, from 0 to 1, for a bar.
    fn hear(&mut self, frame: &[i16; FRAME]) -> f32 {
        let power = frame.iter().map(|&s| f32::from(s).powi(2)).sum::<f32>() / FRAME as f32;
        let loudness = 10.0 * (power / 32768.0f32.powi(2)).log10();
        let clipped = frame.iter().filter(|s| s.unsigned_abs() >= 32_700).count() > 4;
        if self.recent.len() == JUDGED {
            self.recent.pop_front();
        }
        self.recent.push_back((loudness, clipped));
        (1.0 + loudness / 60.0).clamp(0.0, 1.0)
    }
    fn verdict(&self) -> Verdict {
        let loudest = self
            .recent
            .iter()
            .map(|r| r.0)
            .fold(f32::NEG_INFINITY, f32::max);
        if self.recent.iter().any(|r| r.1) || loudest > -9.0 {
            Verdict::Loud
        } else if loudest == f32::NEG_INFINITY {
            Verdict::Dead
        } else if loudest < -50.0 {
            Verdict::Nothing
        } else if loudest < -36.0 {
            Verdict::Quiet
        } else {
            Verdict::Good
        }
    }
}

/// What is recorded to be played back, as the others would get it.
struct Take {
    clean: Option<(Processor, Gate)>,
    sound: Vec<i16>,
    frames: usize,
    /// Whether anything of it would have been sent.
    sent: bool,
}
impl Take {
    fn new(raw: bool) -> Self {
        Self {
            clean: (!raw).then(Default::default),
            sound: vec![0; TAKE * FRAME],
            frames: 0,
            sent: false,
        }
    }
    /// Returns whether it is full.
    fn push(&mut self, frame: &[i16; FRAME]) -> bool {
        const LENGTH: Duration = Duration::from_millis(20);
        if self.frames == TAKE {
            return true;
        }
        let at = LENGTH * self.frames as u32;
        let (sound, sent) = (&mut self.sound, &mut self.sent);
        let mut put = |at: Duration, frame: &[i16; FRAME]| {
            let start = (at.as_millis() / LENGTH.as_millis()) as usize * FRAME;
            if let Some(place) = sound.get_mut(start..start + FRAME) {
                place.copy_from_slice(frame);
                *sent = true;
            }
        };
        match &mut self.clean {
            None => put(at, frame),
            Some((processor, gate)) => {
                // Nothing plays meanwhile, so there is no echo to hand over.
                let far = vec![0.0; processor.wanted()];
                let (frame, speech) = processor.process(frame, &far);
                gate.push(at, frame, speech, put);
            }
        }
        self.frames += 1;
        self.frames == TAKE
    }
}

/// A take on its way to the speakers.
pub struct Playback {
    sound: Vec<i16>,
    at: usize,
    done: Arc<AtomicBool>,
}
impl device::Source for Playback {
    fn next_sample(&mut self) -> f32 {
        let sample = self.sound.get(self.at).copied();
        self.at += 1;
        if sample.is_none() {
            self.done.store(true, Ordering::Relaxed);
        }
        f32::from(sample.unwrap_or(0)) / 32768.0
    }
}

/// The devices of a test. What is returned keeps one open until it is dropped.
pub trait Hardware: Send + 'static {
    fn record(
        &mut self,
        frames: mpsc::Sender<Captured>,
        tell: &Tell,
    ) -> Result<Box<dyn Any>, String>;
    fn play(&mut self, sound: Playback, tell: &Tell) -> Result<Box<dyn Any>, String>;
}

/// The devices of this computer, by a part of their names.
pub struct Real {
    pub mic: Option<String>,
    pub speakers: Option<String>,
}
impl Hardware for Real {
    fn record(
        &mut self,
        frames: mpsc::Sender<Captured>,
        tell: &Tell,
    ) -> Result<Box<dyn Any>, String> {
        let stream = device::record(frames, self.mic.as_deref(), device::complain(tell));
        Ok(Box::new(stream.map_err(|e| e.to_string())?))
    }
    fn play(&mut self, sound: Playback, tell: &Tell) -> Result<Box<dyn Any>, String> {
        let sound = Arc::new(Mutex::new(sound));
        let stream = device::play(sound, self.speakers.as_deref(), device::complain(tell));
        Ok(Box::new(stream.map_err(|e| e.to_string())?))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    /// The system is opening the microphone.
    Opening,
    Listening,
    /// Recording a take, with so many seconds to go.
    Recording(u32),
    Playing,
    /// The take has been played.
    Played,
    /// A take of which the others would have heard nothing.
    Unheard,
    MicrophoneFailed(String),
    SpeakersFailed(String),
    /// It ran for `LONGEST`.
    TimedOut,
}
impl Phase {
    /// Whether a device may be open, or about to be.
    pub fn running(&self) -> bool {
        matches!(
            self,
            Self::Opening | Self::Listening | Self::Recording(_) | Self::Playing
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub phase: Phase,
    /// From 0 to 1, for a bar.
    pub level: f32,
    /// Nothing until something has arrived.
    pub verdict: Option<Verdict>,
    /// No sound arrives at all.
    pub deaf: bool,
}

/// Called when there is something new to look at.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct Shared {
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
    wake: Wake,
}
impl Shared {
    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn set(&self, change: impl FnOnce(&mut Status)) {
        change(&mut self.status());
        (self.wake)();
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// A running test, on a thread of its own since devices can take seconds. Dropping it stops
/// it without waiting.
pub struct Check(Shared);
impl Check {
    /// Show what the microphone hears.
    pub fn listen(hardware: impl Hardware, wake: Wake) -> Self {
        Self::start(hardware, None, LONGEST, wake)
    }
    /// Record 3 s, then play them once. `raw` as in a call.
    pub fn hear_myself(hardware: impl Hardware, raw: bool, wake: Wake) -> Self {
        Self::start(hardware, Some(raw), LONGEST, wake)
    }
    fn start(hardware: impl Hardware, take: Option<bool>, limit: Duration, wake: Wake) -> Self {
        let status = Status {
            phase: Phase::Opening,
            level: 0.0,
            verdict: None,
            deaf: false,
        };
        let shared = Shared {
            status: Arc::new(Mutex::new(status)),
            stop: Arc::default(),
            wake,
        };
        let theirs = shared.clone();
        thread::spawn(move || {
            let end = run(hardware, take.map(Take::new), limit, &theirs);
            if let Some(phase) = end {
                theirs.set(|status| {
                    status.phase = phase;
                    status.level = 0.0;
                });
            }
        });
        Self(shared)
    }
    pub fn status(&self) -> Status {
        self.0.status().clone()
    }
}
impl Drop for Check {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Relaxed);
    }
}

/// Returns how it ended, or nothing if it was stopped.
fn run(
    mut hardware: impl Hardware,
    mut take: Option<Take>,
    limit: Duration,
    shared: &Shared,
) -> Option<Phase> {
    let started = Instant::now();
    let broke = Arc::new(Mutex::new(None));
    let tell: Tell = {
        let broke = broke.clone();
        Arc::new(move |news| {
            if let News::Note(text) = news {
                *broke.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
            }
        })
    };
    let failure = || broke.lock().unwrap_or_else(|e| e.into_inner()).take();
    let (send, mut frames) = mpsc::channel(8);
    // It may have been stopped while the thread got going.
    if shared.stopped() {
        return None;
    }
    let microphone = match hardware.record(send, &tell) {
        Ok(stream) => stream,
        Err(why) => return Some(Phase::MicrophoneFailed(why)),
    };
    let mut meter = Meter::default();
    let mut last = Instant::now();
    loop {
        if shared.stopped() {
            return None;
        }
        if started.elapsed() >= limit {
            return Some(Phase::TimedOut);
        }
        if let Some(why) = failure() {
            return Some(Phase::MicrophoneFailed(why));
        }
        match frames.try_recv() {
            Ok((_, frame)) => {
                last = Instant::now();
                let level = meter.hear(&frame);
                let full = take.as_mut().is_some_and(|take| take.push(&frame));
                shared.set(|status| {
                    status.phase = match &take {
                        Some(take) => {
                            let left = (TAKE - take.frames).div_ceil(50);
                            Phase::Recording(left as u32)
                        }
                        None => Phase::Listening,
                    };
                    status.level = level;
                    status.verdict = Some(meter.verdict());
                    status.deaf = false;
                });
                if full {
                    break;
                }
            }
            Err(TryRecvError::Empty) => {
                if last.elapsed() >= DEAF && !shared.status().deaf {
                    shared.set(|status| {
                        status.deaf = true;
                        status.level = 0.0;
                    });
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(TryRecvError::Disconnected) => {
                let why = failure().unwrap_or_else(|| "it stopped working".into());
                return Some(Phase::MicrophoneFailed(why));
            }
        }
    }
    // Closed before anything plays, so that it does not hear itself.
    drop(microphone);
    let take = take?;
    if !take.sent {
        return Some(Phase::Unheard);
    }
    let length = Duration::from_millis(20) * TAKE as u32;
    let done = Arc::new(AtomicBool::new(false));
    let sound = Playback {
        sound: take.sound,
        at: 0,
        done: done.clone(),
    };
    if shared.stopped() {
        return None;
    }
    let speakers = match hardware.play(sound, &tell) {
        Ok(stream) => stream,
        Err(why) => return Some(Phase::SpeakersFailed(why)),
    };
    shared.set(|status| {
        status.phase = Phase::Playing;
        status.level = 0.0;
        status.verdict = None;
    });
    let playing = Instant::now();
    while !done.load(Ordering::Relaxed) {
        if shared.stopped() {
            return None;
        }
        if started.elapsed() >= limit || playing.elapsed() >= length * 2 {
            return Some(Phase::SpeakersFailed("they do not play".into()));
        }
        if let Some(why) = failure() {
            return Some(Phase::SpeakersFailed(why));
        }
        thread::sleep(Duration::from_millis(5));
    }
    // What the device has taken is still to be heard.
    thread::sleep(Duration::from_millis(200));
    drop(speakers);
    Some(Phase::Played)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Source;

    fn flat(value: i16) -> [i16; FRAME] {
        std::array::from_fn(|i| if i % 2 == 0 { value } else { -value })
    }

    fn judged(value: i16) -> Verdict {
        let mut meter = Meter::default();
        meter.hear(&flat(value));
        meter.verdict()
    }

    #[test]
    fn a_level_is_judged_in_words() {
        assert_eq!(judged(0), Verdict::Dead);
        assert_eq!(judged(30), Verdict::Nothing);
        assert_eq!(judged(200), Verdict::Quiet);
        assert_eq!(judged(3000), Verdict::Good);
        assert_eq!(judged(20_000), Verdict::Loud);
        assert_eq!(judged(i16::MAX), Verdict::Loud);
    }

    #[test]
    fn a_word_is_remembered_for_a_moment_and_then_forgotten() {
        let mut meter = Meter::default();
        meter.hear(&flat(3000));
        for _ in 1..JUDGED {
            meter.hear(&flat(30));
        }
        assert_eq!(meter.verdict(), Verdict::Good);
        assert!(meter.hear(&flat(30)) < 0.1);
        assert_eq!(meter.verdict(), Verdict::Nothing);
        assert_eq!(meter.recent.len(), JUDGED);
    }

    #[test]
    fn a_take_keeps_what_would_be_sent_and_nothing_else() {
        let mut raw = Take::new(true);
        for n in 0..TAKE {
            assert_eq!(raw.push(&flat(n as i16)), n == TAKE - 1);
        }
        assert!(raw.sent);
        assert_eq!(raw.sound.len(), TAKE * FRAME);
        assert_eq!(raw.sound[7 * FRAME], 7);
        // A full take takes no more.
        assert!(raw.push(&flat(1)));

        // A steady silence is not speech, so a call would not send it.
        let mut clean = Take::new(false);
        while !clean.push(&flat(0)) {}
        assert!(!clean.sent);
    }

    /// Devices made of made-up samples.
    #[derive(Clone, Default)]
    struct Fake {
        value: i16,
        /// Frames delivered, or for ever.
        frames: Option<usize>,
        no_mic: bool,
        no_speakers: bool,
        open: Arc<std::sync::atomic::AtomicUsize>,
        played: Arc<Mutex<Vec<f32>>>,
    }
    struct Open(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for Open {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    impl Fake {
        fn opened(&self) -> Box<dyn Any> {
            self.open.fetch_add(1, Ordering::SeqCst);
            Box::new(Open(self.open.clone()))
        }
        fn open(&self) -> usize {
            self.open.load(Ordering::SeqCst)
        }
    }
    impl Hardware for Fake {
        fn record(
            &mut self,
            frames: mpsc::Sender<Captured>,
            _: &Tell,
        ) -> Result<Box<dyn Any>, String> {
            if self.no_mic {
                return Err("unplugged".into());
            }
            let (value, count) = (self.value, self.frames);
            thread::spawn(move || {
                for _ in 0..count.unwrap_or(usize::MAX) {
                    if frames.blocking_send((Instant::now(), flat(value))).is_err() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                // A real one stays open, and only says nothing.
                while !frames.is_closed() {
                    thread::sleep(Duration::from_millis(5));
                }
            });
            Ok(self.opened())
        }
        fn play(&mut self, mut sound: Playback, _: &Tell) -> Result<Box<dyn Any>, String> {
            if self.no_speakers {
                return Err("no speakers".into());
            }
            assert_eq!(self.open(), 0, "the microphone is still open");
            let played = self.played.clone();
            thread::spawn(move || {
                let mut heard = vec![];
                while !sound.done.load(Ordering::Relaxed) {
                    heard.push(sound.next_sample());
                }
                *played.lock().unwrap() = heard;
            });
            Ok(self.opened())
        }
    }

    fn wait(check: &Check, what: impl Fn(&Status) -> bool) -> Status {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let status = check.status();
            if what(&status) {
                return status;
            }
            assert!(Instant::now() < until, "stuck at {status:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn closes(fake: &Fake) {
        let until = Instant::now() + Duration::from_secs(5);
        while fake.open() > 0 {
            assert!(Instant::now() < until, "a device stayed open");
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn quiet() -> Wake {
        Arc::new(|| {})
    }

    #[test]
    fn listening_says_what_it_hears_until_it_is_dropped() {
        let fake = Fake {
            value: 3000,
            ..Default::default()
        };
        let check = Check::listen(fake.clone(), quiet());
        let status = wait(&check, |s| s.verdict.is_some());
        assert_eq!(status.phase, Phase::Listening);
        assert_eq!(status.verdict, Some(Verdict::Good));
        assert!(status.level > 0.5 && fake.open() == 1);
        drop(check);
        closes(&fake);
    }

    #[test]
    fn a_test_that_is_forgotten_ends_by_itself() {
        let fake = Fake::default();
        let limit = Duration::from_millis(100);
        let check = Check::start(fake.clone(), None, limit, quiet());
        wait(&check, |s| s.phase == Phase::TimedOut);
        closes(&fake);
    }

    #[test]
    fn a_take_is_played_once_after_the_microphone_is_closed() {
        let fake = Fake {
            value: 3000,
            ..Default::default()
        };
        let check = Check::hear_myself(fake.clone(), true, quiet());
        wait(&check, |s| s.phase == Phase::Played);
        closes(&fake);
        let played = fake.played.lock().unwrap();
        assert!(played.len() >= TAKE * FRAME);
        assert!(played[FRAME].abs() > 0.08);
    }

    #[test]
    fn a_failure_says_which_device() {
        let fake = Fake {
            no_mic: true,
            ..Default::default()
        };
        let check = Check::listen(fake, quiet());
        let status = wait(&check, |s| !s.phase.running());
        assert_eq!(status.phase, Phase::MicrophoneFailed("unplugged".into()));

        let fake = Fake {
            value: 3000,
            no_speakers: true,
            ..Default::default()
        };
        let check = Check::hear_myself(fake.clone(), true, quiet());
        let status = wait(&check, |s| !s.phase.running());
        assert_eq!(status.phase, Phase::SpeakersFailed("no speakers".into()));
        closes(&fake);
    }

    #[test]
    fn a_microphone_that_sends_nothing_is_said_to() {
        let fake = Fake {
            frames: Some(0),
            ..Default::default()
        };
        let check = Check::listen(fake, quiet());
        wait(&check, |s| s.deaf);
    }

    #[test]
    fn nothing_to_hear_is_not_played() {
        let fake = Fake::default();
        let check = Check::hear_myself(fake.clone(), false, quiet());
        wait(&check, |s| s.phase == Phase::Unheard);
        closes(&fake);
        assert!(fake.played.lock().unwrap().is_empty());
    }
}
