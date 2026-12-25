//! Files through a real room.
use super::*;
use std::{collections::VecDeque, fs};

struct Folder(PathBuf);
impl Folder {
    fn new(what: &str) -> Self {
        let name = format!("velark-chat-{what}-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("saved")).unwrap();
        Self(path)
    }
    fn file(&self, name: &str, size: usize) -> (PathBuf, Vec<u8>) {
        let bytes: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(self.0.join(name), &bytes).unwrap();
        (self.0.join(name), bytes)
    }
    fn saved(&self) -> PathBuf {
        self.0.join("saved")
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn offer(from: &Person, to: &Person, path: &std::path::Path) {
    from.typed.send(Wish::Offer(path.into())).await.unwrap();
    to.log.wait(" offers ").await;
}

#[tokio::test]
async fn a_file_goes_through_the_room_to_who_asks_for_it() {
    let folder = Folder::new("goes");
    let (path, bytes) = folder.file("holiday.zip", 1_500_000);
    let (addr, key, _server) = a_room().await;
    let ann = enter_private(addr, key, "ann", None);
    let ben = enter_private(addr, key, "ben", None);
    let eve = enter_private(addr, key, "eve", None);
    for person in [&ann, &ben, &eve] {
        for name in ["ann", "ben", "eve"] {
            person.log.wait(&format!("* {name} is here")).await;
        }
    }
    offer(&ann, &ben, &path).await;
    eve.log.wait("* ann offers holiday.zip (1.5 MB)").await;
    let get = Wish::Get(1, folder.saved());
    ben.typed.send(get).await.unwrap();
    ben.log.wait("* file 1 is saved as").await;
    ann.log.wait("holiday.zip was saved by ben").await;
    let saved = fs::read(folder.saved().join("holiday.zip")).unwrap();
    assert!(saved == bytes);
    ann.typed.send("did you get it?".into()).await.unwrap();
    ben.log.wait("ann: did you get it?").await;
    // Nothing of it looked like chat, and nothing seemed to be missing.
    let log = eve.log.0.lock().unwrap();
    assert!(!log.iter().any(|l| l.contains("held back")), "{log:?}");
}

#[tokio::test]
async fn a_room_that_would_give_it_to_everybody_is_given_no_file() {
    let folder = Folder::new("old");
    let (path, _) = folder.file("a.txt", 100);
    // It passes everything on to everybody, as those before 0.6.0 do.
    let (addr, key, _seen) = a_curious_room().await;
    let ann = enter_private(addr, key, "ann", None);
    let ben = enter_private(addr, key, "ben", None);
    ann.typed.send(Wish::Offer(path.clone())).await.unwrap();
    ann.log.wait("nobody is here yet").await;
    ann.typed.send("hello".into()).await.unwrap();
    ben.log.wait("ann: hello").await;
    ann.typed.send(Wish::Offer(path)).await.unwrap();
    ann.log.wait("is too old for it").await;
    assert!(
        !ben.log
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("offers"))
    );
}

#[tokio::test]
async fn in_a_room_that_is_not_private_no_file_is_sent() {
    let folder = Folder::new("open");
    let (path, _) = folder.file("a.txt", 100);
    let (addr, key, _server) = a_room().await;
    let ann = enter(addr, key, "ann", None);
    ann.log.wait("ann is here").await;
    ann.typed.send(Wish::Offer(path)).await.unwrap();
    ann.log
        .wait("only be sent in a room that is end-to-end")
        .await;
}

/// Like `relay`, but what goes up takes its time, as on a line of this many bytes a second.
/// It holds a quarter of a second, and loses what is more.
async fn slow_relay(server: SocketAddr, rate: f64) -> SocketAddr {
    let near = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let far = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = near.local_addr().unwrap();
    tokio::spawn(async move {
        let mut client = None;
        let (mut up, mut down) = ([0; 2048], [0; 2048]);
        let mut line: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
        let mut free = Instant::now();
        loop {
            let next = line.front().map(|(at, _)| *at);
            let due = async {
                match next {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = due => {
                    let (_, packet) = line.pop_front().unwrap();
                    let _ = far.send_to(&packet, server).await;
                }
                Ok((n, from)) = near.recv_from(&mut up) => {
                    client = Some(from);
                    let now = Instant::now();
                    free = free.max(now);
                    if free - now < Duration::from_millis(250) {
                        free += Duration::from_secs_f64(n as f64 / rate);
                        line.push_back((free, up[..n].to_vec()));
                    }
                }
                Ok((n, _)) = far.recv_from(&mut down) => {
                    if let Some(client) = client {
                        let _ = near.send_to(&down[..n], client).await;
                    }
                }
            }
        }
    });
    addr
}

#[tokio::test]
async fn a_file_on_a_slow_line_leaves_room_for_the_voice_and_the_chat() {
    let folder = Folder::new("slow");
    let (path, _) = folder.file("film.mp4", 20_000_000);
    let (addr, key, _server) = a_room().await;
    // 2 Mbit/s up. Voice takes about 100 kbit/s of it.
    let ann = enter_private(slow_relay(addr, 250e3).await, key, "ann", Some(400.0));
    let ben = enter_private(addr, key, "ben", None);
    ann.log.wait("* ben is here").await;
    ben.log.wait("* ann is here").await;
    offer(&ann, &ben, &path).await;
    let before = loudness(&ben).await;
    let get = Wish::Get(1, folder.saved());
    ben.typed.send(get).await.unwrap();
    ben.log.wait("* file 1: ").await;
    let mut heard = vec![];
    for _ in 0..5 {
        heard.push(ben.listen([400.0, 1000.0]).await.0[0]);
    }
    let asked = Instant::now();
    ann.typed.send("still there?".into()).await.unwrap();
    ben.log.wait("ann: still there?").await;
    let chat = asked.elapsed();
    let done = ben.log.0.lock().unwrap();
    let last = done.iter().rfind(|l| l.contains("* file 1:")).cloned();
    println!("voice {before:.3} before, {heard:.3?} with the file; chat {chat:?}; {last:?}");
    assert!(chat < Duration::from_secs(2), "{chat:?}");
    let mean = heard.iter().sum::<f32>() / heard.len() as f32;
    assert!(mean > 0.8 * before, "{mean} instead of {before}");
}

#[tokio::test]
async fn who_did_not_ask_for_a_file_is_spared_its_bytes() {
    let folder = Folder::new("spared");
    let (path, _) = folder.file("a.bin", 500_000);
    let (addr, key, _server) = a_room().await;
    let ann = enter_private(addr, key, "ann", None);
    let ben = enter_private(addr, key, "ben", None);
    ann.log.wait("* ben is here").await;
    ben.log.wait("* ann is here").await;
    let bytes = Arc::new(Mutex::new(0));
    let count = bytes.clone();
    tokio::spawn(async move {
        let mut node = reach::connect(&[addr], None, key).await.unwrap();
        let _room = node.join(ROOM, b"eve").await.unwrap();
        while let Ok(event) = node.next().await {
            if let Event::Message { body, .. } = event {
                *count.lock().unwrap() += body.len();
            }
        }
    });
    ann.log.wait("* eve is here").await;
    offer(&ann, &ben, &path).await;
    let get = Wish::Get(1, folder.saved());
    ben.typed.send(get).await.unwrap();
    ann.log.wait("a.bin was saved by ben").await;
    // What is said last comes last.
    ann.typed.send("done".into()).await.unwrap();
    ben.log.wait("ann: done").await;
    sleep(Duration::from_millis(200)).await;
    let bytes = *bytes.lock().unwrap();
    assert!((1..5000).contains(&bytes), "{bytes}");
}
