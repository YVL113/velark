//! "Test my microphone" on the start screen.
use eframe::egui::{Color32, ProgressBar, RichText, Ui};
use velark_voice::{
    check::{Check, Phase, Real, Status, Verdict, Wake},
    session::Devices,
};

/// Starts a test: to hear oneself, or else only to look at the level.
pub type Open = Box<dyn Fn(&Devices, bool, Wake) -> Check>;

pub struct SoundCheck {
    open: Open,
    check: Option<Check>,
}
impl Default for SoundCheck {
    fn default() -> Self {
        Self::with(Box::new(|devices, hear, wake| {
            let real = Real {
                mic: devices.mic.clone(),
                speakers: devices.speakers.clone(),
            };
            if hear {
                Check::hear_myself(real, devices.raw, wake)
            } else {
                Check::listen(real, wake)
            }
        }))
    }
}
impl SoundCheck {
    pub fn with(open: Open) -> Self {
        Self { open, check: None }
    }

    /// Closes its devices, without waiting for them.
    pub fn stop(&mut self) {
        self.check = None;
    }

    pub fn show(&mut self, ui: &mut Ui, devices: &Devices, wake: &Wake) {
        let status = self.check.as_ref().map(Check::status);
        let running = status.as_ref().is_some_and(|s| s.phase.running());
        let (mut test, mut hear, mut stop) = (false, false, false);
        ui.horizontal(|ui| {
            if running {
                stop = ui.button("Stop").clicked();
            } else {
                test = ui.button("Test my microphone").clicked();
                hear = ui
                    .button("Hear myself")
                    .on_hover_text("Records 3 seconds and plays them back once.")
                    .clicked();
            }
        });
        if let Some(status) = status {
            if matches!(status.phase, Phase::Listening | Phase::Recording(_)) {
                let bar = ProgressBar::new(status.level).desired_width(300.0);
                ui.add(bar.fill(color(&status)));
            }
            ui.label(RichText::new(words(&status)).color(color(&status)));
        }
        if test || hear {
            self.check = Some((self.open)(devices, hear, wake.clone()));
        } else if stop {
            self.stop();
        }
    }
}

fn color(status: &Status) -> Color32 {
    let heard = matches!(status.phase, Phase::Listening | Phase::Recording(_));
    match (&status.phase, status.verdict) {
        (Phase::MicrophoneFailed(_) | Phase::SpeakersFailed(_), _) => crate::app::RED,
        (Phase::Unheard, _) => crate::app::AMBER,
        (_, Some(Verdict::Good)) if heard && !status.deaf => crate::app::GREEN,
        (_, Some(Verdict::Dead | Verdict::Quiet | Verdict::Loud)) if heard => crate::app::AMBER,
        _ if heard && status.deaf => crate::app::AMBER,
        _ => crate::app::QUIET,
    }
}

fn words(status: &Status) -> String {
    let heard = if status.deaf {
        "The microphone sends nothing. Is it plugged in, and does the system allow it?"
    } else {
        match status.verdict {
            None | Some(Verdict::Nothing) => "Nothing yet: say something.",
            Some(Verdict::Dead) => {
                "Only silence arrives. Is the microphone switched off or muted, or does the \
                 system not allow it?"
            }
            Some(Verdict::Quiet) => "Very quiet: move closer or turn it up.",
            Some(Verdict::Good) => "We hear you.",
            Some(Verdict::Loud) => "Too loud: move away or turn it down.",
        }
    };
    match &status.phase {
        Phase::Opening => "Opening the microphone ...".into(),
        Phase::Listening => heard.into(),
        Phase::Recording(left) => format!("Recording, {left} s to go. {heard}"),
        Phase::Playing => "Playing it back ...".into(),
        Phase::Played => "That is how your friends would hear you.".into(),
        Phase::Unheard => "Your friends would have heard nothing of that. Speak up or move \
                           closer, and try again."
            .into(),
        Phase::MicrophoneFailed(why) => format!("The microphone cannot be used: {why}"),
        Phase::SpeakersFailed(why) => format!("The speakers cannot be used: {why}"),
        Phase::TimedOut => "The test stopped after a minute.".into(),
    }
}
