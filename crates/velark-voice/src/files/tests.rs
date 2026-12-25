use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const ANN: u32 = 1;
const BEN: u32 = 2;

/// An empty folder of its own, deleted at the end.
struct Folder(PathBuf);
impl Folder {
    fn new() -> Self {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let nth = MADE.fetch_add(1, Ordering::Relaxed);
        let name = format!("velark-files-{}-{nth}", std::process::id());
        let path = std::env::temp_dir().join(name);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn file(&self, name: &str, size: usize) -> (PathBuf, Vec<u8>) {
        let bytes: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
        let path = self.0.join(name);
        fs::write(&path, &bytes).unwrap();
        (path, bytes)
    }
    fn names(&self) -> Vec<String> {
        let all = fs::read_dir(&self.0).unwrap();
        let mut names: Vec<_> = all
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct End {
    files: Files,
    disk: UnboundedReceiver<Disk>,
    news: Vec<News>,
}
/// Ann and Ben, and what is on the way between them.
struct Two {
    ends: [End; 2],
    way: VecDeque<(usize, Vec<u8>)>,
    now: Instant,
    /// The most bytes of a file that were on the way at once.
    most: usize,
}
impl Two {
    fn new() -> Self {
        let end = || {
            let (disk, done) = unbounded_channel();
            End {
                files: Files::new(disk),
                disk: done,
                news: vec![],
            }
        };
        Self {
            ends: [end(), end()],
            way: VecDeque::new(),
            now: Instant::now(),
            most: 0,
        }
    }
    fn hand_out(&mut self) {
        for (from, end) in self.ends.iter_mut().enumerate() {
            for out in end.files.take_out() {
                match out {
                    Out::Send(_, body) => self.way.push_back((1 - from, body)),
                    Out::Tell(news) => end.news.push(news),
                }
            }
        }
        let to_ben = self
            .way
            .iter()
            .filter(|(to, body)| *to == 1 && body[0] == 3);
        self.most = self.most.max(to_ben.map(|(_, body)| body.len()).sum());
    }
    /// One message arrives, or one thread is heard. False if there was nothing for a while.
    fn step(&mut self) -> bool {
        self.hand_out();
        self.now += Duration::from_millis(1);
        let names = ["ann", "ben"];
        for (at, end) in self.ends.iter_mut().enumerate() {
            while let Ok(done) = end.disk.try_recv() {
                end.files.disk(done, names[at], self.now);
            }
        }
        self.hand_out();
        if let Some((to, body)) = self.way.pop_front() {
            let from = 1 - to;
            let member = [ANN, BEN][from];
            self.ends[to]
                .files
                .receive(member, names[from], &body, self.now);
            return true;
        }
        false
    }
    fn until(&mut self, at: usize, found: impl Fn(&News) -> bool) -> News {
        let limit = Instant::now() + Duration::from_secs(20);
        while Instant::now() < limit {
            if !self.step() {
                thread::sleep(Duration::from_millis(1));
            }
            self.hand_out();
            if let Some(n) = self.ends[at].news.iter().position(&found) {
                return self.ends[at].news.remove(n);
            }
        }
        panic!("nothing in {:?}", self.ends[at].news);
    }
    /// Ann offers it. Returns the number that Ben has for it, and Ann's.
    fn offer(&mut self, path: &Path) -> (u32, u32) {
        self.ends[0].files.look_at(path.into());
        let number = |news: News| match news {
            News::Offered { number, .. } => number,
            _ => unreachable!(),
        };
        let offered = |n: &News| matches!(n, News::Offered { .. });
        let ours = number(self.until(0, offered));
        (number(self.until(1, offered)), ours)
    }
}
/// Some of it is on the disk, and more is to come. The thread takes its time to begin.
fn some_of_it_is_there(two: &mut Two, to: &Folder) {
    let limit = Instant::now() + Duration::from_secs(10);
    let written = |two: &Two| {
        let mut all = two.ends[1].files.theirs.values();
        all.any(|t| t.coming.as_ref().is_some_and(|c| c.written > 0))
    };
    while !written(two) {
        assert!(Instant::now() < limit);
        two.step();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(to.names(), ["long.bin", "long.bin.part"]);
}
fn over(news: &News) -> bool {
    matches!(news, News::FileOver { .. })
}
fn moves(news: &News) -> bool {
    matches!(news, News::FileMoves { .. })
}

#[test]
fn a_file_arrives_as_it_was() {
    let chunk = CHUNK as usize;
    for size in [1, chunk - 1, chunk, chunk + 1, 3_000_000] {
        let (from, to) = (Folder::new(), Folder::new());
        let (path, bytes) = from.file("photo.jpg", size);
        let mut two = Two::new();
        let (number, _) = two.offer(&path);
        assert!(to.names().is_empty(), "before anybody wanted it");
        two.ends[1].files.get(number, to.0.clone());
        let saved = two.until(1, |n| matches!(n, News::Saved { .. }));
        let path = to.0.join("photo.jpg");
        assert_eq!(
            saved,
            News::Saved {
                number,
                path: path.clone()
            }
        );
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(to.names(), ["photo.jpg"]);
        let text = News::Note("* the file photo.jpg was saved by ben".into());
        two.until(0, |n| *n == text);
        assert!(two.ends[0].files.going.is_empty());
        assert!(two.most <= MOST_WINDOW as usize + 1000, "{}", two.most);
    }
}

#[test]
fn a_file_replaces_none_that_is_there() {
    let (from, to) = (Folder::new(), Folder::new());
    let (path, _) = from.file("a.txt", 10);
    fs::write(to.0.join("a.txt"), "mine").unwrap();
    let mut two = Two::new();
    let (number, _) = two.offer(&path);
    for name in ["a (2).txt", "a (3).txt"] {
        two.ends[1].files.get(number, to.0.clone());
        let path = to.0.join(name);
        two.until(1, |n| {
            *n == News::Saved {
                number,
                path: path.clone(),
            }
        });
    }
    assert_eq!(fs::read(to.0.join("a.txt")).unwrap(), b"mine");
}

#[test]
fn a_file_that_does_not_come_to_its_end_leaves_nothing_behind() {
    let whys: [fn(&mut Two, u32, u32); 4] = [
        |two, number, _| two.ends[1].files.stop(number),
        |two, _, ours| two.ends[0].files.stop(ours),
        |two, _, _| two.ends[1].files.left(ANN),
        |two, _, _| two.ends[1].files.clear(),
    ];
    for (nth, why) in whys.into_iter().enumerate() {
        let (from, to) = (Folder::new(), Folder::new());
        let (path, bytes) = from.file("long.bin", 5_000_000);
        let mut two = Two::new();
        let (number, ours) = two.offer(&path);
        two.ends[1].files.get(number, to.0.clone());
        // Some of it is there.
        some_of_it_is_there(&mut two, &to);
        why(&mut two, number, ours);
        two.until(1, over);
        let limit = Instant::now() + Duration::from_secs(10);
        while !to.names().is_empty() {
            assert!(Instant::now() < limit, "{nth}: {:?}", to.names());
            thread::sleep(Duration::from_millis(5));
        }
        if nth == 0 {
            // At once again, while the rest of before is still on its way.
            two.ends[1].files.get(number, to.0.clone());
            two.until(1, |n| matches!(n, News::Saved { .. }));
            assert_eq!(fs::read(to.0.join("long.bin")).unwrap(), bytes);
        } else {
            two.ends[1].files.get(number, to.0.clone());
            two.until(1, |n| matches!(n, News::FileOver { gone: true, .. }));
        }
    }
}

#[test]
fn what_nobody_should_send_is_not_offered() {
    let from = Folder::new();
    let mut two = Two::new();
    let empty = from.file("empty", 0).0;
    let huge = from.0.join("huge");
    File::create(&huge).unwrap().set_len(LARGEST + 1).unwrap();
    let missing = from.0.join("missing");
    let whys = ["it is empty", "it is larger", "not offered", "not a file"];
    for (path, why) in [empty, huge, missing, from.0.clone()].iter().zip(whys) {
        two.ends[0].files.look_at(path.clone());
        two.until(0, |n| n.to_string().contains(why));
    }
    assert!(two.ends[0].files.ours.is_empty());
}

#[test]
fn a_file_that_has_changed_since_is_not_sent() {
    let (from, to) = (Folder::new(), Folder::new());
    let (path, _) = from.file("list.txt", 1000);
    let mut two = Two::new();
    let (number, _) = two.offer(&path);
    fs::write(&path, vec![0; 2000]).unwrap();
    two.ends[1].files.get(number, to.0.clone());
    assert!(two.until(0, over).to_string().contains("it has changed"));
    two.until(1, over);
}

/// Ben, who hears what a hostile Ann makes up.
fn hears(end: &mut End, message: &Message) -> Vec<Out> {
    let body = message.write();
    end.files.receive(ANN, "ann", &body, Instant::now());
    end.files.take_out()
}
fn offer(id: u32, size: u64) -> Message {
    let name = format!("{id}.bin");
    Message::Offer { id, size, name }
}

#[test]
fn nobody_can_fill_the_memory_or_the_disk() {
    let to = Folder::new();
    let mut ben = Two::new().ends.into_iter().nth(1).unwrap();
    let data = |run, at, size| Message::Data {
        run,
        at,
        bytes: vec![0; size],
    };
    // Not asked for.
    assert_eq!(hears(&mut ben, &data(1, 0, 1000)), []);
    for size in [0, LARGEST + 1, u64::MAX] {
        assert_eq!(hears(&mut ben, &offer(7, size)), []);
    }
    for id in 0..1000 {
        hears(&mut ben, &offer(id, LARGEST));
        assert!(ben.files.theirs.len() <= MOST_OFFERS);
    }
    let number = *ben.files.theirs.keys().next().unwrap();
    let wanted = |ben: &mut End| {
        ben.files.get(number, to.0.clone());
        match ben.disk.blocking_recv() {
            Some(Disk::Ready { run }) => run,
            other => panic!("{other:?}"),
        }
    };
    let is_stopped = |out: &[Out]| matches!(out, [Out::Send(ANN, _), Out::Tell(n)] if over(n));
    // More than the window without waiting for us to write it, which `disk` would tell of.
    let run = wanted(&mut ben);
    let mut at = 0;
    let stopped = loop {
        let out = hears(&mut ben, &data(run, at, 60_000));
        at += 60_000;
        if !out.is_empty() {
            break out;
        }
    };
    assert!(is_stopped(&stopped), "{stopped:?}");
    assert!(at <= MOST_WINDOW + 60_000);
    // Out of order, empty, or beyond the end.
    while let Ok(done) = ben.disk.try_recv() {
        drop(done);
    }
    for (at, size) in [(1, 10), (0, 0), (u64::MAX, 10)] {
        ben.disk = {
            let (disk, done) = unbounded_channel();
            ben.files.disk = disk;
            done
        };
        let run = wanted(&mut ben);
        let out = hears(&mut ben, &data(run, at, size));
        assert!(is_stopped(&out), "{at} {size} {out:?}");
    }
}

#[test]
fn nobody_can_get_what_was_not_offered_or_hurry_us() {
    let from = Folder::new();
    let (path, _) = from.file("a.bin", 2_000_000);
    let mut two = Two::new();
    let (_, id) = two.offer(&path);
    let ann = &mut two.ends[0];
    let says = |ann: &mut End, message: Message| {
        let body = message.write();
        ann.files.receive(BEN, "ben", &body, Instant::now());
        ann.files.take_out()
    };
    let gone = Out::Send(BEN, Message::Gone { id: 99 }.write());
    assert_eq!(says(ann, want(99, 1)), [gone]);
    says(ann, want(id, 1));
    // Having what was never sent brings no more of it.
    for upto in [CHUNK, 2_000_000, u64::MAX] {
        assert_eq!(says(ann, Message::Have { run: 1, upto }), []);
    }
    let going = &ann.files.going[0];
    assert!(going.had == 0 && going.asked <= FIRST_WINDOW);
    // However often somebody begins, there is one of each.
    for run in 2..200 {
        says(ann, want(id, run));
        assert_eq!(ann.files.going.len(), 1);
    }
    // Rubbish of every length.
    for kind in 0..=8 {
        for length in 0..20 {
            let mut body = vec![kind];
            body.extend(vec![0xff; length]);
            ann.files.receive(BEN, "ben", &body, Instant::now());
        }
    }
}

#[test]
fn many_who_want_it_share_the_way() {
    let from = Folder::new();
    let (path, _) = from.file("a.bin", 5_000_000);
    let mut two = Two::new();
    let (_, id) = two.offer(&path);
    let files = &mut two.ends[0].files;
    for to in 2..60 {
        let body = want(id, 1).write();
        files.receive(to, "x", &body, Instant::now());
        let on_the_way: u64 = files.going.iter().map(|g| g.asked - g.had).sum();
        assert!(on_the_way <= MOST_ON_THE_WAY);
    }
    // Who waits gets a turn as soon as there is room.
    let waits = files.going.iter().find(|g| g.asked == 0).unwrap().to;
    let first: Vec<u32> = files
        .going
        .iter()
        .filter(|g| g.asked > 0)
        .map(|g| g.to)
        .collect();
    first.into_iter().for_each(|to| files.left(to));
    assert!(files.going.iter().any(|g| g.to == waits && g.asked > 0));
}

fn want(id: u32, run: u32) -> Message {
    Message::Want {
        id,
        run,
        room: MOST_WINDOW as u32,
    }
}

/// Those before 0.9.0 end a transfer when more is on the way than they know of.
#[test]
fn who_does_not_say_how_much_it_takes_gets_no_more_than_before() {
    let from = Folder::new();
    let (path, _) = from.file("a.bin", 2_000_000);
    let mut two = Two::new();
    let (_, id) = two.offer(&path);
    let new = want(id, 1).write();
    let old = &new[..new.len() - 4];
    let huge = [old, &u32::MAX.to_be_bytes()].concat();
    let ann = &mut two.ends[0];
    for (body, most) in [
        (old, USUAL_WINDOW),
        (&new, MOST_WINDOW),
        (&huge, MOST_WINDOW),
    ] {
        ann.files.receive(BEN, "ben", body, Instant::now());
        assert_eq!(ann.files.going.back().unwrap().pace.most, most);
    }
}

#[test]
fn only_one_of_two_files_gets_the_wide_window() {
    let (from, to) = (Folder::new(), Folder::new());
    let mut two = Two::new();
    for name in ["a.bin", "b.bin"] {
        let (path, _) = from.file(name, 5_000_000);
        let (number, _) = two.offer(&path);
        two.ends[1].files.get(number, to.0.clone());
    }
    let coming = two.ends[1].files.theirs.values();
    let mut rooms: Vec<u64> = coming.map(|t| t.coming.as_ref().unwrap().room).collect();
    rooms.sort_unstable();
    assert_eq!(rooms, [USUAL_WINDOW, MOST_WINDOW]);
}

#[test]
fn it_slows_down_when_the_way_gets_long() {
    let ms = Duration::from_millis;
    let mut pace = Pace::new(MOST_WINDOW);
    let mut had = 0;
    let mut go = |pace: &mut Pace, took: Duration, times: usize| {
        for _ in 0..times {
            had += CHUNK;
            pace.arrived(took, had, had + pace.window);
        }
    };
    // Far away is not slow.
    go(&mut pace, ms(300), 5000);
    assert_eq!(pace.window, MOST_WINDOW);
    go(&mut pace, ms(900), 500);
    assert_eq!(pace.window, LEAST_WINDOW);
    go(&mut pace, ms(320), 5000);
    assert_eq!(pace.window, MOST_WINDOW);
}

/// Voice that comes 150 ms late is thrown away, so the file may not fill the line that far.
#[test]
fn it_fills_a_slow_line_but_does_not_clog_it() {
    // Bytes a second, and milliseconds there and back.
    for (rate, way) in [
        (125e3, 20),
        (125e3, 150),
        (250e3, 5),
        (250e3, 80),
        (1250e3, 40),
    ] {
        let way = Duration::from_millis(way);
        let mut pace = Pace::new(MOST_WINDOW);
        // When each part arrives, and how long it takes.
        let mut line: VecDeque<(Duration, Duration)> = VecDeque::new();
        let (mut now, mut free) = (Duration::ZERO, Duration::ZERO);
        let (mut sent, mut had, mut longest) = (0, 0, Duration::ZERO);
        while now < Duration::from_secs(20) {
            while sent - had + CHUNK <= pace.window {
                free = free.max(now) + Duration::from_secs_f64(CHUNK as f64 / rate);
                sent += CHUNK;
                line.push_back((free + way, free + way - now));
                longest = longest.max(free - now);
            }
            let (at, took) = line.pop_front().unwrap();
            now = at;
            had += CHUNK;
            pace.arrived(took, had, sent);
        }
        let used = had as f64 / (20.0 * rate);
        println!("{rate} {way:?}: {longest:?} at most, {used:.2} used");
        assert!(
            longest < Duration::from_millis(140),
            "{rate} {way:?}: {longest:?}"
        );
        assert!(used > 0.6, "{rate} {way:?}: {used}");
    }
}

#[test]
fn a_name_stays_in_its_folder() {
    for (name, safe) in [
        ("photo.jpg", "photo.jpg"),
        ("été 1.tar.gz", "été 1.tar.gz"),
        ("../../etc/passwd", "passwd"),
        ("..\\..\\x.exe", "x.exe"),
        ("C:\\Windows\\win.ini", "win.ini"),
        ("C:evil", "C_evil"),
        ("a.txt:Zone.Identifier", "a.txt_Zone.Identifier"),
        ("..", "_"),
        ("", "_"),
        ("/", "_"),
        (" . ", "_"),
        (".bashrc", "_.bashrc"),
        ("x.exe. . ", "x.exe"),
        ("nul", "_nul"),
        ("Com1.txt", "_Com1.txt"),
        ("com¹", "_com¹"),
        ("AUX .txt", "_AUX .txt"),
        ("CONTRACT.pdf", "CONTRACT.pdf"),
        ("a\0b\nc", "abc"),
        // Would show as "photoexe.jpg".
        ("photo\u{202e}gpj.exe", "photogpj.exe"),
        ("a<b>|\"?*", "a_b_____"),
    ] {
        assert_eq!(safe_name(name), safe, "{name:?}");
    }
    let long = safe_name(&("é".repeat(500) + ".jpeg"));
    assert!(long.len() <= LONGEST_NAME && long.ends_with("é.jpeg"));
    assert!(safe_name(&"é.".repeat(500)).len() <= LONGEST_NAME);
    assert!(safe_name(&(".".to_owned() + &"x".repeat(500))).len() <= LONGEST_NAME + 1);
}

#[cfg(windows)]
#[test]
fn windows_is_told_that_it_came_from_somebody_else() {
    let (from, to) = (Folder::new(), Folder::new());
    let (path, _) = from.file("setup.exe", 100);
    let mut two = Two::new();
    let (number, _) = two.offer(&path);
    two.ends[1].files.get(number, to.0.clone());
    two.until(1, |n| matches!(n, News::Saved { .. }));
    let mark = fs::read_to_string(to.0.join("setup.exe:Zone.Identifier")).unwrap();
    assert!(mark.contains("ZoneId=3"));
}

#[test]
fn progress_is_told_now_and_then() {
    let (from, to) = (Folder::new(), Folder::new());
    let (path, _) = from.file("a.bin", 5_000_000);
    let mut two = Two::new();
    let (number, _) = two.offer(&path);
    two.ends[1].files.get(number, to.0.clone());
    two.until(1, |n| matches!(n, News::Saved { .. }));
    let told = two.ends[1].news.iter().filter(|n| moves(n)).count();
    // 5 MB are 306 messages.
    assert!((1..100).contains(&told), "{told}");
}

#[test]
fn who_keeps_beginning_anew_does_not_fill_the_memory() {
    let from = Folder::new();
    let (path, _) = from.file("a.bin", 2_000_000);
    let mut two = Two::new();
    let (_, id) = two.offer(&path);
    let ann = &mut two.ends[0];
    // Faster than we hear the disk.
    for run in 0..200 {
        for message in [want(id, run), Message::Enough { run }] {
            ann.files
                .receive(BEN, "ben", &message.write(), Instant::now());
            ann.files.take_out();
        }
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(200));
    let mut queued = 0;
    while let Ok(done) = ann.disk.try_recv() {
        if let Disk::Read { bytes: Ok(b), .. } = done {
            queued += b.len() as u64;
        }
    }
    assert!(queued <= MOST_UNREAD * CHUNK, "{queued}");
}

#[test]
fn a_transfer_waiting_for_the_disk_of_old_ones_goes_on() {
    let (from, to) = (Folder::new(), Folder::new());
    let (path, _) = from.file("a.bin", 2_000_000);
    let mut two = Two::new();
    let (number, id) = two.offer(&path);
    for run in 1000..1100 {
        let body = want(id, run).write();
        two.ends[0].files.receive(BEN, "ben", &body, Instant::now());
    }
    two.ends[0].files.take_out();
    two.ends[1].files.get(number, to.0.clone());
    two.until(1, |n| matches!(n, News::Saved { .. }));
}

#[test]
fn who_takes_nothing_does_not_hold_up_the_others_for_ever() {
    let (from, to) = (Folder::new(), Folder::new());
    let (path, _) = from.file("a.bin", 2_000_000);
    let mut two = Two::new();
    let (number, id) = two.offer(&path);
    // So many who ask and then are silent take all the room there is.
    let silent = (MOST_ON_THE_WAY / FIRST_WINDOW) as u32;
    for member in 10..10 + silent {
        let body = want(id, 1).write();
        two.ends[0]
            .files
            .receive(member, "x", &body, Instant::now());
    }
    two.ends[0].files.take_out();
    two.ends[1].files.get(number, to.0.clone());
    for _ in 0..200 {
        two.step();
        thread::sleep(Duration::from_millis(1));
    }
    let files = &mut two.ends[0].files;
    let going: Vec<_> = files.going.iter().map(|g| (g.to, g.asked)).collect();
    assert!(going.contains(&(BEN, 0)), "{going:?}");
    let due = files.next_tick().unwrap();
    files.tick(due - Duration::from_secs(1));
    assert_eq!(files.going.len(), silent as usize + 1);
    files.tick(Instant::now() + STALLED);
    two.until(0, |n| n.to_string().contains("takes nothing more"));
    two.until(1, |n| matches!(n, News::Saved { .. }));
}

#[test]
fn a_file_of_which_nothing_comes_is_given_up() {
    let (from, to) = (Folder::new(), Folder::new());
    let (path, _) = from.file("a.bin", 2_000_000);
    let mut two = Two::new();
    let (number, _) = two.offer(&path);
    let ben = &mut two.ends[1].files;
    assert_eq!(ben.next_tick(), None);
    // Ann never answers.
    ben.get(number, to.0.clone());
    let due = ben.next_tick().unwrap();
    ben.tick(due - Duration::from_secs(1));
    assert!(ben.theirs[&number].coming.is_some());
    ben.tick(due);
    assert_eq!(ben.next_tick(), None);
    two.until(1, |n| n.to_string().contains("nothing more of it came"));
}

#[test]
fn leaving_leaves_nothing_behind() {
    let (from, to) = (Folder::new(), Folder::new());
    let (path, _) = from.file("long.bin", 5_000_000);
    let mut two = Two::new();
    let (number, _) = two.offer(&path);
    two.ends[1].files.get(number, to.0.clone());
    some_of_it_is_there(&mut two, &to);
    // Gone as soon as this returns: the program may end right after.
    drop(two);
    assert!(to.names().is_empty(), "{:?}", to.names());
}

#[test]
fn what_is_all_here_is_said_to_be_saved_whatever_happens_to_who_sent_it() {
    let whys: [fn(&mut Files, u32); 3] = [
        |files, _| files.left(ANN),
        |files, _| files.clear(),
        |files, number| files.stop(number),
    ];
    for why in whys {
        let (from, to) = (Folder::new(), Folder::new());
        let (path, _) = from.file("a.bin", 1000);
        let mut two = Two::new();
        let (number, _) = two.offer(&path);
        two.ends[1].files.get(number, to.0.clone());
        let received = |two: &Two| {
            two.ends[1].files.theirs[&number]
                .coming
                .as_ref()
                .unwrap()
                .received
        };
        // All of it is here, and we have not heard that it is on the disk.
        while received(&two) < 1000 {
            two.step();
            thread::sleep(Duration::from_millis(1));
        }
        why(&mut two.ends[1].files, number);
        two.until(1, |n| matches!(n, News::Saved { .. }));
        assert_eq!(to.names(), ["a.bin"]);
    }
}

/// Ben gets a file into `to`, and `meanwhile` happens once a name is taken for it.
fn gets_while(to: &Folder, meanwhile: impl FnOnce()) -> PathBuf {
    let from = Folder::new();
    let (path, _) = from.file("a.txt", 100_000);
    let mut two = Two::new();
    let (number, _) = two.offer(&path);
    two.ends[1].files.get(number, to.0.clone());
    let limit = Instant::now() + Duration::from_secs(10);
    while !to.0.join("a.txt.part").exists() && !to.0.join("a (2).txt.part").exists() {
        assert!(Instant::now() < limit, "{:?}", to.names());
        thread::sleep(Duration::from_millis(1));
    }
    meanwhile();
    match two.until(1, |n| matches!(n, News::Saved { .. }) || over(n)) {
        News::Saved { path, .. } => path,
        other => panic!("{other}"),
    }
}

#[test]
fn what_is_put_where_a_file_is_coming_stays() {
    let to = Folder::new();
    let mine = to.0.join("a.txt");
    let saved = gets_while(&to, || fs::write(&mine, "mine").unwrap());
    assert_eq!(saved, to.0.join("a (2).txt"));
    assert_eq!(fs::read(&mine).unwrap(), b"mine");
    assert_eq!(to.names(), ["a (2).txt", "a.txt"]);

    // Also if it is then stopped.
    let to = Folder::new();
    let (unfinished, file) = reserve(&to.0, "a.txt").unwrap();
    fs::write(&unfinished.path, "mine").unwrap();
    drop((file, unfinished));
    assert_eq!(to.names(), ["a.txt"]);
}

#[test]
fn a_name_that_cannot_be_had_is_passed_over() {
    // Half a file of somebody else, and a folder.
    let taken: [fn(&Path); 2] = [
        |at| fs::write(at.join("a.txt.part"), "other").unwrap(),
        |at| fs::create_dir(at.join("a.txt")).unwrap(),
    ];
    for take in taken {
        let to = Folder::new();
        take(&to.0);
        assert_eq!(gets_while(&to, || {}), to.0.join("a (2).txt"));
        assert_eq!(to.names().len(), 2);
    }
}

#[test]
fn a_file_that_changes_on_the_way_is_not_saved() {
    let (from, to) = (Folder::new(), Folder::new());
    let (path, _) = from.file("long.bin", 5_000_000);
    let mut two = Two::new();
    let (number, _) = two.offer(&path);
    two.ends[1].files.get(number, to.0.clone());
    some_of_it_is_there(&mut two, &to);
    // As long as before.
    fs::write(&path, vec![9; 5_000_000]).unwrap();
    assert!(two.until(0, over).to_string().contains("it has changed"));
    two.until(1, over);
}

#[test]
fn a_name_does_not_look_like_another() {
    for (name, safe) in [
        ("a\u{200b}.txt", "a.txt"),
        ("a\u{3164}\u{2800}.txt", "a.txt"),
        ("doc.pdf      \u{a0}\u{3000}   .exe", "doc.pdf .exe"),
        ("  two  words  ", "two words"),
        (
            "\u{1f469}\u{200d}\u{1f4bb}.png",
            "\u{1f469}\u{200d}\u{1f4bb}.png",
        ),
    ] {
        assert_eq!(safe_name(name), safe, "{name:?}");
    }
    // What is cut short ends as Windows would leave it.
    let long = safe_name(&("a".repeat(119) + " " + &"b".repeat(100)));
    assert_eq!(long, "a".repeat(119));
}

#[test]
fn what_was_to_be_offered_before_the_connection_broke_is_not() {
    let from = Folder::new();
    let (path, _) = from.file("a.txt", 10);
    let mut two = Two::new();
    two.ends[0].files.look_at(path);
    two.ends[0].files.clear();
    two.until(0, |n| n.to_string().contains("offer the file again"));
    assert!(two.ends[0].files.ours.is_empty());
}

#[test]
fn an_offer_that_makes_room_for_newer_ones_says_so() {
    let from = Folder::new();
    let (path, _) = from.file("a.txt", 10);
    let mut two = Two::new();
    for _ in 0..=MOST_OFFERS {
        two.offer(&path);
    }
    assert!(two.until(0, over).to_string().contains("newer ones"));
}
