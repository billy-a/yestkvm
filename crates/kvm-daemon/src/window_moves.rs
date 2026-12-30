//! Moves windows of other apps, one after the other, on a thread of its own.
//!
//! An app that goes to a monitor with another scale draws itself again, and Windows lets go of
//! whoever moved it only after that. It can take a third of a second. The session can't wait for
//! that, because it also moves the mouse.

use kvm_core::WindowId;
use kvm_stream::{ResizedWindow, ScreenRect};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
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

/// Gives streamed windows the size of the peer's viewer, and their own size back afterwards. All of
/// it runs in the background and in the order it was asked for.
#[derive(Clone, Default)]
pub struct SentSizes(Arc<Mutex<Sizes>>);

#[derive(Default)]
struct Sizes {
    asked: u64,
    /// Which request is the latest for a window, until it is its turn.
    latest: HashMap<WindowId, u64>,
    /// Windows on a real monitor that have to get their own size back.
    resized: HashMap<WindowId, ResizedWindow>,
}

impl SentSizes {
    fn lock(&self) -> MutexGuard<'_, Sizes> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `virtual_rects` are the virtual monitors, where nobody sees the window.
    pub fn set(&self, window: WindowId, size: (i32, i32), virtual_rects: &[ScreenRect]) {
        let request = {
            let mut sizes = self.lock();
            sizes.asked += 1;
            let request = sizes.asked;
            sizes.latest.insert(window, request);
            request
        };
        let (this, rects) = (self.clone(), virtual_rects.to_vec());
        in_background(move || {
            let before = {
                let mut sizes = this.lock();
                // While the edge of a viewer is dragged only the last size counts.
                if sizes.latest.get(&window) != Some(&request) {
                    return;
                }
                sizes.latest.remove(&window);
                sizes.resized.get(&window).copied()
            };
            if let Some(resized) = kvm_stream::resize_sent_window(window.0, size, &rects, before) {
                this.lock().resized.insert(window, resized);
            }
        });
    }

    pub fn undo(&self, window: WindowId) {
        let this = self.clone();
        in_background(move || this.undo_now(window));
    }

    pub fn undo_all(&self) {
        let this = self.clone();
        in_background(move || {
            let windows: Vec<_> = this.lock().resized.keys().copied().collect();
            for window in windows {
                this.undo_now(window);
            }
        });
    }

    /// Only for jobs that already run in the background.
    pub fn undo_now(&self, window: WindowId) {
        let resized = self.lock().resized.remove(&window);
        if let Some(resized) = resized {
            kvm_stream::undo_resize(window.0, resized);
        }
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
