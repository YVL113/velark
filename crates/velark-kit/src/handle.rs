//! How the application reaches the parts, which live in the task of the node.
use crate::{
    hub::{Hub, Parts},
    node::Error,
    part::{MemberId, Out, RoomId},
};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};

/// Requests of the application that may wait for the task.
const COMMANDS: usize = 256;

pub(crate) type Command = Box<dyn FnOnce(&mut Hub) + Send>;

/// Runs code in the task of the node. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Handle(mpsc::Sender<Command>);
impl Handle {
    pub fn new() -> (Self, mpsc::Receiver<Command>) {
        let (sender, receiver) = mpsc::channel(COMMANDS);
        (Self(sender), receiver)
    }
    /// Run `f` with the parts and return what it returns. It must not block.
    #[allow(dead_code)] // The parts will use it.
    pub async fn with<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Parts, Instant, &mut Out) -> T + Send + 'static,
    ) -> Result<T, Error> {
        self.ask(|hub| hub.with(Instant::now(), f)).await
    }
    pub async fn ask<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Hub) -> T + Send + 'static,
    ) -> Result<T, Error> {
        let (reply, answer) = oneshot::channel();
        let command: Command = Box::new(|hub| {
            // Nobody waits for the answer if the caller was cancelled.
            let _ = reply.send(f(hub));
        });
        let sent = self.0.send(command).await;
        sent.map_err(|_| Error::Closed)?;
        answer.await.map_err(|_| Error::Closed)
    }
}

/// A room of the server, or one that this client is in. Every part adds its own methods in
/// its own file. Cheap to clone, and it does not keep the room alive.
#[derive(Clone)]
#[allow(dead_code)] // The parts will use it.
pub struct Room {
    pub(crate) id: RoomId,
    pub(crate) member: Option<MemberId>,
    pub(crate) handle: Handle,
}
impl Room {
    pub fn id(&self) -> RoomId {
        self.id
    }
}
impl std::fmt::Debug for Room {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Room").field(&self.id.0).finish()
    }
}
