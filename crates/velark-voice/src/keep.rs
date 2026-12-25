//! Keeps a sound device open: when a headset is plugged in or out, or the system chooses
//! another device, the sound of before ends for good and has to be opened anew.
use crate::chat::{News, Tell};
use std::{convert::Infallible, time::Duration};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep},
};

/// The system tells of the end before the next device is ready.
const SETTLE: Duration = Duration::from_millis(300);
/// How often to look for a device that is gone, and the least time from one opening to the
/// next.
const AGAIN: Duration = Duration::from_secs(2);

/// Something that plays or records until it is dropped, and what says that it has ended.
pub struct Open<S> {
    pub _stream: S,
    pub ended: mpsc::Receiver<()>,
}

/// Open it again whenever it ends. `now` is nothing if it could not be opened yet, which the
/// user knows. While there is none, `what` is told once, and once when it is back.
pub async fn keep<S>(
    what: &str,
    mut now: Option<Open<S>>,
    mut open: impl FnMut() -> Result<Open<S>, String>,
    tell: &Tell,
) -> Infallible {
    let mut told = now.is_none();
    let mut opened = Instant::now();
    if now.is_none() {
        sleep(AGAIN).await;
    }
    loop {
        if let Some(open) = &mut now {
            open.ended.recv().await;
            // Only one program may have it on some systems, so not after the next one is open.
            now = None;
            told = false;
            // One that ends at once each time must not keep us busy.
            let early = AGAIN.saturating_sub(opened.elapsed());
            sleep(early.max(SETTLE)).await;
        }
        opened = Instant::now();
        match open() {
            Ok(open) => {
                now = Some(open);
                if told {
                    tell(News::Note(format!("* found {what} again")));
                }
            }
            Err(e) => {
                if !told {
                    let text = format!(
                        "* lost {what}: {e}. The sound goes on by itself as soon as it can"
                    );
                    tell(News::Note(text));
                    told = true;
                }
                sleep(AGAIN).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{Arc, Mutex},
    };

    /// Counts how many are open at once.
    struct Stream(Rc<RefCell<usize>>);
    impl Drop for Stream {
        fn drop(&mut self) {
            *self.0.borrow_mut() -= 1;
        }
    }

    /// Runs for a minute with a device that ends after each of these times, or is not there
    /// if there is none. Returns when it was opened, and what the user was told.
    async fn minute(plan: Vec<Option<Duration>>) -> (Vec<u64>, Vec<String>) {
        let (notes, news) = (Arc::new(Mutex::new(vec![])), Rc::new(RefCell::new(vec![])));
        let told = notes.clone();
        let tell: Tell = Arc::new(move |news| told.lock().unwrap().push(news.to_string()));
        let (alive, start) = (Rc::new(RefCell::new(0)), tokio::time::Instant::now());
        let mut plan = plan.into_iter();
        let opened = news.clone();
        let mut open = move || {
            opened.borrow_mut().push(start.elapsed().as_millis() as u64);
            let Some(lasts) = plan.next().unwrap_or(Some(Duration::from_secs(1000))) else {
                return Err("no such device".to_owned());
            };
            *alive.borrow_mut() += 1;
            assert_eq!(*alive.borrow(), 1, "two at once");
            let (end, ended) = mpsc::channel(1);
            tokio::spawn(async move {
                sleep(lasts).await;
                let _ = end.try_send(());
            });
            let _stream = Stream(alive.clone());
            Ok(Open { _stream, ended })
        };
        let first = open().ok();
        let kept = keep("your speakers", first, open, &tell);
        let _ = tokio::time::timeout(Duration::from_secs(60), kept).await;
        (news.take(), notes.lock().unwrap().clone())
    }

    #[tokio::test(start_paused = true)]
    async fn another_device_takes_over_without_a_word() {
        let (opened, notes) = minute(vec![Some(Duration::from_secs(10))]).await;
        assert_eq!(opened.len(), 2);
        assert!((10_000..12_500).contains(&opened[1]), "{opened:?}");
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn it_waits_for_a_device_that_is_gone_and_says_so_once() {
        let gone = vec![Some(Duration::from_secs(10)), None, None, None];
        let (opened, notes) = minute(gone).await;
        assert_eq!(opened.len(), 5);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].contains("lost your speakers: no such device"));
        assert!(notes[1].contains("found your speakers again"));
    }

    #[tokio::test(start_paused = true)]
    async fn one_that_was_never_there_is_told_of_when_it_comes() {
        let (opened, notes) = minute(vec![None, None]).await;
        assert_eq!(opened.len(), 3);
        assert_eq!(notes, ["* found your speakers again"]);
    }

    #[tokio::test(start_paused = true)]
    async fn one_that_ends_at_once_every_time_keeps_nobody_busy() {
        let (opened, notes) = minute(vec![Some(Duration::ZERO); 1000]).await;
        assert!((15..=31).contains(&opened.len()), "{}", opened.len());
        assert!(notes.is_empty());
    }
}
