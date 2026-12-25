//! Sessions that were closed here, in case the goodbye was lost.
//!
//! Nothing is sent unasked. A peer that still sends has not heard, so it gets the same
//! CLOSE packet again instead of waiting for its idle timeout.
use crate::{
    endpoint::ConnId,
    time::{Duration, Instant},
};
use std::{collections::HashMap, net::SocketAddr};

/// Wait before the second answer, doubled for each further one. Without keys left, data
/// cannot be told from the goodbye of a peer that closed as well. Two such ends must not
/// keep each other busy.
const FIRST_WAIT: Duration = Duration::from_millis(50);

struct Goodbye {
    addr: SocketAddr,
    packet: Vec<u8>,
    until: Instant,
    next_at: Instant,
    wait: Duration,
}

#[derive(Default)]
pub(crate) struct Goodbyes(HashMap<ConnId, Goodbye>);

impl Goodbyes {
    /// Remember `packet` until `until`, unless there are `most` others already.
    pub fn insert(
        &mut self,
        now: Instant,
        id: ConnId,
        addr: SocketAddr,
        packet: &[u8],
        until: Instant,
        most: usize,
    ) {
        if self.0.len() >= most {
            self.0.retain(|_, g| g.until > now);
        }
        if self.0.len() < most {
            let goodbye = Goodbye {
                addr,
                packet: packet.to_vec(),
                until,
                next_at: now,
                wait: FIRST_WAIT,
            };
            self.0.insert(id, goodbye);
        }
    }

    /// The answer to a packet for session `id`, if there is one. It is shorter than nearly
    /// every packet that causes it, and goes nowhere but to the address of the peer.
    pub fn answer(&mut self, now: Instant, id: ConnId, from: SocketAddr) -> Option<&[u8]> {
        let g = self.0.get_mut(&id)?;
        if g.addr != from || g.next_at > now || g.until <= now {
            return None;
        }
        g.next_at = now + g.wait;
        g.wait = g.wait * 2;
        Some(&g.packet)
    }
}
