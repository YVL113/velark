//! Experimental framework for rooms, shared state, calls and streams.
#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

pub mod calls;
mod event;
mod handle;
mod hello;
mod hub;
mod node;
mod part;
pub mod rooms;
pub mod state;
pub mod streams;
mod wire;

#[cfg(test)]
mod sim;

pub use event::{Event, Reason};
pub use handle::Room;
pub use hello::Limits;
pub use node::{Error, Node};
pub use part::{MemberId, PeerId, RoomId};
pub use velark_native::{Identity, PublicKey};
