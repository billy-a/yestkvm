//! Cross-PC clipboard synchronization engine (UTF-8 text, PNG images and copied files) with
//! echo-loop suppression, 16 KiB `Bulk` chunking, and 8 MiB payload safety bounds.

use crate::clipboard_files::{FileManifest, MIME_FILES};
use kvm_core::Options;
use kvm_proto::ControlMessage;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Maximum clipboard payload accepted or transmitted over the control stream (8 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 8 * 1024 * 1024;
/// Chunk size per `ControlMessage::ClipboardChunk` sent on the `Bulk` lane.
pub const CLIPBOARD_CHUNK_SIZE: usize = 16 * 1024;
/// Wire MIME type for UTF-8 plain text.
pub const MIME_TEXT_PLAIN: &str = "text/plain;charset=utf-8";
/// Wire MIME type for PNG images.
pub const MIME_IMAGE_PNG: &str = "image/png";

/// Wire MIME type for [`ClipboardPayload::Secret`].
pub const MIME_SECRET: &str = "text/plain;charset=utf-8;secret";

/// Supported cross-PC clipboard contents.
#[derive(Clone, Eq, PartialEq)]
pub enum ClipboardPayload {
    Text(String),
    /// Text that must stay out of the clipboard history and the cloud, such as a password copied
    /// from a password manager. Empty when the password manager took it back.
    Secret(String),
    Png(Vec<u8>),
    /// Files and folders copied on this PC. Sent as a [`FileManifest`] built off the
    /// session loop, see [`ClipboardSyncEngine::take_file_offer`].
    Files(Vec<PathBuf>),
    /// Files copied on the other PC, pasted by pulling their contents on demand.
    RemoteFiles(FileManifest),
}

/// Never shows what was copied, because this can end up in a log.
impl std::fmt::Debug for ClipboardPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ClipboardPayload({})", self.mime())
    }
}

impl ClipboardPayload {
    pub fn mime(&self) -> &'static str {
        match self {
            Self::Text(_) => MIME_TEXT_PLAIN,
            Self::Secret(_) => MIME_SECRET,
            Self::Png(_) => MIME_IMAGE_PNG,
            Self::Files(_) | Self::RemoteFiles(_) => MIME_FILES,
        }
    }

    /// Takes back a [`Self::Secret`].
    fn clears(&self) -> bool {
        matches!(self, Self::Secret(text) if text.is_empty())
    }

    /// Bytes sent for this payload. Empty for local files, whose list is built elsewhere.
    pub fn encode_wire(&self) -> Vec<u8> {
        match self {
            Self::Text(text) | Self::Secret(text) => text.as_bytes().to_vec(),
            Self::Png(bytes) => bytes.clone(),
            Self::Files(_) => Vec::new(),
            Self::RemoteFiles(manifest) => manifest.encode().unwrap_or_default(),
        }
    }

    pub fn decode_wire(mime: &str, bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_CLIPBOARD_BYTES {
            return Err(format!(
                "clipboard payload exceeds {MAX_CLIPBOARD_BYTES} byte limit ({} bytes)",
                bytes.len()
            ));
        }
        match mime {
            MIME_TEXT_PLAIN | MIME_SECRET => {
                let text = std::str::from_utf8(bytes)
                    .map_err(|e| format!("invalid UTF-8 clipboard text: {e}"))?
                    .to_string();
                Ok(if mime == MIME_SECRET {
                    Self::Secret(text)
                } else {
                    Self::Text(text)
                })
            }
            MIME_IMAGE_PNG => {
                // Its pixels are looked at when it is put on the clipboard, off the session loop.
                png::Decoder::new(Cursor::new(bytes))
                    .read_info()
                    .map_err(|e| format!("PNG decode header error: {e}"))?;
                Ok(Self::Png(bytes.to_vec()))
            }
            MIME_FILES => Ok(Self::RemoteFiles(FileManifest::decode(bytes)?)),
            other => Err(format!("unsupported clipboard MIME type: {other}")),
        }
    }

    pub fn content_hash(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(self.mime().as_bytes());
        hasher.update([0u8]);
        match self {
            Self::Text(text) | Self::Secret(text) => hasher.update(text.as_bytes()),
            Self::Png(bytes) => hasher.update(bytes),
            Self::Files(paths) => {
                for path in paths {
                    hasher.update(path.as_os_str().as_encoded_bytes());
                    hasher.update([0u8]);
                }
            }
            Self::RemoteFiles(manifest) => hasher.update(manifest.encode().unwrap_or_default()),
        }
        hasher.finalize().into()
    }
}

/// Encodes tightly packed RGBA pixels into PNG bytes using pure-Rust `png`.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "PNG dimensions overflow".to_string())?;
    if rgba.len() != expected {
        return Err(format!(
            "RGBA length mismatch: expected {expected} bytes for {width}x{height}, got {}",
            rgba.len()
        ));
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("PNG header error: {e}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| format!("PNG write error: {e}"))?;
        writer
            .finish()
            .map_err(|e| format!("PNG finish error: {e}"))?;
    }
    if out.len() > MAX_CLIPBOARD_BYTES {
        return Err("encoded PNG exceeds 8 MiB clipboard limit".into());
    }
    Ok(out)
}

/// Decodes a PNG buffer into `(width, height, rgba_bytes)` with 8-bit RGBA normalization.
pub fn decode_png_rgba(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if png_bytes.len() > MAX_CLIPBOARD_BYTES {
        return Err("PNG buffer exceeds 8 MiB clipboard limit".into());
    }
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("PNG decode header error: {e}"))?;
    let output_len = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG output buffer size overflow".to_string())?;
    if output_len > MAX_CLIPBOARD_BYTES * 4 {
        return Err("decoded PNG pixel buffer exceeds safety ceiling".into());
    }
    let mut buf = vec![0u8; output_len];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("PNG decode frame error: {e}"))?;
    buf.truncate(info.buffer_size());

    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut expanded = Vec::with_capacity((info.width * info.height * 4) as usize);
            for chunk in buf.as_chunks::<3>().0 {
                expanded.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            expanded
        }
        png::ColorType::GrayscaleAlpha => {
            let mut expanded = Vec::with_capacity((info.width * info.height * 4) as usize);
            for chunk in buf.as_chunks::<2>().0 {
                expanded.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            expanded
        }
        png::ColorType::Grayscale => {
            let mut expanded = Vec::with_capacity((info.width * info.height * 4) as usize);
            for &g in &buf {
                expanded.extend_from_slice(&[g, g, g, 255]);
            }
            expanded
        }
        other => {
            return Err(format!("unsupported decoded PNG color type: {other:?}"));
        }
    };

    Ok((info.width, info.height, rgba))
}

/// OS clipboard backend abstraction.
pub trait ClipboardProvider: Send + Sync {
    /// Returns a monotonically incrementing OS clipboard sequence counter (or 0 if unsupported).
    fn sequence_number(&self) -> u64;

    /// Reads the current text or PNG image payload from the clipboard, if supported.
    fn read(&self) -> Result<Option<ClipboardPayload>, String>;

    /// Writes `payload` to the local OS clipboard.
    fn write(&self, payload: &ClipboardPayload) -> Result<(), String>;

    /// Starts [`Self::read`]. An app may hand over what was copied only when someone asks for it,
    /// and can take seconds then.
    fn start_read(&self) -> Answer<Option<ClipboardPayload>> {
        answer(self.read())
    }

    /// Starts [`Self::write`] and answers with the sequence number right after it.
    fn start_write(&self, payload: ClipboardPayload) -> Answer<u64> {
        answer(self.write(&payload).map(|()| self.sequence_number()))
    }
}

/// Gets the result of something the clipboard is still busy with.
pub type Answer<T> = flume::Receiver<Result<T, String>>;

fn answer<T>(result: Result<T, String>) -> Answer<T> {
    let (tx, rx) = flume::bounded(1);
    let _ = tx.send(result);
    rx
}

/// Deterministic in-memory clipboard test double for CI & unit tests.
#[derive(Default)]
pub struct MockClipboardProvider {
    current: Mutex<Option<ClipboardPayload>>,
    seq: AtomicU64,
}

impl MockClipboardProvider {
    pub fn new(initial: Option<ClipboardPayload>) -> Self {
        let initial_seq = u64::from(initial.is_some());
        Self {
            current: Mutex::new(initial),
            seq: AtomicU64::new(initial_seq),
        }
    }

    pub fn set_local(&self, payload: Option<ClipboardPayload>) {
        *self.current.lock().expect("mock clipboard poisoned") = payload;
        self.seq.fetch_add(1, Ordering::AcqRel);
    }

    pub fn snapshot(&self) -> Option<ClipboardPayload> {
        self.current
            .lock()
            .expect("mock clipboard poisoned")
            .clone()
    }
}

impl ClipboardProvider for MockClipboardProvider {
    fn sequence_number(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    fn read(&self) -> Result<Option<ClipboardPayload>, String> {
        Ok(self.snapshot())
    }

    fn write(&self, payload: &ClipboardPayload) -> Result<(), String> {
        *self.current.lock().expect("mock clipboard poisoned") = Some(payload.clone());
        self.seq.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct IncomingOffer {
    mime: String,
    total_len: usize,
    buffer: Vec<u8>,
    received: usize,
}

/// How long the session loop, which also moves the mouse, waits for the clipboard. Text is there
/// well before that.
const PATIENCE: Duration = Duration::from_millis(10);
/// How often a copy is tried again that could not be read, because another app had the clipboard.
const READ_TRIES: u32 = 20;

/// What the clipboard is busy with.
#[derive(Debug)]
enum Busy {
    Reading(Answer<Option<ClipboardPayload>>),
    Writing {
        done: Answer<u64>,
        secret: bool,
        event: String,
    },
}

/// Coordinates bidirectional clipboard replication with echo-loop suppression and chunking.
#[derive(Debug)]
pub struct ClipboardSyncEngine {
    enabled: bool,
    /// Only the clipboard fields matter here.
    options: Options,
    next_offer_id: u64,
    last_sequence_num: u64,
    last_seen_local_hash: Option<[u8; 32]>,
    last_applied_remote_hash: Option<[u8; 32]>,
    incoming: HashMap<u64, IncomingOffer>,
    busy: Option<Busy>,
    /// Copied on the other PC while the clipboard here was busy.
    next_remote: Option<ClipboardPayload>,
    failed_reads: u32,
    file_offer: Option<(u64, Vec<PathBuf>)>,
    /// The last thing sent was a [`ClipboardPayload::Secret`].
    secret_sent: bool,
    /// Clipboard sequence number right after a secret of the other PC was put there.
    secret_received: Option<u64>,
    sent_count: u64,
    received_count: u64,
    last_event: String,
}

impl Default for ClipboardSyncEngine {
    fn default() -> Self {
        Self::new(true)
    }
}

impl ClipboardSyncEngine {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            options: Options::default(),
            next_offer_id: 1,
            last_sequence_num: 0,
            last_seen_local_hash: None,
            last_applied_remote_hash: None,
            incoming: HashMap::new(),
            busy: None,
            next_remote: None,
            failed_reads: 0,
            file_offer: None,
            secret_sent: false,
            secret_received: None,
            sent_count: 0,
            received_count: 0,
            last_event: "Ready".into(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_options(&mut self, options: Options) {
        self.options = options;
        if !options.clipboard_direction.receives() {
            self.incoming.clear();
        }
    }

    fn shares(&self, mime: &str) -> bool {
        self.enabled
            && match mime {
                MIME_TEXT_PLAIN | MIME_SECRET => self.options.clipboard_text,
                MIME_IMAGE_PNG => self.options.clipboard_images,
                MIME_FILES => self.options.clipboard_files,
                _ => false,
            }
    }

    /// Whether content of type `mime` copied on this PC goes to the other PC.
    pub fn sends(&self, mime: &str) -> bool {
        self.options.clipboard_direction.sends() && self.shares(mime)
    }

    /// Whether content of type `mime` copied on the other PC comes here.
    pub fn receives(&self, mime: &str) -> bool {
        self.options.clipboard_direction.receives() && self.shares(mime)
    }

    pub fn sent_count(&self) -> u64 {
        self.sent_count
    }

    pub fn received_count(&self) -> u64 {
        self.received_count
    }

    pub fn last_event(&self) -> &str {
        &self.last_event
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.incoming.clear();
            self.last_event = "Paused".into();
        } else {
            self.last_event = "Ready".into();
        }
    }

    /// Shows `event` as the last clipboard activity.
    pub fn note_event(&mut self, event: String) {
        self.last_event = event;
    }

    /// Files copied on this PC that should be offered to the other PC as `offer_id`.
    pub fn take_file_offer(&mut self) -> Option<(u64, Vec<PathBuf>)> {
        self.file_offer.take()
    }

    /// Checks for local clipboard modifications and chunks changed payloads into `Bulk` messages.
    pub fn poll_local_changes(
        &mut self,
        provider: &dyn ClipboardProvider,
    ) -> Result<Vec<ControlMessage>, String> {
        let mut messages = self.go_on(provider, Duration::ZERO)?;
        if self.busy.is_some() {
            return Ok(messages);
        }
        let seq = provider.sequence_number();
        if !self.enabled || !self.options.clipboard_direction.sends() {
            self.last_sequence_num = seq;
            return Ok(messages);
        }
        if seq != 0 && seq == self.last_sequence_num {
            return Ok(messages);
        }
        self.last_sequence_num = seq;
        self.busy = Some(Busy::Reading(provider.start_read()));
        messages.extend(self.go_on(provider, PATIENCE)?);
        Ok(messages)
    }

    /// Takes the answers of the clipboard that are there within `patience`, and does what waited
    /// for them.
    fn go_on(
        &mut self,
        provider: &dyn ClipboardProvider,
        patience: Duration,
    ) -> Result<Vec<ControlMessage>, String> {
        const STOPPED: &str = "Win32 clipboard worker stopped";
        let mut messages = Vec::new();
        match self.busy.take() {
            Some(Busy::Reading(read)) => match read.recv_timeout(patience) {
                Ok(Ok(read)) => {
                    self.failed_reads = 0;
                    // Older than what waits, which the other PC has already.
                    if self.next_remote.as_ref().is_some_and(|p| !p.clears()) {
                        self.secret_sent = false;
                    } else {
                        messages = self.send_local(read);
                    }
                }
                Ok(Err(err)) => {
                    self.failed_reads += 1;
                    if self.failed_reads < READ_TRIES {
                        self.last_sequence_num = 0;
                    } else {
                        self.failed_reads = 0;
                    }
                    return Err(err);
                }
                Err(flume::RecvTimeoutError::Timeout) => self.busy = Some(Busy::Reading(read)),
                Err(flume::RecvTimeoutError::Disconnected) => return Err(STOPPED.into()),
            },
            Some(Busy::Writing {
                done,
                secret,
                event,
            }) => match done.recv_timeout(patience) {
                Ok(seq) => {
                    self.last_sequence_num = seq?;
                    self.secret_received = secret.then_some(self.last_sequence_num);
                    self.received_count = self.received_count.saturating_add(1);
                    self.last_event = event;
                }
                Err(flume::RecvTimeoutError::Timeout) => {
                    self.busy = Some(Busy::Writing {
                        done,
                        secret,
                        event,
                    });
                }
                Err(flume::RecvTimeoutError::Disconnected) => return Err(STOPPED.into()),
            },
            None => {}
        }
        if self.busy.is_none()
            && let Some(payload) = self.next_remote.take()
        {
            self.apply_remote(payload, provider);
            messages.extend(self.go_on(provider, PATIENCE)?);
        }
        Ok(messages)
    }

    /// Turns what was copied here into messages for the other PC.
    fn send_local(&mut self, mut read: Option<ClipboardPayload>) -> Vec<ControlMessage> {
        // The password manager took its secret back, so the other PC has to forget it too.
        let gone = match &read {
            None => true,
            Some(ClipboardPayload::Text(text)) => text.is_empty(),
            Some(_) => false,
        };
        if std::mem::take(&mut self.secret_sent) && gone {
            read = Some(ClipboardPayload::Secret(String::new()));
        }
        let Some(payload) = read else {
            return Vec::new();
        };
        if !self.sends(payload.mime()) {
            return Vec::new();
        }
        let hash = payload.content_hash();

        // Copying the same files again must list them again, they may have changed since. Their
        // paths never come from the peer, so they can't echo.
        let new_file_copy =
            self.last_sequence_num != 0 && matches!(payload, ClipboardPayload::Files(_));
        // Loop suppression: never re-broadcast content just applied from a peer or unchanged hash.
        if new_file_copy {
            // Falls through to a new offer.
        } else if self.last_applied_remote_hash == Some(hash)
            || self.last_seen_local_hash == Some(hash)
        {
            self.last_seen_local_hash = Some(hash);
            return Vec::new();
        }

        let wire = payload.encode_wire();
        if wire.len() > MAX_CLIPBOARD_BYTES {
            return Vec::new();
        }

        self.last_seen_local_hash = Some(hash);
        self.last_applied_remote_hash = None;
        self.secret_sent = matches!(&payload, ClipboardPayload::Secret(t) if !t.is_empty());
        self.sent_count = self.sent_count.saturating_add(1);
        self.last_event = match &payload {
            ClipboardPayload::Text(t) => format!("Sent {} chars", t.chars().count()),
            ClipboardPayload::Secret(t) if t.is_empty() => "Password cleared".into(),
            ClipboardPayload::Secret(_) => "Sent a password".into(),
            ClipboardPayload::Png(b) => format!("Sent PNG ({} KB)", b.len().div_ceil(1024)),
            ClipboardPayload::Files(paths) => format!("Sent {} copied items", paths.len()),
            ClipboardPayload::RemoteFiles(m) => format!("Sent {} files", m.file_count()),
        };

        let offer_id = self.next_offer_id;
        self.next_offer_id = self.next_offer_id.wrapping_add(1).max(1);
        if let ClipboardPayload::Files(paths) = payload {
            self.file_offer = Some((offer_id, paths));
            return Vec::new();
        }
        crate::clipboard_files::offer_messages(offer_id, payload.mime(), &wire)
    }

    /// Keeps the newest thing copied on the other PC until the clipboard is free.
    fn queue_remote(&mut self, payload: ClipboardPayload) {
        match &self.next_remote {
            Some(ClipboardPayload::Secret(_)) if payload.clears() => self.next_remote = None,
            // A password that was cleared before this was copied.
            Some(_) if payload.clears() => {}
            _ => self.next_remote = Some(payload),
        }
    }

    /// Starts putting `payload` of the other PC on the clipboard, if it belongs there.
    fn apply_remote(&mut self, payload: ClipboardPayload, provider: &dyn ClipboardProvider) {
        if !self.receives(payload.mime()) {
            return;
        }
        let hash = payload.content_hash();
        let secret_received = self.secret_received.take();
        let clears = payload.clears();
        // Something copied here in the meantime stays.
        if clears && secret_received != Some(provider.sequence_number()) {
            return;
        }
        if self.last_seen_local_hash == Some(hash) {
            return;
        }

        // Invariant: record both hashes BEFORE writing clipboard so any immediate
        // polling cycle never echoes the remote update back to peers.
        self.last_applied_remote_hash = Some(hash);
        self.last_seen_local_hash = Some(hash);
        self.busy = Some(Busy::Writing {
            secret: matches!(payload, ClipboardPayload::Secret(_)) && !clears,
            event: match &payload {
                ClipboardPayload::Text(t) => format!("Received {} chars", t.chars().count()),
                ClipboardPayload::Secret(_) if clears => "Password cleared".into(),
                ClipboardPayload::Secret(_) => "Received a password".into(),
                ClipboardPayload::Png(b) => format!("Received PNG ({} KB)", b.len().div_ceil(1024)),
                ClipboardPayload::Files(paths) => format!("Received {} copied items", paths.len()),
                ClipboardPayload::RemoteFiles(m) => {
                    format!("Received {} files to paste", m.file_count())
                }
            },
            done: provider.start_write(payload),
        });
    }

    /// Reassembles incoming `ClipboardOffer` / `ClipboardChunk` frames and applies finished
    /// payloads onto `provider`. Returns `Ok(true)` when the local clipboard was updated. When
    /// the clipboard is busy that happens later, in [`Self::poll_local_changes`].
    pub fn handle_remote_message(
        &mut self,
        msg: &ControlMessage,
        provider: &dyn ClipboardProvider,
    ) -> Result<bool, String> {
        match msg {
            ControlMessage::ClipboardOffer {
                offer_id,
                mime,
                total_len,
            } => {
                let total = *total_len as usize;
                if total > MAX_CLIPBOARD_BYTES {
                    return Err(format!(
                        "remote clipboard offer {offer_id} exceeds 8 MiB cap ({total} bytes)"
                    ));
                }
                if mime != MIME_TEXT_PLAIN
                    && mime != MIME_SECRET
                    && mime != MIME_IMAGE_PNG
                    && mime != MIME_FILES
                {
                    return Err(format!("unsupported remote clipboard MIME: {mime}"));
                }
                if !self.receives(mime) {
                    return Ok(false);
                }
                self.incoming.insert(
                    *offer_id,
                    IncomingOffer {
                        mime: mime.clone(),
                        total_len: total,
                        buffer: vec![0u8; total],
                        received: 0,
                    },
                );
                Ok(false)
            }
            ControlMessage::ClipboardChunk {
                offer_id,
                offset,
                data,
            } => {
                let Some(offer) = self.incoming.get_mut(offer_id) else {
                    return Ok(false);
                };
                let start = *offset as usize;
                let end = start
                    .checked_add(data.len())
                    .ok_or_else(|| "clipboard chunk offset overflow".to_string())?;
                if end > offer.total_len {
                    self.incoming.remove(offer_id);
                    return Err("remote clipboard chunk out of bounds".into());
                }
                offer.buffer[start..end].copy_from_slice(data);
                offer.received = offer.received.saturating_add(data.len());
                if offer.received < offer.total_len {
                    return Ok(false);
                }

                let finished = self
                    .incoming
                    .remove(offer_id)
                    .expect("offer verified present");
                let payload = ClipboardPayload::decode_wire(&finished.mime, &finished.buffer)?;
                if self.busy.is_some() {
                    self.queue_remote(payload);
                    return Ok(false);
                }
                let received = self.received_count;
                self.apply_remote(payload, provider);
                self.go_on(provider, PATIENCE)?;
                Ok(self.received_count != received)
            }
            _ => Ok(false),
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_backend {
    use super::{
        Answer, ClipboardPayload, ClipboardProvider, MAX_CLIPBOARD_BYTES, answer, decode_png_rgba,
        encode_rgba_png,
    };
    use crate::file_link::FileLink;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};
    use windows::Win32::Foundation::{
        GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{BI_BITFIELDS, BI_RGB, BITMAPINFOHEADER};
    use windows::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
        GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        HWND_MESSAGE, MSG, PostMessageW, PostThreadMessageW, RegisterClassW, TranslateMessage,
        WINDOW_EX_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WM_QUIT, WNDCLASSW, WS_OVERLAPPED,
    };
    use windows::core::{PCWSTR, w};

    const CF_DIB_FMT: u32 = 8;
    const CF_UNICODETEXT_FMT: u32 = 13;
    const CF_HDROP_FMT: u32 = 15;
    const OPEN_RETRY_COUNT: usize = 10;
    const WM_APP_CLIP_CMD: u32 = WM_APP + 1;

    static CLIP_EVENT_SEQ: AtomicU64 = AtomicU64::new(0);

    /// What password managers put next to a password. The first counts when it is there, the
    /// others when they hold a zero.
    const KEEP_OUT: PCWSTR = w!("ExcludeClipboardContentFromMonitorProcessing");
    const NOT_IN: [PCWSTR; 2] = [
        w!("CanIncludeInClipboardHistory"),
        w!("CanUploadToCloudClipboard"),
    ];

    /// Call it with the clipboard open.
    fn is_secret() -> bool {
        // SAFETY: Registers names, and reads from the open clipboard.
        unsafe {
            IsClipboardFormatAvailable(RegisterClipboardFormatW(KEEP_OUT)).is_ok()
                || NOT_IN.iter().any(|name| {
                    read_clipboard_hglobal_bytes(RegisterClipboardFormatW(*name), 64)
                        .is_some_and(|data| data.len() >= 4 && data[..4] == [0; 4])
                })
        }
    }

    fn mark_as_secret() -> Result<(), String> {
        for name in [KEEP_OUT, NOT_IN[0], NOT_IN[1]] {
            // SAFETY: Registers a name.
            let format = unsafe { RegisterClipboardFormatW(name) };
            write_clipboard_global(format, &[0; 4])?;
        }
        Ok(())
    }

    fn write_text(text: &str) -> Result<(), String> {
        let units = text.encode_utf16().chain(Some(0));
        let bytes: Vec<u8> = units.flat_map(u16::to_le_bytes).collect();
        write_clipboard_global(CF_UNICODETEXT_FMT, &bytes)
    }

    enum ClipCmd {
        Read(flume::Sender<Result<Option<ClipboardPayload>, String>>),
        Write(ClipboardPayload, flume::Sender<Result<u64, String>>),
    }

    /// Windows native clipboard backend backed by a dedicated `HWND_MESSAGE` owner thread so
    /// `OpenClipboard(Some(hwnd))` / `EmptyClipboard` / `SetClipboardData` and `CF_DIB`+`PNG`
    /// replication work reliably across all applications.
    pub struct WindowsClipboardProvider {
        cmd_tx: flume::Sender<ClipCmd>,
        hwnd_raw: Arc<AtomicIsize>,
        thread_id: Arc<AtomicU32>,
        /// Present when files copied on the other PC can be pasted here.
        file_paste: Option<Arc<FileLink>>,
    }

    impl WindowsClipboardProvider {
        /// Like [`Self::new`], and pastes files copied on the other PC by pulling them
        /// through `link`.
        pub fn with_file_paste(link: Arc<FileLink>) -> Self {
            let mut provider = Self::new();
            provider.file_paste = Some(link);
            provider
        }

        pub fn new() -> Self {
            let (cmd_tx, cmd_rx) = flume::unbounded();
            let (init_tx, init_rx) = flume::bounded::<()>(1);
            let hwnd_raw = Arc::new(AtomicIsize::new(0));
            let thread_id = Arc::new(AtomicU32::new(0));
            let hwnd_clone = Arc::clone(&hwnd_raw);
            let tid_clone = Arc::clone(&thread_id);

            let worker = std::thread::Builder::new()
                .name("yestkvm-win32-clipboard".into())
                .spawn(move || {
                    run_clipboard_thread(cmd_rx, hwnd_clone, tid_clone, init_tx);
                });

            if worker.is_ok() {
                let _ = init_rx.recv();
            }

            Self {
                cmd_tx,
                hwnd_raw,
                thread_id,
                file_paste: None,
            }
        }

        fn ask(&self, cmd: ClipCmd) -> Result<(), String> {
            let raw = self.hwnd_raw.load(Ordering::Acquire);
            if raw == 0 {
                return Err("Win32 clipboard owner window unavailable".into());
            }
            self.cmd_tx.send(cmd).map_err(|_| STOPPED.to_string())?;
            // SAFETY: Wakes the dedicated owner thread's blocking `GetMessageW` loop.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut core::ffi::c_void)),
                    WM_APP_CLIP_CMD,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            Ok(())
        }
    }

    impl Default for WindowsClipboardProvider {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Drop for WindowsClipboardProvider {
        fn drop(&mut self) {
            let tid = self.thread_id.swap(0, Ordering::AcqRel);
            if tid != 0 {
                // Not waited for: it may be asking an app that hangs for what was copied.
                // SAFETY: Signals blocking `GetMessageW` loop on clipboard owner thread to exit.
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    struct ClipboardGuard;

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: Paired exclusively with a successful `OpenClipboard`.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    fn open_clipboard_with_retry(owner: HWND) -> Result<ClipboardGuard, String> {
        for attempt in 0..OPEN_RETRY_COUNT {
            // SAFETY: Opens desktop clipboard owned by `owner` for short read/write transaction.
            if unsafe { OpenClipboard(Some(owner)) }.is_ok() {
                return Ok(ClipboardGuard);
            }
            if attempt + 1 < OPEN_RETRY_COUNT {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        Err("OpenClipboard failed after retries".into())
    }

    fn run_clipboard_thread(
        cmd_rx: flume::Receiver<ClipCmd>,
        hwnd_out: Arc<AtomicIsize>,
        tid_out: Arc<AtomicU32>,
        init_tx: flume::Sender<()>,
    ) {
        let Ok(hmod) = (unsafe { GetModuleHandleW(PCWSTR::null()) }) else {
            let _ = init_tx.send(());
            return;
        };
        let hinstance = HINSTANCE(hmod.0);
        let class_name = w!("yestkvm_clipboard_owner");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(clipboard_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        // SAFETY: Valid static class definition on dedicated clipboard thread.
        unsafe { RegisterClassW(&wc) };

        // SAFETY: Creates dedicated `HWND_MESSAGE` owner window for Win32 clipboard transactions.
        let Ok(hwnd) = (unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!("yestkvm-clipboard"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinstance),
                None,
            )
        }) else {
            let _ = init_tx.send(());
            return;
        };

        struct WindowCleanup(HWND);
        impl Drop for WindowCleanup {
            fn drop(&mut self) {
                // SAFETY: Unregisters listener and destroys owner `HWND` on thread exit.
                unsafe {
                    let _ = RemoveClipboardFormatListener(self.0);
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let _cleanup = WindowCleanup(hwnd);
        // SAFETY: Registers `hwnd` for `WM_CLIPBOARDUPDATE` notifications.
        let _ = unsafe { AddClipboardFormatListener(hwnd) };
        let png_fmt = unsafe { RegisterClipboardFormatW(w!("PNG")) };

        hwnd_out.store(hwnd.0 as isize, Ordering::Release);
        tid_out.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
        let _ = init_tx.send(());

        let mut msg = MSG::default();
        loop {
            // SAFETY: Blocking `GetMessageW` on dedicated clipboard owner thread.
            let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if status.0 <= 0 {
                break;
            }
            if msg.message == WM_APP_CLIP_CMD {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        ClipCmd::Read(reply) => {
                            let _ = reply.send(read_clipboard_on_owner(hwnd, png_fmt));
                        }
                        ClipCmd::Write(payload, reply) => {
                            let _ = reply.send(
                                write_clipboard_on_owner(hwnd, png_fmt, &payload)
                                    .map(|()| clipboard_sequence()),
                            );
                        }
                    }
                }
                continue;
            }
            // SAFETY: Standard Win32 message dispatch.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        hwnd_out.store(0, Ordering::Release);
        tid_out.store(0, Ordering::Release);
    }

    unsafe extern "system" fn clipboard_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_CLIPBOARDUPDATE {
            CLIP_EVENT_SEQ.fetch_add(1, Ordering::AcqRel);
            return LRESULT(0);
        }
        // SAFETY: Default handling for non-clipboard window messages.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn read_dib_as_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
        let header_size = std::mem::size_of::<BITMAPINFOHEADER>();
        if bytes.len() < header_size {
            return Err("CF_DIB buffer smaller than BITMAPINFOHEADER".into());
        }
        // SAFETY: Alignment-safe unaligned copy of BITMAPINFOHEADER from clipboard bytes.
        let hdr: BITMAPINFOHEADER =
            unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<BITMAPINFOHEADER>()) };

        let width_i32 = hdr.biWidth;
        let height_i32 = hdr.biHeight;
        if width_i32 <= 0 || height_i32 == 0 {
            return Err("invalid CF_DIB dimensions".into());
        }
        let width = width_i32 as u32;
        let top_down = height_i32 < 0;
        let height = height_i32.unsigned_abs();
        if width > 4096 || height > 4096 {
            return Err("CF_DIB dimensions exceed 4096px safety bound".into());
        }

        let bpp = u32::from(hdr.biBitCount);
        if bpp != 24 && bpp != 32 {
            return Err(format!("unsupported CF_DIB bit depth: {bpp}"));
        }

        let bi_size = hdr.biSize as usize;
        if bi_size < header_size || bytes.len() < bi_size {
            return Err("invalid CF_DIB biSize".into());
        }
        let mask_offset = if hdr.biCompression == BI_BITFIELDS.0 && bi_size == header_size {
            12usize
        } else {
            0usize
        };
        let pixel_offset = bi_size.saturating_add(mask_offset);
        let row_stride = (((width as usize) * (bpp as usize)).div_ceil(32)) * 4;
        let required = pixel_offset
            .checked_add(
                row_stride
                    .checked_mul(height as usize)
                    .ok_or("DIB overflow")?,
            )
            .ok_or("DIB byte range overflow")?;
        if bytes.len() < required {
            return Err("truncated CF_DIB pixel data".into());
        }
        if hdr.biCompression != BI_RGB.0 && hdr.biCompression != BI_BITFIELDS.0 {
            return Err(format!(
                "unsupported CF_DIB compression {}",
                hdr.biCompression
            ));
        }

        let pixel_data = &bytes[pixel_offset..];
        let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
        for dst_y in 0..height as usize {
            let src_y = if top_down {
                dst_y
            } else {
                (height as usize) - 1 - dst_y
            };
            let src_row = &pixel_data[src_y * row_stride..];
            let dst_row = &mut rgba[dst_y * (width as usize) * 4..];
            for x in 0..width as usize {
                if bpp == 32 {
                    let s = x * 4;
                    let d = x * 4;
                    dst_row[d] = src_row[s + 2];
                    dst_row[d + 1] = src_row[s + 1];
                    dst_row[d + 2] = src_row[s];
                    dst_row[d + 3] = if src_row[s + 3] == 0 {
                        255
                    } else {
                        src_row[s + 3]
                    };
                } else {
                    let s = x * 3;
                    let d = x * 4;
                    dst_row[d] = src_row[s + 2];
                    dst_row[d + 1] = src_row[s + 1];
                    dst_row[d + 2] = src_row[s];
                    dst_row[d + 3] = 255;
                }
            }
        }
        encode_rgba_png(width, height, &rgba)
    }

    fn build_dib_from_png(png_bytes: &[u8]) -> Result<Vec<u8>, String> {
        let (width, height, rgba) = decode_png_rgba(png_bytes)?;
        let header_size = std::mem::size_of::<BITMAPINFOHEADER>();
        let pixel_bytes = (width as usize) * (height as usize) * 4;
        let mut out = vec![0u8; header_size + pixel_bytes];

        let hdr = BITMAPINFOHEADER {
            biSize: header_size as u32,
            biWidth: width as i32,
            // Bottom-up positive height maximizes compatibility across legacy Win32 apps.
            biHeight: height as i32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: pixel_bytes as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        // SAFETY: `out` is sized for `BITMAPINFOHEADER` + `pixel_bytes`.
        unsafe {
            std::ptr::write_unaligned(out.as_mut_ptr().cast::<BITMAPINFOHEADER>(), hdr);
        }

        let pixels = &mut out[header_size..];
        let row_bytes = (width as usize) * 4;
        for dst_y in 0..height as usize {
            let src_y = (height as usize) - 1 - dst_y;
            let src_row = &rgba[src_y * row_bytes..(src_y + 1) * row_bytes];
            let dst_row = &mut pixels[dst_y * row_bytes..(dst_y + 1) * row_bytes];
            for (src_px, dst_px) in src_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                dst_px[0] = src_px[2];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[0];
                dst_px[3] = src_px[3];
            }
        }
        Ok(out)
    }

    fn write_clipboard_global(format: u32, bytes: &[u8]) -> Result<(), String> {
        // SAFETY: Allocates movable global block sized to `bytes.len()`.
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }
            .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
        let locked = unsafe { GlobalLock(hglobal) };
        if locked.is_null() {
            // SAFETY: Allocation has not been transferred to OS yet, so freeing on error is required.
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return Err("GlobalLock failed".into());
        }
        // SAFETY: `locked` points to `bytes.len()` writable bytes from `GlobalAlloc`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), locked.cast::<u8>(), bytes.len());
            // Invariant: ALWAYS unlock `GlobalUnlock` BEFORE calling `SetClipboardData`.
            let _ = GlobalUnlock(hglobal);
        }

        // SAFETY: Ownership transfers to Windows if `SetClipboardData` succeeds.
        match unsafe { SetClipboardData(format, Some(HANDLE(hglobal.0))) } {
            Ok(_) => Ok(()),
            Err(e) => {
                // SAFETY: SetClipboardData failed, so caller retains ownership and must free.
                unsafe {
                    let _ = GlobalFree(Some(hglobal));
                }
                Err(format!("SetClipboardData failed: {e}"))
            }
        }
    }

    fn read_clipboard_hglobal_bytes(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
        let handle = unsafe { GetClipboardData(format) }.ok()?;
        let hglobal = HGLOBAL(handle.0);
        let size = unsafe { GlobalSize(hglobal) };
        if size == 0 || size > max_bytes {
            return None;
        }
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` spans `size` bytes while locked.
        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size) }.to_vec();
        unsafe {
            let _ = GlobalUnlock(hglobal);
        }
        Some(bytes)
    }

    fn read_files_on_owner(owner: HWND) -> Result<Vec<PathBuf>, String> {
        let _guard = open_clipboard_with_retry(owner)?;
        let Ok(handle) = (unsafe { GetClipboardData(CF_HDROP_FMT) }) else {
            return Ok(Vec::new());
        };
        let hdrop = HDROP(handle.0);
        // SAFETY: `hdrop` is the clipboard's CF_HDROP handle, valid while the clipboard is open.
        let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = unsafe { DragQueryFileW(hdrop, i, None) } as usize;
            let mut buf = vec![0u16; len + 1];
            let got = unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) } as usize;
            if got > 0 {
                paths.push(PathBuf::from(std::ffi::OsString::from_wide(
                    &buf[..got.min(len)],
                )));
            }
        }
        Ok(paths)
    }

    fn read_clipboard_on_owner(
        owner: HWND,
        png_fmt: u32,
    ) -> Result<Option<ClipboardPayload>, String> {
        if unsafe { IsClipboardFormatAvailable(CF_HDROP_FMT) }.is_ok() {
            let paths = read_files_on_owner(owner)?;
            if !paths.is_empty() {
                return Ok(Some(ClipboardPayload::Files(paths)));
            }
        }
        let has_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT_FMT) }.is_ok();
        let has_png =
            !has_text && png_fmt != 0 && unsafe { IsClipboardFormatAvailable(png_fmt) }.is_ok();
        let has_dib =
            !has_text && !has_png && unsafe { IsClipboardFormatAvailable(CF_DIB_FMT) }.is_ok();
        if !has_text && !has_png && !has_dib {
            return Ok(None);
        }

        let _guard = open_clipboard_with_retry(owner)?;
        if has_text {
            let Ok(handle) = (unsafe { GetClipboardData(CF_UNICODETEXT_FMT) }) else {
                return Ok(None);
            };
            let hglobal = HGLOBAL(handle.0);
            let size = unsafe { GlobalSize(hglobal) }.min(MAX_CLIPBOARD_BYTES * 2);
            let ptr = unsafe { GlobalLock(hglobal) };
            if ptr.is_null() || size < 2 {
                if !ptr.is_null() {
                    unsafe {
                        let _ = GlobalUnlock(hglobal);
                    }
                }
                return Ok(None);
            }
            // SAFETY: `ptr` spans at least `size / 2` valid UTF-16 code units while locked.
            let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), size / 2) };
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let text = String::from_utf16_lossy(&slice[..end]);
            unsafe {
                let _ = GlobalUnlock(hglobal);
            }
            if text.len() > MAX_CLIPBOARD_BYTES {
                return Ok(None);
            }
            return Ok(Some(if is_secret() {
                ClipboardPayload::Secret(text)
            } else {
                ClipboardPayload::Text(text)
            }));
        }

        if has_png
            && let Some(png_bytes) = read_clipboard_hglobal_bytes(png_fmt, MAX_CLIPBOARD_BYTES)
            && decode_png_rgba(&png_bytes).is_ok()
        {
            return Ok(Some(ClipboardPayload::Png(png_bytes)));
        }

        if let Some(dib_bytes) = read_clipboard_hglobal_bytes(CF_DIB_FMT, MAX_CLIPBOARD_BYTES * 4) {
            let png = read_dib_as_png(&dib_bytes)?;
            return Ok(Some(ClipboardPayload::Png(png)));
        }

        Ok(None)
    }

    fn write_clipboard_on_owner(
        owner: HWND,
        png_fmt: u32,
        payload: &ClipboardPayload,
    ) -> Result<(), String> {
        // Before the clipboard is opened, so a broken picture leaves it as it is.
        let dib = match payload {
            ClipboardPayload::Png(png_bytes) => Some(build_dib_from_png(png_bytes)?),
            _ => None,
        };
        let _guard = open_clipboard_with_retry(owner)?;
        // SAFETY: Clears previous clipboard contents while open on owned HWND.
        unsafe { EmptyClipboard() }.map_err(|e| format!("EmptyClipboard failed: {e}"))?;

        match payload {
            ClipboardPayload::Text(text) => write_text(text),
            ClipboardPayload::Secret(text) if text.is_empty() => Ok(()),
            ClipboardPayload::Secret(text) => {
                // First, so the text is never there without them.
                mark_as_secret()?;
                write_text(text)
            }
            ClipboardPayload::Png(png_bytes) => {
                write_clipboard_global(CF_DIB_FMT, &dib.unwrap_or_default())?;
                if png_fmt != 0 {
                    let _ = write_clipboard_global(png_fmt, png_bytes);
                }
                Ok(())
            }
            ClipboardPayload::Files(_) | ClipboardPayload::RemoteFiles(_) => {
                Err("files are not written through the Win32 clipboard".into())
            }
        }
    }

    fn clipboard_sequence() -> u64 {
        // SAFETY: Thread-safe read of global clipboard change counter.
        let os_seq = u64::from(unsafe { GetClipboardSequenceNumber() });
        if os_seq != 0 {
            os_seq
        } else {
            CLIP_EVENT_SEQ.load(Ordering::Acquire)
        }
    }

    const STOPPED: &str = "Win32 clipboard worker stopped";

    impl ClipboardProvider for WindowsClipboardProvider {
        fn sequence_number(&self) -> u64 {
            clipboard_sequence()
        }

        fn read(&self) -> Result<Option<ClipboardPayload>, String> {
            self.start_read().recv().map_err(|_| STOPPED.to_string())?
        }

        fn write(&self, payload: &ClipboardPayload) -> Result<(), String> {
            self.start_write(payload.clone())
                .recv()
                .map_err(|_| STOPPED.to_string())?
                .map(|_| ())
        }

        fn start_read(&self) -> Answer<Option<ClipboardPayload>> {
            let (tx, rx) = flume::bounded(1);
            match self.ask(ClipCmd::Read(tx)) {
                Ok(()) => rx,
                Err(err) => answer(Err(err)),
            }
        }

        fn start_write(&self, payload: ClipboardPayload) -> Answer<u64> {
            if let ClipboardPayload::RemoteFiles(manifest) = payload {
                return answer(match &self.file_paste {
                    Some(link) => link
                        .put_on_clipboard(manifest)
                        .map(|()| clipboard_sequence()),
                    None => Err("pasting files from the other PC is not available".into()),
                });
            }
            let (tx, rx) = flume::bounded(1);
            match self.ask(ClipCmd::Write(payload, tx)) {
                Ok(()) => rx,
                Err(err) => answer(Err(err)),
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use windows_backend::WindowsClipboardProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_core::ClipboardDirection;

    /// Copies `payload` on the PC of `from` and hands it to the other one.
    fn pass_on(
        payload: Option<ClipboardPayload>,
        from: (&mut ClipboardSyncEngine, &MockClipboardProvider),
        to: (&mut ClipboardSyncEngine, &MockClipboardProvider),
    ) {
        from.1.set_local(payload);
        for msg in from.0.poll_local_changes(from.1).unwrap() {
            to.0.handle_remote_message(&msg, to.1).unwrap();
        }
    }

    #[test]
    fn a_password_stays_marked_and_is_taken_back() {
        let secret = |s: &str| Some(ClipboardPayload::Secret(s.into()));
        let (mut a, mut b) = (
            ClipboardSyncEngine::default(),
            ClipboardSyncEngine::default(),
        );
        let (on_a, on_b) = (
            MockClipboardProvider::new(None),
            MockClipboardProvider::new(None),
        );
        for cleared in [None, Some(ClipboardPayload::Text(String::new()))] {
            pass_on(secret("hunter2"), (&mut a, &on_a), (&mut b, &on_b));
            assert_eq!(on_b.snapshot(), secret("hunter2"));
            assert!(!b.last_event().contains('7'), "not even its length shows");
            assert!(b.poll_local_changes(&on_b).unwrap().is_empty(), "no echo");
            pass_on(cleared, (&mut a, &on_a), (&mut b, &on_b));
            assert_eq!(on_b.snapshot(), secret(""));
            assert!(b.poll_local_changes(&on_b).unwrap().is_empty(), "no echo");
        }

        // Something copied on the other PC since then is not lost.
        pass_on(secret("hunter3"), (&mut a, &on_a), (&mut b, &on_b));
        let newer = Some(ClipboardPayload::Text("mine".into()));
        on_b.set_local(newer.clone());
        pass_on(None, (&mut a, &on_a), (&mut b, &on_b));
        assert_eq!(on_b.snapshot(), newer);

        // Clearing the clipboard after normal text changes nothing on the other PC.
        let text = Some(ClipboardPayload::Text("hello".into()));
        pass_on(text.clone(), (&mut a, &on_a), (&mut b, &on_b));
        pass_on(None, (&mut a, &on_a), (&mut b, &on_b));
        assert_eq!(on_b.snapshot(), text);
        assert!(!format!("{:?}", secret("hunter2")).contains("hunter2"));
    }

    /// A clipboard that answers when the test lets it.
    #[derive(Default)]
    struct SlowClipboard {
        now: MockClipboardProvider,
        reads: Mutex<Vec<Asked<Option<ClipboardPayload>>>>,
        writes: Mutex<Vec<(ClipboardPayload, Asked<u64>)>>,
    }

    type Asked<T> = flume::Sender<Result<T, String>>;

    impl SlowClipboard {
        fn finish_read(&self) {
            let read = self.reads.lock().unwrap().remove(0);
            read.send(self.now.read()).unwrap();
        }

        fn finish_write(&self) {
            let (payload, done) = self.writes.lock().unwrap().remove(0);
            self.now.write(&payload).unwrap();
            done.send(Ok(self.now.sequence_number())).unwrap();
        }
    }

    impl ClipboardProvider for SlowClipboard {
        fn sequence_number(&self) -> u64 {
            self.now.sequence_number()
        }
        fn read(&self) -> Result<Option<ClipboardPayload>, String> {
            panic!("waits for the clipboard")
        }
        fn write(&self, _: &ClipboardPayload) -> Result<(), String> {
            panic!("waits for the clipboard")
        }
        fn start_read(&self) -> Answer<Option<ClipboardPayload>> {
            let (tx, rx) = flume::bounded(1);
            self.reads.lock().unwrap().push(tx);
            rx
        }
        fn start_write(&self, payload: ClipboardPayload) -> Answer<u64> {
            let (tx, rx) = flume::bounded(1);
            self.writes.lock().unwrap().push((payload, tx));
            rx
        }
    }

    fn text(s: &str) -> ClipboardPayload {
        ClipboardPayload::Text(s.into())
    }

    /// The messages that `payload` copied on the other PC arrives as.
    fn from_the_other_pc(payload: &ClipboardPayload, id: u64) -> Vec<ControlMessage> {
        crate::clipboard_files::offer_messages(id, payload.mime(), &payload.encode_wire())
    }

    #[test]
    fn an_app_slow_to_hand_over_a_copy_holds_up_nothing() {
        let clipboard = SlowClipboard::default();
        let mut engine = ClipboardSyncEngine::default();
        clipboard.now.set_local(Some(text("from a slow app")));
        let start = std::time::Instant::now();
        for _ in 0..5 {
            assert!(engine.poll_local_changes(&clipboard).unwrap().is_empty());
        }
        assert!(start.elapsed() < Duration::from_millis(100));
        assert_eq!(clipboard.reads.lock().unwrap().len(), 1, "asked once");
        clipboard.finish_read();
        let sent = engine.poll_local_changes(&clipboard).unwrap();
        assert_eq!(sent, from_the_other_pc(&text("from a slow app"), 1));

        // Copied on the other PC while the app here still thinks: the newer one stays on both.
        clipboard.now.set_local(Some(text("older")));
        assert!(engine.poll_local_changes(&clipboard).unwrap().is_empty());
        for msg in from_the_other_pc(&text("newer"), 1) {
            assert!(!engine.handle_remote_message(&msg, &clipboard).unwrap());
        }
        clipboard.finish_read();
        assert!(engine.poll_local_changes(&clipboard).unwrap().is_empty());
        clipboard.finish_write();
        assert!(engine.poll_local_changes(&clipboard).unwrap().is_empty());
        assert_eq!(clipboard.now.snapshot(), Some(text("newer")));
        assert_eq!(engine.received_count(), 1);
        assert!(clipboard.reads.lock().unwrap().is_empty(), "no echo");

        // Copied here right after that: it is not taken for the text of the other PC.
        clipboard.now.set_local(Some(text("mine")));
        assert!(engine.poll_local_changes(&clipboard).unwrap().is_empty());
        clipboard.finish_read();
        assert_eq!(engine.poll_local_changes(&clipboard).unwrap().len(), 2);
    }

    #[test]
    fn a_password_is_taken_back_also_when_the_clipboard_is_slow() {
        let secret = |s: &str| ClipboardPayload::Secret(s.into());
        let clipboard = SlowClipboard::default();
        let mut engine = ClipboardSyncEngine::default();
        let arrive = |engine: &mut ClipboardSyncEngine, payload: &ClipboardPayload, id| {
            for msg in from_the_other_pc(payload, id) {
                engine.handle_remote_message(&msg, &clipboard).unwrap();
            }
        };
        // Cleared while it is still being put there.
        arrive(&mut engine, &secret("hunter2"), 1);
        arrive(&mut engine, &secret(""), 2);
        clipboard.finish_write();
        assert_eq!(clipboard.now.snapshot(), Some(secret("hunter2")));
        assert!(engine.poll_local_changes(&clipboard).unwrap().is_empty());
        clipboard.finish_write();
        assert!(engine.poll_local_changes(&clipboard).unwrap().is_empty());
        assert_eq!(clipboard.now.snapshot(), Some(secret("")));

        // Cleared before it got there at all.
        arrive(&mut engine, &text("first"), 3);
        arrive(&mut engine, &secret("hunter3"), 4);
        arrive(&mut engine, &secret(""), 5);
        clipboard.finish_write();
        assert!(engine.poll_local_changes(&clipboard).unwrap().is_empty());
        assert_eq!(clipboard.now.snapshot(), Some(text("first")));
        assert!(clipboard.writes.lock().unwrap().is_empty());
    }

    #[test]
    fn a_copy_that_could_not_be_read_is_tried_again() {
        let clipboard = SlowClipboard::default();
        let mut engine = ClipboardSyncEngine::default();
        clipboard.now.set_local(Some(text("wanted")));
        assert!(engine.poll_local_changes(&clipboard).unwrap().is_empty());
        let read = clipboard.reads.lock().unwrap().remove(0);
        read.send(Err("another app has the clipboard".into()))
            .unwrap();
        assert!(engine.poll_local_changes(&clipboard).is_err());
        assert!(engine.poll_local_changes(&clipboard).unwrap().is_empty());
        clipboard.finish_read();
        assert_eq!(engine.poll_local_changes(&clipboard).unwrap().len(), 2);

        // Not forever.
        clipboard.now.set_local(Some(text("broken")));
        let mut tries = 0;
        while engine.poll_local_changes(&clipboard).is_ok() && tries < 100 {
            let mut reads = clipboard.reads.lock().unwrap();
            if reads.is_empty() {
                break;
            }
            reads.remove(0).send(Err("cannot be read".into())).unwrap();
            drop(reads);
            assert!(engine.poll_local_changes(&clipboard).is_err());
            tries += 1;
        }
        assert_eq!(tries, READ_TRIES);
    }

    /// Uses the real clipboard of this PC.
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "replaces what is on the clipboard"]
    fn windows_keeps_the_mark_of_a_password() {
        let clipboard = WindowsClipboardProvider::new();
        let before = clipboard.read().unwrap();
        for payload in [
            ClipboardPayload::Secret("hunter2".into()),
            ClipboardPayload::Text("hello".into()),
        ] {
            clipboard.write(&payload).unwrap();
            assert!(clipboard.read().unwrap() == Some(payload));
        }
        let secret = ClipboardPayload::Secret(String::new());
        clipboard.write(&secret).unwrap();
        assert!(clipboard.read().unwrap().is_none());
        if let Some(before @ (ClipboardPayload::Text(_) | ClipboardPayload::Png(_))) = before {
            clipboard.write(&before).unwrap();
        }
    }

    #[test]
    fn clipboard_text_sync_suppresses_echo_loops() {
        let local_provider = MockClipboardProvider::new(None);
        let remote_provider = MockClipboardProvider::new(None);
        let mut sender = ClipboardSyncEngine::default();
        let mut receiver = ClipboardSyncEngine::default();

        local_provider.set_local(Some(ClipboardPayload::Text("hello from local pc".into())));
        let outbound = sender
            .poll_local_changes(&local_provider)
            .expect("poll succeeds");
        assert_eq!(outbound.len(), 2);

        // Immediate second poll with unchanged sequence emits nothing.
        assert!(
            sender
                .poll_local_changes(&local_provider)
                .expect("second poll")
                .is_empty()
        );

        let mut applied = false;
        for msg in &outbound {
            if receiver
                .handle_remote_message(msg, &remote_provider)
                .expect("apply chunk")
            {
                applied = true;
            }
        }
        assert!(applied);
        assert_eq!(
            remote_provider.snapshot(),
            Some(ClipboardPayload::Text("hello from local pc".into()))
        );

        // Receiver polling immediately after applying remote clipboard MUST NOT echo it back.
        let echo = receiver
            .poll_local_changes(&remote_provider)
            .expect("post-apply poll");
        assert!(echo.is_empty());
    }

    #[test]
    fn clipboard_png_chunks_large_payload_at_16kib_and_roundtrips() {
        // High-entropy RGBA pixels exceed 16 KiB even after PNG compression, testing chunked Bulk transfer.
        let width = 160u32;
        let height = 160u32;
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        let mut state: u32 = 0x9E37_79B9;
        for byte in &mut rgba {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = (state >> 24) as u8;
        }
        let png_bytes = encode_rgba_png(width, height, &rgba).expect("encode png");
        assert!(png_bytes.len() > CLIPBOARD_CHUNK_SIZE);

        let local = MockClipboardProvider::new(Some(ClipboardPayload::Png(png_bytes.clone())));
        let remote = MockClipboardProvider::new(None);
        let mut sender = ClipboardSyncEngine::default();
        let mut receiver = ClipboardSyncEngine::default();

        let frames = sender.poll_local_changes(&local).expect("poll png");
        assert!(frames.len() >= 3);
        let mut applied = false;
        for frame in &frames {
            if receiver
                .handle_remote_message(frame, &remote)
                .expect("apply png chunk")
            {
                applied = true;
            }
        }
        assert!(applied);
        let Some(ClipboardPayload::Png(received_png)) = remote.snapshot() else {
            panic!("expected PNG payload");
        };
        let (dw, dh, decoded_rgba) = decode_png_rgba(&received_png).expect("decode roundtrip");
        assert_eq!((dw, dh), (width, height));
        assert_eq!(decoded_rgba, rgba);
    }

    #[test]
    fn copying_the_same_files_again_offers_them_again() {
        let files = ClipboardPayload::Files(vec![PathBuf::from("a.txt")]);
        let provider = MockClipboardProvider::new(Some(files.clone()));
        let mut engine = ClipboardSyncEngine::default();
        assert!(engine.poll_local_changes(&provider).unwrap().is_empty());
        let (first, paths) = engine.take_file_offer().expect("offer");
        assert_eq!(paths, [PathBuf::from("a.txt")]);
        engine.poll_local_changes(&provider).unwrap();
        assert!(engine.take_file_offer().is_none(), "nothing was copied");
        provider.set_local(Some(files));
        engine.poll_local_changes(&provider).unwrap();
        let (second, _) = engine.take_file_offer().expect("second offer");
        assert_ne!(first, second);
    }

    #[test]
    fn direction_and_type_filters_apply_on_both_pcs() {
        let copied =
            |text: &str| MockClipboardProvider::new(Some(ClipboardPayload::Text(text.to_string())));
        let with = |direction, text| Options {
            clipboard_direction: direction,
            clipboard_text: text,
            ..Options::default()
        };
        let offers = |options| {
            let mut engine = ClipboardSyncEngine::new(true);
            engine.set_options(options);
            engine.poll_local_changes(&copied("hello")).unwrap()
        };
        let sent = offers(with(ClipboardDirection::Send, true));
        assert_eq!(sent.len(), 2);
        assert!(offers(with(ClipboardDirection::Receive, true)).is_empty());
        assert!(offers(with(ClipboardDirection::Both, false)).is_empty());

        let arrives = |options| {
            let here = copied("mine");
            let mut engine = ClipboardSyncEngine::new(true);
            engine.set_options(options);
            for msg in &sent {
                engine.handle_remote_message(msg, &here).unwrap();
            }
            here.snapshot() == Some(ClipboardPayload::Text("hello".into()))
        };
        assert!(arrives(with(ClipboardDirection::Receive, true)));
        assert!(!arrives(with(ClipboardDirection::Send, true)));
        assert!(!arrives(with(ClipboardDirection::Both, false)));
    }

    #[test]
    fn clipboard_rejects_oversized_remote_offer() {
        let provider = MockClipboardProvider::new(None);
        let mut engine = ClipboardSyncEngine::default();
        let err = engine
            .handle_remote_message(
                &ControlMessage::ClipboardOffer {
                    offer_id: 77,
                    mime: MIME_TEXT_PLAIN.into(),
                    total_len: (MAX_CLIPBOARD_BYTES as u32) + 1,
                },
                &provider,
            )
            .expect_err("oversized offer must fail");
        assert!(err.contains("8 MiB"));
    }
}
