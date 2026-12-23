//! Values that every member of a room ends up with. Not built yet, see `docs/framework.md`.
use crate::{
    hello::Limits,
    part::{Out, Part, PeerId, Role, Violation},
};
use std::time::Instant;

pub(crate) struct State;
impl State {
    pub fn new(_role: Role, _limits: &Limits) -> Self {
        Self
    }
}
impl Part for State {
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
