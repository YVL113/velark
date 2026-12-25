//! Runs the voice chat beside the window, which must never wait.
use std::{
    fs, io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self as std_mpsc, Receiver},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{
    runtime::Runtime,
    sync::{mpsc, oneshot},
};
use velark_voice::{
    chat::{Failure, News, Tell, Wish},
    device,
    invite::Invite,
    nearby::{Known, Room},
    session::{self, Devices, Opening},
};

const KEY_FILE: &str = "room.key";
const KNOWN_FILE: &str = "known-rooms.txt";
/// How long closing the window may wait for the port on the router to close.
const PATIENCE: Duration = Duration::from_secs(6);

/// Called when there is something new to look at.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Which room to be in.
pub enum Order {
    Open {
        internet: bool,
        nearby: bool,
    },
    Join(Invite),
    /// The user has compared its code, or was there before.
    Enter(Room),
}

pub enum Update {
    News(News),
    /// The last one.
    Over(Result<(), String>),
}

/// Being in a room, or on the way there. Dropping it leaves.
pub struct Call {
    wishes: mpsc::Sender<Wish>,
    pub updates: Receiver<Update>,
    /// Dropped to give up without a word.
    _giving_up: oneshot::Sender<()>,
}
impl Call {
    /// False if it did not get through. It never waits.
    pub fn wish(&self, wish: Wish) -> bool {
        self.wishes.try_send(wish).is_ok()
    }
    /// How push to talk says whether the key is held. It does not keep the call going.
    pub fn talker(&self) -> Box<dyn FnMut(bool) -> bool + Send> {
        let wishes = self.wishes.downgrade();
        Box::new(move |held| {
            wishes
                .upgrade()
                .is_some_and(|w| w.try_send(Wish::Talk(held)).is_ok())
        })
    }
    /// Leave, and wait a moment for it to be tidied up.
    pub fn finish(self) {
        self.wish(Wish::Leave);
        let until = Instant::now() + PATIENCE;
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match self.updates.recv_timeout(left) {
                Ok(Update::News(_)) => {}
                _ => break,
            }
        }
    }
}

pub struct Engine {
    runtime: Runtime,
    pub folder: PathBuf,
    /// Where our own rooms listen.
    pub addr: SocketAddr,
}
impl Engine {
    pub fn new(folder: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&folder)?;
        Ok(Self {
            runtime: Runtime::new()?,
            folder,
            addr: SocketAddr::from(([0, 0, 0, 0], 7000)),
        })
    }

    pub fn start(&self, order: Order, name: &str, devices: &Devices, wake: Wake) -> Call {
        let (wishes, wished) = mpsc::channel(256);
        let (update, updates) = std_mpsc::channel();
        let (giving_up, given_up) = oneshot::channel::<()>();
        let tell: Tell = {
            let (update, wake) = (update.clone(), wake.clone());
            Arc::new(move |news| {
                let _ = update.send(Update::News(news));
                wake();
            })
        };
        let (name, devices) = (name.to_owned(), devices.clone());
        let (folder, addr) = (self.folder.clone(), self.addr);
        let handle = self.runtime.handle().clone();
        // Sound devices may not move between threads, so each call has its own.
        thread::spawn(move || {
            let done = handle.block_on(async {
                let work = be_in(&folder, addr, order, &name, &devices, wished, tell);
                tokio::select! {
                    done = work => done.map_err(|e| e.to_string()),
                    _ = given_up => Ok(()),
                }
            });
            let _ = update.send(Update::Over(done));
            wake();
        });
        Call {
            wishes,
            updates,
            _giving_up: giving_up,
        }
    }

    /// The rooms in this network that want to be found, and those known from before.
    pub fn find(&self, wake: Wake) -> Receiver<Result<(Vec<Room>, Known), String>> {
        let (send, found) = std_mpsc::channel();
        let known_file = self.folder.join(KNOWN_FILE);
        self.runtime.spawn(async move {
            let rooms = session::find().await;
            let both = rooms.and_then(|rooms| Ok((rooms, session::known(&known_file)?)));
            let _ = send.send(both.map_err(|e| e.to_string()));
            wake();
        });
        found
    }

    /// The microphones and the speakers, the usual ones first. Opens none.
    pub fn devices(&self, wake: Wake) -> Receiver<[Vec<String>; 2]> {
        let (send, names) = std_mpsc::channel();
        // Some systems take their time.
        thread::spawn(move || {
            let _ = send.send(device::names());
            wake();
        });
        names
    }
}

async fn be_in(
    folder: &Path,
    mut addr: SocketAddr,
    order: Order,
    name: &str,
    devices: &Devices,
    wishes: mpsc::Receiver<Wish>,
    tell: Tell,
) -> Result<(), Failure> {
    match order {
        Order::Open { internet, nearby } => {
            // The usual port keeps yesterday's invite working, but any will do.
            if std::net::UdpSocket::bind(addr).is_err() {
                addr.set_port(0);
            }
            let key_file = folder.join(KEY_FILE);
            let opening = Opening {
                addr,
                key_file: &key_file,
                internet,
                nearby: nearby.then_some(Some(name)),
            };
            session::host(opening, name, devices, wishes, tell).await
        }
        Order::Join(invite) => session::enter(&invite, name, devices, wishes, tell).await,
        Order::Enter(room) => {
            let known_file = folder.join(KNOWN_FILE);
            session::enter_nearby(&room, &known_file, name, devices, wishes, tell).await
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// An empty folder that no other call gets, whatever it is called.
    pub fn fresh_folder(what: &str) -> PathBuf {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let nth = MADE.fetch_add(1, Ordering::Relaxed);
        let name = format!("velark-app-{what}-{}-{nth}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn giving_up_on_an_address_that_never_answers_is_quick() {
        // Takes what comes and says nothing.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let engine = Engine::new(fresh_folder("silent")).unwrap();
        let invite = Invite {
            addrs: vec![silent.local_addr().unwrap()],
            key: [9; 32],
            door: None,
            secret: None,
        };
        let (order, devices) = (Order::Join(invite), Devices::default());
        let call = engine.start(order, "ann", &devices, Arc::new(|| {}));
        let Call {
            updates,
            _giving_up: giving_up,
            ..
        } = call;
        let early = updates.recv_timeout(Duration::from_millis(300));
        assert!(early.is_err(), "still trying");
        drop(giving_up);
        let over = updates.recv_timeout(Duration::from_secs(2));
        assert!(matches!(over, Ok(Update::Over(Ok(())))));
    }
}
