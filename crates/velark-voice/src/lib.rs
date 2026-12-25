//! A voice chat over `velark-kit`: the rooms, the sound, and the devices. The programs
//! `velark-voice` for the terminal and `velark-app` with a window are built on it.
#![forbid(unsafe_code)]

pub mod chat;
pub mod check;
mod codec;
mod conceal;
pub mod device;
pub mod door;
mod drift;
mod echo;
mod fft;
pub mod files;
pub mod invite;
mod keep;
mod level;
pub mod nearby;
pub mod private;
mod process;
mod reach;
pub mod session;
#[cfg(test)]
mod simulation;
pub mod sound;
mod suppress;
mod talk;
