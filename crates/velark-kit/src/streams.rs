//! Voice and video frames that arrive in time or not at all. Not built yet, see `docs/framework.md`.
use crate::{
    hello::Limits,
    part::{Out, Part, PeerId, Role, Violation},
};
use std::time::Instant;

pub(crate) struct Streams;
impl Streams {
    pub fn new(_role: Role, _limits: &Limits) -> Self {
        Self
    }
}
impl Part for Streams {
    fn receive(
        &mut self,
        _now: Instant,
        _from: PeerId,
        _kind: u8,
        _body: &[u8],
        _out: &mut Out,
    ) -> Result<(), Violation> {
        Err(Violation)
    }
}
