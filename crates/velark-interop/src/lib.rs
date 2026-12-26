//! Independent, test-only implementation of the ordinary Velark handshake and DATA.
#![forbid(unsafe_code)]
#![cfg(test)]

mod client;
mod early;
mod endpoint;
mod fragments;
mod message;
mod moving;
mod repair;
mod repairing;
mod vectors;
