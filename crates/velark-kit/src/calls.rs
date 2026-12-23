//! Requests with an answer, which run at most once. Not built yet, see `docs/framework.md`.
use crate::{
    hello::Limits,
    part::{Out, Part, PeerId, Role, Violation},
};
use std::time::Instant;

pub(crate) struct Calls;
impl Calls {
    pub fn new(_role: Role, _limits: &Limits) -> Self {
        Self
    }
}
impl Part for Calls {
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
