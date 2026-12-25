//! Velark's voice chat with a window.
#![forbid(unsafe_code)]
// Without this, Windows opens a terminal beside the window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod chimes;
mod engine;
mod files;
mod ptt;
mod report;
mod settings;
mod sound_check;

use app::App;
use eframe::egui::{IconData, ViewportBuilder};
use engine::Engine;
use std::process::ExitCode;

/// Three bars of sound on a green tile.
fn icon() -> IconData {
    const SIDE: i32 = 64;
    let mut rgba = Vec::with_capacity((SIDE * SIDE * 4) as usize);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let bar = [(14, 10), (28, 22), (42, 14)]
                .iter()
                .any(|&(left, half)| (left..left + 8).contains(&x) && (y - 32).abs() < half);
            rgba.extend(if bar {
                [255; 4]
            } else {
                [0x1f, 0x8a, 0x5b, 0xff]
            });
        }
    }
    IconData {
        rgba,
        width: SIDE as u32,
        height: SIDE as u32,
    }
}

fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--version") {
        println!("velark-app {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let engine = match Engine::new(settings::folder()) {
        Ok(engine) => engine,
        Err(e) => {
            eprintln!("cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_inner_size([860.0, 620.0])
            .with_min_inner_size([560.0, 420.0])
            .with_icon(icon()),
        ..Default::default()
    };
    let run = eframe::run_native(
        "Velark",
        options,
        Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx, engine)))),
    );
    match run {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cannot open a window: {e}");
            ExitCode::FAILURE
        }
    }
}
