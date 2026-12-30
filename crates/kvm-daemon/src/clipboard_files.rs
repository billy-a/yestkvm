//! Copying files from one PC and pasting them on the other.
//!
//! The PC where files are copied sends only their list (a [`FileManifest`]) through the normal
//! clipboard offer. Nothing else moves until something pastes: the other PC then asks for the
//! contents piece by piece with `FileRead`, and [`FileServer`] answers with `FileData`.
//! The PC asking only ever names a file by its place in the list, never by path.

use kvm_proto::ControlMessage;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Wire MIME type of a [`FileManifest`] sent through `ClipboardOffer`.
pub const MIME_FILES: &str = "application/x-yestkvm-files";
/// Bytes per `FileData`. Small enough that one message fits one encrypted TCP frame, so a key
/// press never waits behind more than one frame of file data.
pub const FILE_CHUNK: u32 = 56 * 1024;
/// Added to the index of a file that changed after it was copied, to read it as it is now. PCs
/// that don't know this answer that there is no such file.
const AS_IT_IS_NOW: u32 = 1 << 31;
/// The offset that asks how large such a file is. The answer is 8 bytes, lowest first. Until the
/// next time this is asked, the file must stay as it was.
const ASK_SIZE: u64 = u64::MAX;
/// `FileRead`s kept in flight per file being pasted.
const READ_AHEAD: usize = 16;
/// Most files and folders one copy may hold.
pub const MAX_FILE_ENTRIES: usize = 10_000;
/// Longest relative path, in UTF-16 units. Windows describes virtual files with a fixed
/// 260-unit name buffer that holds the whole relative path and its terminating zero.
pub const MAX_PATH_UTF16: usize = 259;
/// How long one piece may take before the paste fails.
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a paste waits for a lost connection to come back before it fails.
pub const RECONNECT_WAIT: Duration = Duration::from_secs(60);
/// Earlier copies still served, so a paste that started before a new copy can finish.
const KEPT_TRANSFERS: usize = 4;
/// Seconds between 1601-01-01 (Windows `FILETIME`) and 1970-01-01.
const FILETIME_UNIX_OFFSET_SECS: u64 = 11_644_473_600;

/// One file or folder in a copy.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Relative path with `/` between parts, for example `photos/2024/a.jpg`.
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    /// Last write time as Windows `FILETIME` ticks, 0 when unknown.
    pub modified: u64,
}

/// The list of files and folders the other PC copied. Folders come before what they hold.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileManifest {
    pub transfer_id: u64,
    pub entries: Vec<FileEntry>,
}

impl FileManifest {
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        postcard::to_stdvec(self).map_err(|e| format!("encode file list: {e}"))
    }

    /// Decodes and checks a list received from the other PC.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let manifest: Self =
            postcard::from_bytes(bytes).map_err(|e| format!("decode file list: {e}"))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Rejects lists that could write outside the folder they are pasted into.
    pub fn validate(&self) -> Result<(), String> {
        if self.entries.is_empty() {
            return Err("file list is empty".into());
        }
        if self.entries.len() > MAX_FILE_ENTRIES {
            return Err(format!(
                "file list has more than {MAX_FILE_ENTRIES} entries"
            ));
        }
        for entry in &self.entries {
            check_relative_path(&entry.path)?;
            if entry.is_dir && entry.size != 0 {
                return Err(format!("folder {} has a size", entry.path));
            }
        }
        Ok(())
    }

    pub fn file_count(&self) -> usize {
        self.entries.iter().filter(|e| !e.is_dir).count()
    }

    pub fn total_size(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }
}

fn check_relative_path(path: &str) -> Result<(), String> {
    if path.encode_utf16().count() > MAX_PATH_UTF16 {
        return Err(format!("path is too long: {path}"));
    }
    for part in path.split('/') {
        // Windows drops dots and spaces at the end of a name, which could turn it into "..".
        if part.is_empty() || part.ends_with(['.', ' ']) {
            return Err(format!("bad path: {path:?}"));
        }
        if part
            .chars()
            .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*'))
        {
            return Err(format!("bad character in path: {path:?}"));
        }
    }
    Ok(())
}

/// Lists `roots` and everything inside the folders among them. Links inside folders are
/// skipped so a link loop can't make the list endless. Returns the entries and, for each one,
/// the local path of a file (`None` for folders).
pub fn scan_roots(roots: &[PathBuf]) -> Result<(Vec<FileEntry>, Vec<Option<PathBuf>>), String> {
    let mut entries = Vec::new();
    let mut sources = Vec::new();
    for root in roots {
        let name = root
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("can't copy {}", root.display()))?
            .to_string();
        let meta =
            std::fs::metadata(root).map_err(|e| format!("can't read {}: {e}", root.display()))?;
        add_entry(root, name, &meta, &mut entries, &mut sources)?;
    }
    if entries.is_empty() {
        return Err("nothing to copy".into());
    }
    Ok((entries, sources))
}

fn add_entry(
    local: &Path,
    rel: String,
    meta: &std::fs::Metadata,
    entries: &mut Vec<FileEntry>,
    sources: &mut Vec<Option<PathBuf>>,
) -> Result<(), String> {
    if entries.len() >= MAX_FILE_ENTRIES {
        return Err(format!("more than {MAX_FILE_ENTRIES} files"));
    }
    check_relative_path(&rel)?;
    let modified = meta.modified().map(filetime_ticks).unwrap_or(0);
    if meta.is_dir() {
        entries.push(FileEntry {
            path: rel.clone(),
            is_dir: true,
            size: 0,
            modified,
        });
        sources.push(None);
        let Ok(read_dir) = std::fs::read_dir(local) else {
            return Ok(());
        };
        let mut children: Vec<_> = read_dir.filter_map(Result::ok).collect();
        children.sort_by_key(std::fs::DirEntry::file_name);
        for child in children {
            let Ok(child_meta) = std::fs::symlink_metadata(child.path()) else {
                continue;
            };
            if child_meta.file_type().is_symlink() {
                continue;
            }
            let Some(child_name) = child.file_name().to_str().map(str::to_string) else {
                return Err(format!("can't copy {}", child.path().display()));
            };
            add_entry(
                &child.path(),
                format!("{rel}/{child_name}"),
                &child_meta,
                entries,
                sources,
            )?;
        }
    } else {
        entries.push(FileEntry {
            path: rel,
            is_dir: false,
            size: meta.len(),
            modified,
        });
        sources.push(Some(local.to_path_buf()));
    }
    Ok(())
}

fn filetime_ticks(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| {
            (d.as_secs() + FILETIME_UNIX_OFFSET_SECS) * 10_000_000
                + u64::from(d.subsec_nanos() / 100)
        })
        .unwrap_or(0)
}

fn new_transfer_id() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let id = nanos
        ^ (u64::from(std::process::id()) << 40)
        ^ COUNTER.fetch_add(1, Ordering::Relaxed).rotate_left(17);
    id.max(1)
}

/// Splits a clipboard payload into one `ClipboardOffer` and its `ClipboardChunk`s.
pub fn offer_messages(offer_id: u64, mime: &str, wire: &[u8]) -> Vec<ControlMessage> {
    let chunk = crate::clipboard::CLIPBOARD_CHUNK_SIZE;
    let mut msgs = vec![ControlMessage::ClipboardOffer {
        offer_id,
        mime: mime.to_string(),
        total_len: wire.len() as u32,
    }];
    if wire.is_empty() {
        msgs.push(ControlMessage::ClipboardChunk {
            offer_id,
            offset: 0,
            data: Vec::new(),
        });
    } else {
        for (idx, piece) in wire.chunks(chunk).enumerate() {
            msgs.push(ControlMessage::ClipboardChunk {
                offer_id,
                offset: (idx * chunk) as u32,
                data: piece.to_vec(),
            });
        }
    }
    msgs
}

/// Where file messages leave this PC. It outlives a session: while the PCs are not connected
/// messages are dropped, and the next session plugs itself in again.
#[derive(Clone, Default)]
pub struct Outbox(Arc<Mutex<Option<flume::Sender<ControlMessage>>>>);

impl Outbox {
    pub fn new(out: flume::Sender<ControlMessage>) -> Self {
        let outbox = Self::default();
        outbox.set(Some(out));
        outbox
    }

    pub(crate) fn set(&self, out: Option<flume::Sender<ControlMessage>>) {
        *self.0.lock().expect("file outbox poisoned") = out;
    }

    /// False when the PCs are not connected.
    fn send(&self, msg: ControlMessage) -> bool {
        let out = self.0.lock().expect("file outbox poisoned");
        out.as_ref().is_some_and(|out| out.send(msg).is_ok())
    }
}

enum ServerJob {
    Offer {
        offer_id: u64,
        paths: Vec<PathBuf>,
    },
    Read {
        req_id: u64,
        transfer_id: u64,
        index: u32,
        offset: u64,
        len: u32,
    },
}

/// Runs on the PC where files were copied: lists them for the other PC and answers its
/// `FileRead`s. Disk work happens on its own thread, never on the session loop. The thread
/// ends once the server is dropped and its last job is done.
pub struct FileServer {
    jobs: flume::Sender<ServerJob>,
    problems: flume::Receiver<String>,
}

impl FileServer {
    /// `out` carries the messages to send to the other PC.
    pub fn new(out: Outbox) -> Self {
        let (jobs, rx) = flume::unbounded();
        let (problem_tx, problems) = flume::unbounded();
        let spawned = std::thread::Builder::new()
            .name("yestkvm-file-server".into())
            .spawn(move || serve_files(&rx, &out, &problem_tx));
        if let Err(err) = spawned {
            tracing::warn!(%err, "file server thread did not start");
        }
        Self { jobs, problems }
    }

    /// Lists `paths` and sends the list as clipboard offer `offer_id`.
    pub fn offer(&self, offer_id: u64, paths: Vec<PathBuf>) {
        self.send(ServerJob::Offer { offer_id, paths });
    }

    pub fn read(&self, req_id: u64, transfer_id: u64, index: u32, offset: u64, len: u32) {
        self.send(ServerJob::Read {
            req_id,
            transfer_id,
            index,
            offset,
            len,
        });
    }

    /// Why the last copied files could not be offered, once per failure.
    pub fn take_problem(&self) -> Option<String> {
        self.problems.try_iter().last()
    }

    fn send(&self, job: ServerJob) {
        let _ = self.jobs.send(job);
    }
}

struct Transfer {
    id: u64,
    /// Local path, listed size and listed write time of each file, `None` for folders.
    sources: Vec<Option<(PathBuf, u64, u64)>>,
    /// Size and write time of files that are read as they are now, from when that began.
    now: HashMap<u32, (u64, u64)>,
}

/// Lists `paths` into a transfer and its encoded manifest.
fn prepare_offer(paths: &[PathBuf]) -> Result<(Transfer, Vec<u8>), String> {
    let (entries, sources) = scan_roots(paths)?;
    let sources = sources
        .into_iter()
        .zip(&entries)
        .map(|(path, entry)| path.map(|p| (p, entry.size, entry.modified)))
        .collect();
    let manifest = FileManifest {
        transfer_id: new_transfer_id(),
        entries,
    };
    let wire = manifest.encode()?;
    if wire.len() > crate::clipboard::MAX_CLIPBOARD_BYTES {
        return Err("the file list is too large".into());
    }
    tracing::info!(
        files = manifest.file_count(),
        bytes = manifest.total_size(),
        "offering copied files to the other PC"
    );
    let transfer = Transfer {
        id: manifest.transfer_id,
        sources,
        now: HashMap::new(),
    };
    Ok((transfer, wire))
}

fn serve_files(jobs: &flume::Receiver<ServerJob>, out: &Outbox, problems: &flume::Sender<String>) {
    let mut transfers: VecDeque<Transfer> = VecDeque::new();
    let mut open: Option<((u64, u32), File)> = None;
    while let Ok(job) = jobs.recv() {
        match job {
            ServerJob::Offer { offer_id, paths } => {
                let (transfer, wire) = match prepare_offer(&paths) {
                    Ok(ready) => ready,
                    Err(err) => {
                        tracing::warn!(%err, "copied files were not offered to the other PC");
                        let _ = problems.send(format!("Files not sent: {err}"));
                        continue;
                    }
                };
                transfers.push_back(transfer);
                while transfers.len() > KEPT_TRANSFERS {
                    transfers.pop_front();
                }
                for msg in offer_messages(offer_id, MIME_FILES, &wire) {
                    out.send(msg);
                }
            }
            ServerJob::Read {
                req_id,
                transfer_id,
                index,
                offset,
                len,
            } => {
                let piece = (index, offset, len);
                let reply = match read_piece(&mut transfers, &mut open, transfer_id, piece) {
                    Ok(data) => ControlMessage::FileData { req_id, data },
                    Err(message) => {
                        open = None;
                        ControlMessage::FileError { req_id, message }
                    }
                };
                out.send(reply);
            }
        }
    }
}

fn read_piece(
    transfers: &mut VecDeque<Transfer>,
    open: &mut Option<((u64, u32), File)>,
    transfer_id: u64,
    (index, offset, len): (u32, u64, u32),
) -> Result<Vec<u8>, String> {
    if len > FILE_CHUNK {
        return Err("asked for too much at once".into());
    }
    let key = (transfer_id, index);
    let as_it_is_now = index & AS_IT_IS_NOW != 0;
    let begins = if as_it_is_now {
        offset == ASK_SIZE
    } else {
        offset == 0
    };
    if begins || open.as_ref().map(|(k, _)| *k) != Some(key) {
        let transfer = transfers
            .iter_mut()
            .find(|t| t.id == transfer_id)
            .ok_or("these files are no longer on the other PC's clipboard")?;
        let (path, listed_size, listed_time) = transfer
            .sources
            .get((index & !AS_IT_IS_NOW) as usize)
            .and_then(Option::as_ref)
            .ok_or("no such file")?;
        let file = File::open(path).map_err(|e| format!("can't open {}: {e}", path.display()))?;
        // The other PC only asks for the size it was told, so a file that grew would arrive cut.
        // It has to ask for the size again then. The write time also catches an edit that kept the
        // size, which matters when a paste goes on after a reconnect.
        let now = file
            .metadata()
            .map_err(|e| format!("can't read file: {e}"))?;
        let time = now.modified().map(filetime_ticks).unwrap_or(0);
        let now = (now.len(), time);
        if as_it_is_now && begins {
            transfer.now.insert(index, now);
            *open = Some((key, file));
            return Ok(now.0.to_le_bytes().to_vec());
        }
        let expected = if as_it_is_now {
            transfer.now.get(&index).copied()
        } else {
            Some((*listed_size, *listed_time))
        };
        if expected != Some(now) {
            return Err(format!("{} changed after it was copied", path.display()));
        }
        *open = Some((key, file));
    }
    let (_, file) = open.as_mut().expect("opened above");
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("can't read file: {e}"))?;
    let mut data = Vec::with_capacity(len as usize);
    file.take(u64::from(len))
        .read_to_end(&mut data)
        .map_err(|e| format!("can't read file: {e}"))?;
    Ok(data)
}

enum ReadError {
    /// The connection dropped while the answer was on its way. Ask again once it is back.
    ConnectionLost,
    /// The other PC can't or won't send it.
    Refused(String),
    Failed(String),
}

type Reply = Result<Vec<u8>, ReadError>;

#[derive(Default)]
struct FetchState {
    next_req: u64,
    pending: HashMap<u64, flume::Sender<Reply>>,
    closed: Option<String>,
    /// Since when the PCs are not connected.
    paused: Option<Instant>,
}

/// Runs on the PC where files are pasted: sends `FileRead`s and hands each answer to the
/// reader waiting for it. Answers may arrive on any thread.
pub struct FileFetcher {
    out: Outbox,
    state: Mutex<FetchState>,
    resumed: Condvar,
    reconnect_wait: Duration,
}

impl FileFetcher {
    pub fn new(out: Outbox) -> Arc<Self> {
        Self::with_reconnect_wait(out, RECONNECT_WAIT)
    }

    fn with_reconnect_wait(out: Outbox, reconnect_wait: Duration) -> Arc<Self> {
        Arc::new(Self {
            out,
            state: Mutex::new(FetchState::default()),
            resumed: Condvar::new(),
            reconnect_wait,
        })
    }

    /// Sends a `FileRead`. While the PCs are not connected it waits for them to reconnect.
    fn request(
        &self,
        transfer_id: u64,
        index: u32,
        offset: u64,
        len: u32,
    ) -> Result<(u64, flume::Receiver<Reply>), String> {
        let (tx, rx) = flume::bounded(1);
        let req_id = {
            let mut state = self.state.lock().expect("file fetcher poisoned");
            loop {
                if let Some(reason) = &state.closed {
                    return Err(reason.clone());
                }
                let Some(since) = state.paused else { break };
                let left = self
                    .reconnect_wait
                    .checked_sub(since.elapsed())
                    .ok_or("the other PC did not come back")?;
                state = self
                    .resumed
                    .wait_timeout(state, left)
                    .expect("file fetcher poisoned")
                    .0;
            }
            state.next_req = state.next_req.wrapping_add(1);
            let req_id = state.next_req;
            state.pending.insert(req_id, tx);
            req_id
        };
        // When it can't be sent the session is ending, and `pause` or `close` answers the reader.
        self.out.send(ControlMessage::FileRead {
            req_id,
            transfer_id,
            index,
            offset,
            len,
        });
        Ok((req_id, rx))
    }

    fn forget(&self, req_id: u64) {
        self.state
            .lock()
            .expect("file fetcher poisoned")
            .pending
            .remove(&req_id);
    }

    /// Hands a `FileData` or `FileError` to its reader. Answers nobody waits for any more,
    /// for example after a paste was cancelled, are dropped.
    pub fn deliver(&self, msg: ControlMessage) {
        let (req_id, reply) = match msg {
            ControlMessage::FileData { req_id, data } => (req_id, Ok(data)),
            ControlMessage::FileError { req_id, message } => {
                (req_id, Err(ReadError::Refused(message)))
            }
            _ => return,
        };
        let waiter = self
            .state
            .lock()
            .expect("file fetcher poisoned")
            .pending
            .remove(&req_id);
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }

    /// The connection dropped. Reads wait for [`Self::resume`] and then go on where they were.
    pub fn pause(&self) {
        let pending = {
            let mut state = self.state.lock().expect("file fetcher poisoned");
            state.paused.get_or_insert_with(Instant::now);
            std::mem::take(&mut state.pending)
        };
        for (_, waiter) in pending {
            let _ = waiter.send(Err(ReadError::ConnectionLost));
        }
    }

    pub fn resume(&self) {
        self.state.lock().expect("file fetcher poisoned").paused = None;
        self.resumed.notify_all();
    }

    /// Fails every read in flight and every later one, for example when the user disconnects.
    pub fn close(&self, reason: &str) {
        let pending = {
            let mut state = self.state.lock().expect("file fetcher poisoned");
            state.closed = Some(reason.to_string());
            std::mem::take(&mut state.pending)
        };
        self.resumed.notify_all();
        for (_, waiter) in pending {
            let _ = waiter.send(Err(ReadError::Failed(reason.to_string())));
        }
    }

    pub fn is_closed(&self) -> bool {
        self.state
            .lock()
            .expect("file fetcher poisoned")
            .closed
            .is_some()
    }
}

struct InFlight {
    req_id: u64,
    offset: u64,
    len: u32,
    rx: flume::Receiver<Reply>,
}

/// Reads one file from the other PC, asking for the next pieces before they are needed.
pub struct RemoteFile {
    fetcher: Arc<FileFetcher>,
    transfer_id: u64,
    index: u32,
    size: u64,
    pos: u64,
    ahead: VecDeque<InFlight>,
    next_offset: u64,
    buf: Vec<u8>,
    buf_offset: u64,
    timeout: Duration,
    /// Whether the size was asked for again, because the file changed after it was copied.
    asked_size: bool,
}

impl RemoteFile {
    pub fn new(fetcher: Arc<FileFetcher>, transfer_id: u64, index: u32, size: u64) -> Self {
        Self {
            fetcher,
            transfer_id,
            index,
            size,
            pos: 0,
            ahead: VecDeque::new(),
            next_offset: 0,
            buf: Vec::new(),
            buf_offset: 0,
            timeout: READ_TIMEOUT,
            asked_size: false,
        }
    }

    #[cfg(test)]
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn position(&self) -> u64 {
        self.pos
    }

    pub fn seek_to(&mut self, pos: u64) {
        self.pos = pos;
    }

    /// Fills as much of `out` as the file has left. Returns 0 only at the end.
    pub fn read_full(&mut self, out: &mut [u8]) -> Result<usize, String> {
        let mut done = 0;
        while done < out.len() {
            let n = self.read_some(&mut out[done..])?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(done)
    }

    fn read_some(&mut self, out: &mut [u8]) -> Result<usize, String> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.size == 0 {
            // It may have been empty only when it was copied.
            self.read_as_it_is_now()?;
        }
        if self.pos >= self.size {
            return Ok(0);
        }
        let buffered =
            self.pos >= self.buf_offset && self.pos < self.buf_offset + self.buf.len() as u64;
        if !buffered {
            if self.ahead.front().map(|p| p.offset) != Some(self.pos) {
                self.drop_ahead();
                self.next_offset = self.pos;
            }
            self.fill()?;
            let piece = self.ahead.pop_front().expect("fill queued a read");
            let data = match self.wait_for(piece.req_id, &piece.rx) {
                Ok(data) => data,
                Err(ReadError::Failed(err)) => return Err(err),
                Err(ReadError::Refused(err)) => {
                    // Windows copies a file as it is when it is pasted. Nothing of the old one
                    // was handed out yet, so this can do the same.
                    if self.buf.is_empty() && self.pos == 0 && self.read_as_it_is_now()? {
                        return self.read_some(out);
                    }
                    return Err(err);
                }
                Err(ReadError::ConnectionLost) => {
                    self.drop_ahead();
                    self.next_offset = self.pos;
                    return self.read_some(out);
                }
            };
            if data.len() != piece.len as usize {
                return Err("the file changed on the other PC while it was copied".into());
            }
            self.buf = data;
            self.buf_offset = piece.offset;
            self.fill()?;
        }
        let start = (self.pos - self.buf_offset) as usize;
        let n = out.len().min(self.buf.len() - start);
        out[..n].copy_from_slice(&self.buf[start..start + n]);
        self.pos += n as u64;
        Ok(n)
    }

    fn wait_for(&self, req_id: u64, rx: &flume::Receiver<Reply>) -> Reply {
        rx.recv_timeout(self.timeout).unwrap_or_else(|err| {
            self.fetcher.forget(req_id);
            Err(ReadError::Failed(
                match err {
                    flume::RecvTimeoutError::Timeout => "the other PC stopped sending the file",
                    flume::RecvTimeoutError::Disconnected => {
                        "the connection to the other PC is closed"
                    }
                }
                .into(),
            ))
        })
    }

    /// Asks for the size again and reads the file as it is now. False when the other PC can't.
    fn read_as_it_is_now(&mut self) -> Result<bool, String> {
        if std::mem::replace(&mut self.asked_size, true) {
            return Ok(false);
        }
        self.drop_ahead();
        let index = self.index | AS_IT_IS_NOW;
        let size = loop {
            let (req_id, rx) = self.fetcher.request(self.transfer_id, index, ASK_SIZE, 8)?;
            match self.wait_for(req_id, &rx) {
                Ok(data) => match <[u8; 8]>::try_from(data) {
                    Ok(bytes) => break u64::from_le_bytes(bytes),
                    Err(_) => return Ok(false),
                },
                Err(ReadError::ConnectionLost) => {}
                Err(ReadError::Refused(_)) => return Ok(false),
                Err(ReadError::Failed(err)) => return Err(err),
            }
        };
        (self.index, self.size, self.next_offset) = (index, size, 0);
        Ok(true)
    }

    fn fill(&mut self) -> Result<(), String> {
        while self.ahead.len() < READ_AHEAD && self.next_offset < self.size {
            let len = (self.size - self.next_offset).min(u64::from(FILE_CHUNK)) as u32;
            let (req_id, rx) =
                self.fetcher
                    .request(self.transfer_id, self.index, self.next_offset, len)?;
            self.ahead.push_back(InFlight {
                req_id,
                offset: self.next_offset,
                len,
                rx,
            });
            self.next_offset += u64::from(len);
        }
        Ok(())
    }

    fn drop_ahead(&mut self) {
        for piece in self.ahead.drain(..) {
            self.fetcher.forget(piece.req_id);
        }
    }
}

impl Drop for RemoteFile {
    fn drop(&mut self) {
        self.drop_ahead();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct TempDir(pub PathBuf);

    impl TempDir {
        pub(crate) fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "yestkvm-files-{tag}-{}-{}",
                std::process::id(),
                new_transfer_id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn pattern(len: usize, seed: u32) -> Vec<u8> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state >> 24) as u8
            })
            .collect()
    }

    /// Both PCs in one process: offers `roots`, then lets the fetcher's `FileRead`s reach the
    /// server and the server's answers reach the fetcher, through the real message types.
    pub(crate) struct Loopback {
        _server: FileServer,
        pub fetcher: Arc<FileFetcher>,
        pub manifest: FileManifest,
        _pump: std::thread::JoinHandle<()>,
    }

    pub(crate) fn loopback(roots: &[PathBuf]) -> Loopback {
        let (server_tx, server_rx) = flume::unbounded();
        let (fetch_tx, fetch_rx) = flume::unbounded();
        let server = FileServer::new(Outbox::new(server_tx));
        let fetcher = FileFetcher::new(Outbox::new(fetch_tx));

        server.offer(7, roots.to_vec());
        let mut wire = Vec::new();
        let mut total = None;
        while total != Some(wire.len()) {
            match server_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("offer")
            {
                ControlMessage::ClipboardOffer {
                    offer_id,
                    mime,
                    total_len,
                } => {
                    assert_eq!((offer_id, mime.as_str()), (7, MIME_FILES));
                    total = Some(total_len as usize);
                }
                ControlMessage::ClipboardChunk { offset, data, .. } => {
                    assert_eq!(offset as usize, wire.len());
                    wire.extend_from_slice(&data);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        let manifest = FileManifest::decode(&wire).expect("decode manifest");

        let jobs = server.jobs.clone();
        let replies = Arc::clone(&fetcher);
        let pump = std::thread::spawn(move || {
            loop {
                let alive = flume::Selector::new()
                    .recv(&fetch_rx, |msg| {
                        if let Ok(ControlMessage::FileRead {
                            req_id,
                            transfer_id,
                            index,
                            offset,
                            len,
                        }) = msg
                        {
                            let _ = jobs.send(ServerJob::Read {
                                req_id,
                                transfer_id,
                                index,
                                offset,
                                len,
                            });
                        }
                        msg.is_ok()
                    })
                    .recv(&server_rx, |msg| {
                        if let Ok(msg) = msg {
                            replies.deliver(msg);
                            true
                        } else {
                            false
                        }
                    })
                    .wait();
                if !alive {
                    break;
                }
            }
        });
        Loopback {
            _server: server,
            fetcher,
            manifest,
            _pump: pump,
        }
    }

    #[test]
    fn manifest_lists_folders_before_their_files() {
        let tmp = TempDir::new("scan");
        let root = tmp.0.join("album");
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/b.bin"), [1u8; 10]).unwrap();
        std::fs::write(root.join("a.txt"), b"").unwrap();
        let single = tmp.0.join("single.dat");
        std::fs::write(&single, [9u8; 3]).unwrap();

        let (entries, sources) = scan_roots(&[root, single.clone()]).expect("scan");
        let listed: Vec<_> = entries
            .iter()
            .map(|e| (e.path.as_str(), e.is_dir, e.size))
            .collect();
        assert_eq!(
            listed,
            [
                ("album", true, 0),
                ("album/a.txt", false, 0),
                ("album/empty", true, 0),
                ("album/sub", true, 0),
                ("album/sub/b.bin", false, 10),
                ("single.dat", false, 3),
            ]
        );
        assert_eq!(sources[0], None);
        assert_eq!(sources[5], Some(single));
        assert!(entries.iter().all(|e| e.modified > 0));
    }

    #[test]
    fn manifest_rejects_paths_that_escape_the_paste_folder() {
        for bad in [
            "../x",
            "a/../../x",
            "",
            "a//b",
            "C:/Windows/x",
            "a\\b",
            "./a",
            "a/\u{1}",
            ".. /x",
            "a/...",
            "a.",
        ] {
            let manifest = FileManifest {
                transfer_id: 1,
                entries: vec![FileEntry {
                    path: bad.into(),
                    is_dir: false,
                    size: 1,
                    modified: 0,
                }],
            };
            let wire = manifest.encode().unwrap();
            assert!(FileManifest::decode(&wire).is_err(), "{bad:?} was accepted");
        }
        let long = FileManifest {
            transfer_id: 1,
            entries: vec![FileEntry {
                path: "a".repeat(MAX_PATH_UTF16 + 1),
                is_dir: false,
                size: 1,
                modified: 0,
            }],
        };
        assert!(long.validate().is_err());
    }

    #[test]
    fn pasted_files_arrive_byte_for_byte() {
        let tmp = TempDir::new("pull");
        let big = pattern(FILE_CHUNK as usize * 40 + 123, 5);
        let exact = pattern(FILE_CHUNK as usize * 2, 9);
        std::fs::write(tmp.0.join("big.bin"), &big).unwrap();
        std::fs::write(tmp.0.join("exact.bin"), &exact).unwrap();
        std::fs::write(tmp.0.join("empty.bin"), b"").unwrap();
        let roots = vec![
            tmp.0.join("big.bin"),
            tmp.0.join("exact.bin"),
            tmp.0.join("empty.bin"),
        ];
        let lb = loopback(&roots);

        for (index, want) in [(0u32, &big), (1, &exact), (2, &Vec::new())] {
            let entry = &lb.manifest.entries[index as usize];
            assert_eq!(entry.size, want.len() as u64);
            let mut file = RemoteFile::new(
                Arc::clone(&lb.fetcher),
                lb.manifest.transfer_id,
                index,
                entry.size,
            );
            let mut got = Vec::new();
            // Odd buffer sizes so reads straddle the pieces.
            let mut buf = vec![0u8; 100_003];
            loop {
                let n = file.read_full(&mut buf).expect("read");
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            assert!(got == *want, "file {index} differs");
        }
    }

    #[test]
    fn seeking_back_reads_the_right_bytes() {
        let tmp = TempDir::new("seek");
        let data = pattern(FILE_CHUNK as usize * 5, 3);
        std::fs::write(tmp.0.join("f.bin"), &data).unwrap();
        let lb = loopback(&[tmp.0.join("f.bin")]);
        let mut file = RemoteFile::new(
            Arc::clone(&lb.fetcher),
            lb.manifest.transfer_id,
            0,
            data.len() as u64,
        );
        let mut buf = vec![0u8; 1000];
        file.seek_to(FILE_CHUNK as u64 * 3 + 7);
        file.read_full(&mut buf).unwrap();
        let at = FILE_CHUNK as usize * 3 + 7;
        assert_eq!(buf, data[at..at + 1000]);
        file.seek_to(10);
        file.read_full(&mut buf).unwrap();
        assert_eq!(buf, data[10..1010]);
    }

    #[test]
    fn reads_fail_at_once_after_disconnect() {
        let (out, _rx) = flume::unbounded();
        let fetcher = FileFetcher::new(Outbox::new(out));
        let mut file =
            RemoteFile::new(Arc::clone(&fetcher), 1, 0, 1000).with_timeout(Duration::from_secs(30));
        let closer = Arc::clone(&fetcher);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            closer.close("disconnected");
        });
        let started = std::time::Instant::now();
        let mut buf = [0u8; 10];
        assert_eq!(file.read_full(&mut buf), Err("disconnected".into()));
        assert!(started.elapsed() < Duration::from_secs(5));
        t.join().unwrap();
        assert!(file.read_full(&mut buf).is_err());
    }

    /// Answers `FileRead`s for a file with contents `data`, `count` times.
    fn answer(rx: &flume::Receiver<ControlMessage>, to: &FileFetcher, data: &[u8], count: usize) {
        for _ in 0..count {
            let msg = rx.recv_timeout(Duration::from_secs(5)).expect("a read");
            deliver_piece(msg, to, data);
        }
    }

    fn deliver_piece(read: ControlMessage, to: &FileFetcher, data: &[u8]) {
        let ControlMessage::FileRead {
            req_id,
            offset,
            len,
            ..
        } = read
        else {
            panic!("unexpected {read:?}");
        };
        let at = offset as usize;
        to.deliver(ControlMessage::FileData {
            req_id,
            data: data[at..at + len as usize].to_vec(),
        });
    }

    #[test]
    fn a_paste_goes_on_where_it_was_after_a_reconnect() {
        let pieces = READ_AHEAD * 2;
        let data = pattern(FILE_CHUNK as usize * pieces, 21);
        let outbox = Outbox::default();
        let (first_tx, first_rx) = flume::unbounded();
        outbox.set(Some(first_tx));
        let fetcher = FileFetcher::new(outbox.clone());

        let reader = Arc::clone(&fetcher);
        let size = data.len();
        let paste = std::thread::spawn(move || {
            let mut file = RemoteFile::new(reader, 1, 0, size as u64);
            let mut got = vec![0u8; size];
            file.read_full(&mut got).map(|n| (n, got))
        });

        answer(&first_rx, &fetcher, &data, 5);
        outbox.set(None);
        fetcher.pause();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!paste.is_finished(), "the paste gave up at the disconnect");

        let (second_tx, second_rx) = flume::unbounded();
        outbox.set(Some(second_tx));
        fetcher.resume();
        // A piece may be asked for twice around the drop, but never one that had arrived.
        while !paste.is_finished() {
            match second_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(msg) => {
                    let ControlMessage::FileRead { offset, .. } = &msg else {
                        panic!("unexpected {msg:?}");
                    };
                    assert!(*offset >= u64::from(FILE_CHUNK) * 5, "started over");
                    deliver_piece(msg, &fetcher, &data);
                }
                Err(_) => continue,
            }
        }
        let (n, got) = paste.join().unwrap().expect("paste");
        assert_eq!(n, size);
        assert!(got == data, "bytes differ after the reconnect");
    }

    #[test]
    fn a_paste_fails_when_the_other_pc_stays_away() {
        let fetcher =
            FileFetcher::with_reconnect_wait(Outbox::default(), Duration::from_millis(50));
        fetcher.pause();
        let mut file = RemoteFile::new(Arc::clone(&fetcher), 1, 0, 10);
        let err = file.read_full(&mut [0u8; 10]).expect_err("nobody there");
        assert!(err.contains("did not come back"), "{err}");
    }

    #[test]
    fn a_file_that_changed_after_the_copy_is_pasted_as_it_is_now() {
        let tmp = TempDir::new("changed");
        let path = tmp.0.join("notes.txt");
        for copied in [&b"short"[..], b""] {
            std::fs::write(&path, copied).unwrap();
            let lb = loopback(std::slice::from_ref(&path));
            let paste = || {
                let size = lb.manifest.entries[0].size;
                let id = lb.manifest.transfer_id;
                RemoteFile::new(Arc::clone(&lb.fetcher), id, 0, size)
            };
            let long = pattern(FILE_CHUNK as usize * 20 + 5, 4);
            for now in [copied, b"a longer version", b"tiny", b"", &long] {
                std::fs::write(&path, now).unwrap();
                let mut got = vec![0u8; long.len() + 1];
                let n = paste().read_full(&mut got).unwrap();
                assert!(got[..n] == *now, "{} bytes, got {n}", now.len());
            }

            // A log that is written to all the time.
            let mut file = paste();
            let mut got = vec![0u8; long.len() + 1];
            assert_eq!(file.read_full(&mut got[..10]), Ok(10));
            let mut log = File::options().append(true).open(&path).unwrap();
            std::io::Write::write_all(&mut log, b"one more line").unwrap();
            let n = 10 + file.read_full(&mut got[10..]).unwrap();
            assert!(got[..n] == long);
        }
    }

    #[test]
    fn a_changed_file_is_refused_when_one_pc_has_an_older_version() {
        let tmp = TempDir::new("changed-old");
        let path = tmp.0.join("notes.txt");
        std::fs::write(&path, b"short").unwrap();

        // The older one pastes: it asks for the size from the list, which would cut the file.
        let lb = loopback(std::slice::from_ref(&path));
        std::fs::write(&path, b"a longer version").unwrap();
        let id = lb.manifest.transfer_id;
        let mut newer = RemoteFile::new(Arc::clone(&lb.fetcher), id, 0, 5);
        assert_eq!(newer.read_full(&mut [0u8; 99]), Ok(16));
        let mut older = RemoteFile::new(Arc::clone(&lb.fetcher), id, 0, 5);
        older.asked_size = true;
        let err = older.read_full(&mut [0u8; 5]).expect_err("stale size");
        assert!(err.contains("changed"), "{err}");

        // The older one has the file.
        let (out, reads) = flume::unbounded();
        let fetcher = FileFetcher::new(Outbox::new(out));
        let to = Arc::clone(&fetcher);
        let older = std::thread::spawn(move || {
            for message in ["changed", "no such file"] {
                let Ok(ControlMessage::FileRead { req_id, .. }) = reads.recv() else {
                    panic!("no read");
                };
                let message = message.into();
                to.deliver(ControlMessage::FileError { req_id, message });
            }
        });
        let mut file = RemoteFile::new(fetcher, 1, 0, 5);
        assert_eq!(file.read_full(&mut [0u8; 5]), Err("changed".into()));
        older.join().unwrap();
    }

    #[test]
    fn files_that_cannot_be_listed_are_reported() {
        let (out, _rx) = flume::unbounded();
        let server = FileServer::new(Outbox::new(out));
        server.offer(1, vec![std::env::temp_dir().join("yestkvm-no-such-file")]);
        let problem = server
            .problems
            .recv_timeout(Duration::from_secs(5))
            .expect("problem reported");
        assert!(problem.starts_with("Files not sent"), "{problem}");
    }

    #[test]
    fn server_only_reads_files_it_listed() {
        let tmp = TempDir::new("index");
        std::fs::create_dir_all(tmp.0.join("d")).unwrap();
        std::fs::write(tmp.0.join("d/f"), b"hi").unwrap();
        let lb = loopback(&[tmp.0.join("d")]);
        let read = |transfer_id, index, len| {
            let mut file = RemoteFile::new(Arc::clone(&lb.fetcher), transfer_id, index, len);
            let mut buf = [0u8; 2];
            file.read_full(&mut buf).map(|_| buf)
        };
        let id = lb.manifest.transfer_id;
        assert_eq!(read(id, 1, 2), Ok(*b"hi"));
        assert!(read(id, 0, 2).is_err(), "a folder has no contents");
        assert!(read(id, 9, 2).is_err());
        assert!(read(id ^ 1, 1, 2).is_err());
    }
}
