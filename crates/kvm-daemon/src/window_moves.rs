//! Moves windows of other apps, one after the other, on a thread of its own.
//!
//! An app that goes to a monitor with another scale draws itself again, and Windows lets go of
//! whoever moved it only after that. It can take a third of a second. The session can't wait for
//! that, because it also moves the mouse.

use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::oneshot;

type Job = Box<dyn FnOnce() + Send>;

fn queue() -> Option<&'static flume::Sender<Job>> {
    static QUEUE: OnceLock<Option<flume::Sender<Job>>> = OnceLock::new();
    QUEUE
        .get_or_init(|| {
            let (tx, rx) = flume::unbounded::<Job>();
            std::thread::Builder::new()
                .name("yestkvm-window-moves".into())
                .spawn(move || {
                    for job in rx {
                        job();
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

/// Runs `job` after the ones before it.
pub fn in_background(job: impl FnOnce() + Send + 'static) {
    let job: Job = Box::new(job);
    match queue() {
        Some(queue) => {
            if let Err(flume::SendError(job)) = queue.send(job) {
                job();
            }
        }
        None => job(),
    }
}

/// Waits until everything asked for so far is done, but not longer than `limit`.
pub async fn finished(limit: Duration) -> bool {
    let (tx, rx) = oneshot::channel();
    in_background(move || {
        let _ = tx.send(());
    });
    tokio::time::timeout(limit, rx).await.is_ok()
}
