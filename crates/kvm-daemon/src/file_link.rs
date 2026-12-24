//! Everything needed to move files between this PC and one other PC. It outlives a session, so
//! a paste that is running when the connection drops goes on after the reconnect.

use crate::clipboard_files::{FileFetcher, FileManifest, FileServer, Outbox, RECONNECT_WAIT};
use crate::file_drag::FileDragEvent;
#[cfg(target_os = "windows")]
use crate::{clipboard_virtual::VirtualClipboard, file_drag::FileDrag};
use kvm_core::PeerId;
use kvm_proto::ControlMessage;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub struct FileLink {
    outbox: Outbox,
    server: Arc<FileServer>,
    fetcher: Arc<FileFetcher>,
    #[cfg(target_os = "windows")]
    clipboard: Option<VirtualClipboard>,
    #[cfg(target_os = "windows")]
    drag: Option<Arc<FileDrag>>,
    /// Counts sessions, so the timer of an earlier disconnect knows it is out of date.
    session: AtomicU64,
}

impl Default for FileLink {
    fn default() -> Self {
        Self::new()
    }
}

impl FileLink {
    pub fn new() -> Self {
        let outbox = Outbox::default();
        let server = FileServer::new(outbox.clone());
        let fetcher = FileFetcher::new(outbox.clone());
        Self::with_parts(outbox, server, fetcher)
    }

    pub(crate) fn with_parts(
        outbox: Outbox,
        server: FileServer,
        fetcher: Arc<FileFetcher>,
    ) -> Self {
        Self {
            outbox,
            server: Arc::new(server),
            #[cfg(target_os = "windows")]
            clipboard: VirtualClipboard::new(Arc::clone(&fetcher)),
            #[cfg(target_os = "windows")]
            drag: FileDrag::new(Arc::clone(&fetcher)).map(Arc::new),
            fetcher,
            session: AtomicU64::new(0),
        }
    }

    pub fn server(&self) -> &Arc<FileServer> {
        &self.server
    }

    pub fn fetcher(&self) -> &Arc<FileFetcher> {
        &self.fetcher
    }

    #[cfg(target_os = "windows")]
    pub fn drag(&self) -> Option<&Arc<FileDrag>> {
        self.drag.as_ref()
    }

    pub async fn next_drag_event(&self) -> FileDragEvent {
        #[cfg(target_os = "windows")]
        if let Some(drag) = &self.drag
            && let Ok(event) = drag.events().recv_async().await
        {
            return event;
        }
        std::future::pending().await
    }

    /// Puts files copied on the other PC on this PC's clipboard.
    pub fn put_on_clipboard(&self, manifest: FileManifest) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        if let Some(clipboard) = &self.clipboard {
            clipboard.set(manifest);
            return Ok(());
        }
        let _ = manifest;
        Err("pasting files from the other PC is not available".into())
    }

    /// Fails reads in flight and takes the other PC's files off the clipboard.
    pub fn close(&self) {
        self.outbox.set(None);
        self.fetcher.close("the other PC disconnected");
        #[cfg(target_os = "windows")]
        if let Some(clipboard) = &self.clipboard {
            clipboard.clear();
        }
    }
}

impl Drop for FileLink {
    fn drop(&mut self) {
        // Frees the OLE threads from a read, so they can stop.
        self.close();
    }
}

/// The [`FileLink`] of every PC that is connected or was a moment ago.
#[derive(Clone, Default)]
pub struct FileLinks(Arc<Mutex<HashMap<PeerId, Arc<FileLink>>>>);

impl FileLinks {
    /// Starts sending through `out`. Continues with the earlier link when `peer` is back in time.
    pub fn connect(&self, peer: PeerId, out: flume::Sender<ControlMessage>) -> Arc<FileLink> {
        let mut links = self.0.lock().expect("file links poisoned");
        let link = links
            .remove(&peer)
            .filter(|link| !link.fetcher.is_closed())
            .unwrap_or_else(|| Arc::new(FileLink::new()));
        link.session.fetch_add(1, Ordering::AcqRel);
        link.outbox.set(Some(out));
        link.fetcher.resume();
        links.insert(peer, Arc::clone(&link));
        link
    }

    /// The session with `peer` ended. With `may_return` pastes wait a while for the PC to come back.
    pub fn disconnect(&self, peer: PeerId, may_return: bool) {
        let mut current = self.0.lock().expect("file links poisoned");
        let Some(link) = current.get(&peer) else {
            return;
        };
        if !may_return {
            link.close();
            current.remove(&peer);
            return;
        }
        link.outbox.set(None);
        link.fetcher.pause();
        let session = link.session.load(Ordering::Acquire);
        let links = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(RECONNECT_WAIT).await;
            let mut current = links.0.lock().expect("file links poisoned");
            if let Some(link) = current.get(&peer)
                && link.session.load(Ordering::Acquire) == session
            {
                link.close();
                current.remove(&peer);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_link_survives_a_short_drop_but_not_a_disconnect() {
        let links = FileLinks::default();
        let (out, _rx) = flume::unbounded();
        let (a, b) = (PeerId::from_bytes([1; 32]), PeerId::from_bytes([2; 32]));

        let first = links.connect(a, out.clone());
        links.disconnect(a, true);
        assert!(Arc::ptr_eq(&first, &links.connect(a, out.clone())));
        // The timer of that drop must not end the session that came after it.
        tokio::time::sleep(RECONNECT_WAIT * 2).await;
        assert!(!first.fetcher.is_closed());

        links.disconnect(a, true);
        tokio::time::sleep(RECONNECT_WAIT * 2).await;
        assert!(first.fetcher.is_closed());

        let second = links.connect(a, out.clone());
        assert!(!Arc::ptr_eq(&first, &second));
        links.disconnect(a, false);
        assert!(second.fetcher.is_closed());

        let third = links.connect(a, out.clone());
        let other = links.connect(b, out.clone());
        assert!(!Arc::ptr_eq(&third, &other));
        links.disconnect(b, false);
        assert!(Arc::ptr_eq(&third, &links.connect(a, out)), "b left, not a");
    }
}
