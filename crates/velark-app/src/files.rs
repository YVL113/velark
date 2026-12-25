//! Files in the chat: choosing one, and the card of one that is offered.
use crate::{
    app::{CARD, QUIET, main_button},
    engine::{Call, Wake},
};
use eframe::egui::{Frame, Label, ProgressBar, RichText, TextWrapMode, Ui};
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver},
    thread,
};
use velark_voice::{chat::Wish, files::size_text};

pub enum State {
    Offered,
    /// So much of it is here.
    Coming(u64),
    Saved(PathBuf),
    /// `gone` if it cannot be asked for again.
    Over {
        why: String,
        gone: bool,
    },
}

/// A file that somebody offers.
pub struct Shared {
    pub number: u32,
    pub state: State,
    size: u64,
    ours: bool,
}
impl Shared {
    pub fn new(number: u32, size: u64, ours: bool) -> Self {
        Self {
            number,
            state: State::Offered,
            size,
            ours,
        }
    }

    pub fn show(&mut self, ui: &mut Ui, name: &str, call: &Call, downloads: &Path) {
        Frame::new()
            .fill(CARD)
            .corner_radius(8)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_max_width(420.0);
                ui.label(RichText::new(size_text(self.size)).color(QUIET));
                // All of it, since the end says what kind of file it is.
                ui.add(Label::new(RichText::new(name).strong()).wrap_mode(TextWrapMode::Wrap));
                ui.push_id(self.number, |ui| self.below(ui, call, downloads));
            });
    }

    fn below(&mut self, ui: &mut Ui, call: &Call, downloads: &Path) {
        let mut get = false;
        let mut stop = false;
        match &self.state {
            State::Offered if self.ours => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Offered to everybody here.").color(QUIET));
                    stop = ui.button("Take back").clicked();
                });
            }
            State::Offered => get = main_button(ui, true, "Save"),
            State::Coming(done) => {
                ui.horizontal(|ui| {
                    let part = *done as f32 / self.size as f32;
                    ui.add(
                        ProgressBar::new(part)
                            .desired_width(250.0)
                            .show_percentage(),
                    );
                    stop = ui.button("Stop").clicked();
                });
            }
            State::Saved(path) => {
                ui.horizontal(|ui| {
                    let saved = path.file_name().unwrap_or_default().to_string_lossy();
                    let text = format!("Saved in your downloads as {saved}");
                    let text = RichText::new(text).color(QUIET);
                    ui.add(Label::new(text).wrap_mode(TextWrapMode::Wrap));
                });
                // The folder and not the file: what others send is not started from here.
                if ui.button("Open the folder").clicked()
                    && let Some(folder) = path.parent()
                {
                    open_folder(folder);
                }
            }
            State::Over { why, gone } => {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(format!("Not there: {why}.")).color(QUIET));
                    get = !gone && ui.button("Save").clicked();
                });
            }
        }
        if get && call.wish(Wish::Get(self.number, downloads.to_owned())) {
            self.state = State::Coming(0);
        }
        if stop {
            call.wish(Wish::Stop(self.number));
        }
    }
}

/// Where browsers save files too.
pub fn downloads() -> PathBuf {
    env::home_dir().unwrap_or_default().join("Downloads")
}

fn open_folder(folder: &Path) {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Ok(mut child) = Command::new(program).arg(folder).spawn() {
        // Otherwise it would stay in the list of processes on some systems.
        thread::spawn(move || child.wait());
    }
}

/// The window of the system in which to choose files.
pub fn choose() -> Vec<PathBuf> {
    let dialog = rfd::FileDialog::new().set_title("Offer to everybody in the room");
    dialog.pick_files().unwrap_or_default()
}

/// Asks beside the window, which goes on meanwhile. macOS only allows it in the window.
pub fn ask(choose: fn() -> Vec<PathBuf>, wake: Wake) -> Receiver<Vec<PathBuf>> {
    let (chosen, files) = mpsc::channel();
    let ask = move || {
        let _ = chosen.send(choose());
        wake();
    };
    if cfg!(target_os = "macos") {
        ask();
    } else {
        thread::spawn(ask);
    }
    files
}
