use crate::EncodedVideoFrame;
use crate::rate::LinkUse;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;

/// Wire protocol version byte matching `kvm_proto::PROTOCOL_VERSION`.
pub const VIDEO_PROTOCOL_VERSION: u8 = 1;

/// Handshake mode byte identifying a dedicated video-stream socket on `listen_port`.
pub const HANDSHAKE_MODE_VIDEO_STREAM: u8 = 3;

/// Fixed 42-byte preamble: `[version(1), mode(1), stream_id(8 BE), auth_token(32)]`.
pub const VIDEO_PREAMBLE_LEN: usize = 42;

/// Maximum permitted encrypted frame payload (`4 MiB`).
pub const MAX_VIDEO_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum StreamTransportError {
    #[error("video socket I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("video frame serialization error: {0}")]
    Serialization(String),
    #[error("video AEAD encryption/authentication error: {0}")]
    Crypto(String),
    #[error("video frame too large ({0} bytes)")]
    FrameTooLarge(usize),
}

/// Encodes `[version(1), mode(3), stream_id(8), auth_token(32)]` into a 42-byte header.
pub fn encode_video_preamble(stream_id: u64, auth_token: &[u8; 32]) -> [u8; VIDEO_PREAMBLE_LEN] {
    let mut out = [0u8; VIDEO_PREAMBLE_LEN];
    out[0] = VIDEO_PROTOCOL_VERSION;
    out[1] = HANDSHAKE_MODE_VIDEO_STREAM;
    out[2..10].copy_from_slice(&stream_id.to_be_bytes());
    out[10..42].copy_from_slice(auth_token);
    out
}

/// Decodes a 42-byte video preamble when version & mode match.
pub fn decode_video_preamble(buf: &[u8; VIDEO_PREAMBLE_LEN]) -> Option<(u64, [u8; 32])> {
    if buf[0] != VIDEO_PROTOCOL_VERSION || buf[1] != HANDSHAKE_MODE_VIDEO_STREAM {
        return None;
    }
    let stream_id = u64::from_be_bytes(buf[2..10].try_into().ok()?);
    let mut token = [0u8; 32];
    token.copy_from_slice(&buf[10..42]);
    Some((stream_id, token))
}

/// Best-effort low-latency TCP socket tuning for video frames.
pub fn tune_video_tcp_stream(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
}

/// Limits how much video Windows may queue for the network.
pub fn limit_send_buffer(stream: &TcpStream, bytes: u32) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{SO_SNDBUF, SOCKET, SOL_SOCKET, setsockopt};
        let size = (bytes as i32).to_ne_bytes();
        // SAFETY: Sets an integer option of an open socket.
        unsafe {
            setsockopt(
                SOCKET(stream.as_raw_socket() as usize),
                SOL_SOCKET,
                SO_SNDBUF,
                Some(&size),
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (stream, bytes);
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct FrameWireEnvelope {
    stream_id: u64,
    seq: u64,
    pts_us: u64,
    width: u32,
    height: u32,
    flags: u8,
    codec: crate::StreamCodec,
    ciphertext: Vec<u8>,
}

/// AEAD cipher encrypting encoded video frames with sequence-based nonces and authenticated headers.
pub struct VideoFrameCipher {
    stream_id: u64,
    cipher: ChaCha20Poly1305,
    direction_byte: u8,
}

impl VideoFrameCipher {
    pub fn new(stream_key: &[u8; 32], stream_id: u64, direction_byte: u8) -> Self {
        let key = Key::from(*stream_key);
        Self {
            stream_id,
            cipher: ChaCha20Poly1305::new(&key),
            direction_byte,
        }
    }

    fn nonce(&self, seq: u64) -> [u8; 12] {
        let mut out = [0u8; 12];
        out[0] = self.direction_byte;
        out[4..12].copy_from_slice(&seq.to_be_bytes());
        out
    }

    fn aad(stream_id: u64, frame: &EncodedVideoFrame) -> [u8; 34] {
        let mut aad = [0u8; 34];
        aad[0..8].copy_from_slice(&stream_id.to_be_bytes());
        aad[8..16].copy_from_slice(&frame.seq.to_be_bytes());
        aad[16..24].copy_from_slice(&frame.pts_us.to_be_bytes());
        aad[24..28].copy_from_slice(&frame.width.to_be_bytes());
        aad[28..32].copy_from_slice(&frame.height.to_be_bytes());
        aad[32] = frame.flags;
        aad[33] = frame.codec.as_tag();
        aad
    }

    pub fn encrypt_frame(
        &self,
        frame: &EncodedVideoFrame,
    ) -> Result<Vec<u8>, StreamTransportError> {
        let nonce_bytes = self.nonce(frame.seq);
        let nonce = Nonce::from(nonce_bytes);
        let aad = Self::aad(self.stream_id, frame);
        let plain = postcard::to_stdvec(&(&frame.changed, &frame.payload))
            .map_err(|e| StreamTransportError::Serialization(e.to_string()))?;
        let ciphertext = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &plain,
                    aad: &aad,
                },
            )
            .map_err(|_| StreamTransportError::Crypto("frame encryption failed".into()))?;
        let env = FrameWireEnvelope {
            stream_id: self.stream_id,
            seq: frame.seq,
            pts_us: frame.pts_us,
            width: frame.width,
            height: frame.height,
            flags: frame.flags,
            codec: frame.codec,
            ciphertext,
        };
        postcard::to_stdvec(&env).map_err(|e| StreamTransportError::Serialization(e.to_string()))
    }

    pub fn decrypt_frame(&self, wire: &[u8]) -> Result<EncodedVideoFrame, StreamTransportError> {
        let env: FrameWireEnvelope = postcard::from_bytes(wire)
            .map_err(|e| StreamTransportError::Serialization(e.to_string()))?;
        if env.stream_id != self.stream_id {
            return Err(StreamTransportError::Crypto("mismatched stream_id".into()));
        }
        let header_only = EncodedVideoFrame {
            seq: env.seq,
            pts_us: env.pts_us,
            width: env.width,
            height: env.height,
            flags: env.flags,
            codec: env.codec,
            payload: Vec::new(),
            changed: Vec::new(),
        };
        let nonce_bytes = self.nonce(env.seq);
        let nonce = Nonce::from(nonce_bytes);
        let aad = Self::aad(self.stream_id, &header_only);
        let plaintext = self
            .cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &env.ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| StreamTransportError::Crypto("frame authentication failed".into()))?;
        let (changed, payload): (Vec<crate::refine::TileStamp>, Vec<u8>) =
            postcard::from_bytes(&plaintext)
                .map_err(|e| StreamTransportError::Serialization(e.to_string()))?;
        Ok(EncodedVideoFrame {
            seq: env.seq,
            pts_us: env.pts_us,
            width: env.width,
            height: env.height,
            flags: env.flags,
            codec: env.codec,
            payload,
            changed,
        })
    }
}

/// Writes one encrypted length-prefixed [`EncodedVideoFrame`] over `stream`.
pub async fn write_encrypted_video_frame(
    stream: &mut (impl AsyncWriteExt + Unpin),
    cipher: &VideoFrameCipher,
    frame: &EncodedVideoFrame,
) -> Result<(), StreamTransportError> {
    stream.write_all(&wire_frame(cipher, frame)?).await?;
    Ok(())
}

fn wire_frame(
    cipher: &VideoFrameCipher,
    frame: &EncodedVideoFrame,
) -> Result<Vec<u8>, StreamTransportError> {
    let encoded = cipher.encrypt_frame(frame)?;
    if encoded.len() > MAX_VIDEO_FRAME_BYTES {
        return Err(StreamTransportError::FrameTooLarge(encoded.len()));
    }
    let mut wire = Vec::with_capacity(4 + encoded.len());
    wire.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
    wire.extend_from_slice(&encoded);
    Ok(wire)
}

/// Like [`write_encrypted_video_frame`], and tells `slot` how the network takes it.
pub(crate) async fn write_from_slot(
    stream: &mut (impl AsyncWriteExt + Unpin),
    cipher: &VideoFrameCipher,
    frame: &EncodedVideoFrame,
    slot: &LatestFrameSlot,
) -> Result<(), StreamTransportError> {
    let wire = wire_frame(cipher, frame)?;
    let mut pieces = wire.chunks(16 * 1024).peekable();
    while let Some(piece) = pieces.next() {
        stream.write_all(piece).await?;
        slot.written(piece.len(), pieces.peek().is_none());
    }
    Ok(())
}

/// Reads and authenticates one [`EncodedVideoFrame`] from `stream` (`Ok(None)` on clean EOF).
pub async fn read_encrypted_video_frame(
    stream: &mut (impl AsyncReadExt + Unpin),
    cipher: &VideoFrameCipher,
) -> Result<Option<EncodedVideoFrame>, StreamTransportError> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_VIDEO_FRAME_BYTES {
        return Err(StreamTransportError::FrameTooLarge(len));
    }
    let mut wire = vec![0u8; len];
    stream.read_exact(&mut wire).await?;
    cipher.decrypt_frame(&wire).map(Some)
}

/// Frames an encoder may hand over at once. Hardware ones work on more than one at a time.
const MOST_WAITING: usize = 4;

#[derive(Default)]
struct Queue {
    video: VecDeque<EncodedVideoFrame>,
    /// One lossless frame, sent only when no video frame is waiting.
    lossless: Option<EncodedVideoFrame>,
    /// Since when the sender waits for the network to take something.
    writing: Option<Instant>,
    /// What it takes is a lossless frame.
    writing_lossless: bool,
    used: LinkUse,
}

/// Hands frames from the encoder to the sender. The encoder asks [`Self::ready`] before it encodes,
/// so on a slow network frames are left out before they are encoded. Later ones build on every
/// encoded frame, so leaving one of those out would take a whole new picture.
pub struct LatestFrameSlot {
    queue: Mutex<Queue>,
    notify: Notify,
    closed: AtomicBool,
}

impl LatestFrameSlot {
    pub fn new() -> Self {
        Self {
            queue: Mutex::new(Queue::default()),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
        }
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether all video before was handed to the network, so a frame encoded now leaves at once.
    /// During a lossless frame it leaves right after it, before the next one of those.
    pub fn ready(&self) -> bool {
        let queue = self.queue();
        queue.video.is_empty() && (queue.writing.is_none() || queue.writing_lossless)
    }

    /// Queues `frame`. When far too many wait, they are dropped and it returns `true`: the next
    /// frame has to be a whole picture. The tiles they changed move on to `frame`.
    pub fn push(&self, mut frame: EncodedVideoFrame) -> bool {
        let mut queue = self.queue();
        let dropped = queue.video.len() >= MOST_WAITING;
        if dropped {
            for old in queue.video.drain(..) {
                crate::refine::merge_stamps(&mut frame.changed, &old.changed);
            }
        }
        queue.video.push_back(frame);
        drop(queue);
        self.notify.notify_one();
        dropped
    }

    /// Queues a lossless frame unless one is still waiting, in which case it is handed back.
    pub fn push_lossless(&self, frame: EncodedVideoFrame) -> Result<(), EncodedVideoFrame> {
        let mut queue = self.queue();
        if queue.lossless.is_some() {
            return Err(frame);
        }
        queue.lossless = Some(frame);
        drop(queue);
        self.notify.notify_one();
        Ok(())
    }

    pub fn lossless_waiting(&self) -> bool {
        self.queue().lossless.is_some()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Closes the slot cleanly, waking any awaiting async sender.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Waits for the next frame (`None` once closed and empty). It counts as being written until
    /// [`Self::written`].
    pub async fn pop_async(&self) -> Option<EncodedVideoFrame> {
        loop {
            {
                let mut queue = self.queue();
                if let Some(frame) = queue.video.pop_front().or_else(|| queue.lossless.take()) {
                    queue.writing = Some(Instant::now());
                    queue.writing_lossless = frame.codec == crate::StreamCodec::LosslessTiles;
                    return Some(frame);
                }
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            self.notify.notified().await;
        }
    }

    /// The network took `bytes` of the frame. `done` with the last of them.
    pub fn written(&self, bytes: usize, done: bool) {
        let mut queue = self.queue();
        let now = Instant::now();
        queue.used.bytes += bytes as u64;
        if let Some(since) = queue.writing.replace(now) {
            queue.used.waited += now - since;
        }
        if done {
            queue.writing = None;
        }
    }

    /// What was sent since the last call, with the write that is still going on.
    pub fn take_use(&self) -> LinkUse {
        let mut queue = self.queue();
        let now = Instant::now();
        if let Some(since) = queue.writing {
            queue.used.waited += now - since;
            queue.writing = Some(now);
        }
        std::mem::take(&mut queue.used)
    }
}

impl Default for LatestFrameSlot {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FRAME_FLAG_KEYFRAME, StreamCodec};

    #[test]
    fn preamble_and_frame_cipher_roundtrip() {
        let key = [0xABu8; 32];
        let token = crate::derive_stream_auth_token(&key, 99);
        let pre = encode_video_preamble(99, &token);
        assert_eq!(decode_video_preamble(&pre), Some((99, token)));

        let cipher = VideoFrameCipher::new(&key, 99, 1);
        let frame = EncodedVideoFrame {
            seq: 7,
            pts_us: 123_456,
            width: 1280,
            height: 720,
            flags: FRAME_FLAG_KEYFRAME,
            codec: StreamCodec::H264AnnexB,
            payload: vec![0, 0, 0, 1, 0x67, 0x42],
            changed: vec![crate::refine::TileStamp {
                index: 3,
                generation: 9,
            }],
        };
        let wire = cipher.encrypt_frame(&frame).unwrap();
        let dec = cipher.decrypt_frame(&wire).unwrap();
        assert_eq!(dec, frame);

        let wrong = VideoFrameCipher::new(&key, 100, 1);
        assert!(wrong.decrypt_frame(&wire).is_err());
    }

    #[tokio::test]
    async fn frames_wait_for_the_network_and_only_a_heap_of_them_is_dropped() {
        let slot = LatestFrameSlot::new();
        assert!(slot.ready());
        let f1 = EncodedVideoFrame {
            seq: 1,
            pts_us: 10,
            width: 640,
            height: 360,
            flags: FRAME_FLAG_KEYFRAME,
            codec: StreamCodec::H264AnnexB,
            payload: vec![1, 2],
            changed: vec![crate::refine::TileStamp {
                index: 1,
                generation: 4,
            }],
        };
        let f2 = EncodedVideoFrame {
            seq: 2,
            changed: vec![crate::refine::TileStamp {
                index: 2,
                generation: 1,
            }],
            ..f1.clone()
        };
        // Both outputs of an encoder that works on two frames are sent.
        assert!(!slot.push(f1.clone()));
        assert!(!slot.push(f2.clone()));
        assert_eq!(slot.pop_async().await.unwrap().seq, 1);
        assert_eq!(slot.pop_async().await.unwrap().seq, 2);
        assert!(!slot.ready(), "the second one is still being written");
        slot.written(10, false);
        assert!(!slot.ready());
        slot.written(5, true);
        assert!(slot.ready());
        assert_eq!(slot.take_use().bytes, 15);

        // Exact tiles come one after the other, so video has to get in between.
        let mut tiles = f1.clone();
        tiles.codec = StreamCodec::LosslessTiles;
        slot.push_lossless(tiles.clone()).unwrap();
        slot.pop_async().await.unwrap();
        slot.push_lossless(tiles).unwrap();
        assert!(slot.ready());
        assert!(!slot.push(f2.clone()));
        assert!(!slot.ready());
        slot.written(10, true);
        assert_eq!(slot.pop_async().await.unwrap().codec, f2.codec);
        assert!(!slot.ready());
        slot.written(10, true);
        slot.pop_async().await.unwrap();
        slot.written(10, true);
        slot.take_use();
        assert_eq!(slot.take_use(), LinkUse::default());

        for _ in 0..MOST_WAITING {
            assert!(!slot.push(f1.clone()));
        }
        assert!(slot.push(f2));
        let popped = slot.pop_async().await.unwrap();
        assert_eq!(popped.seq, 2);
        assert_eq!(
            popped.changed.len(),
            2,
            "the dropped frames' tiles carry over"
        );
    }

    #[tokio::test]
    async fn video_goes_before_lossless_tiles() {
        let slot = LatestFrameSlot::new();
        let video = EncodedVideoFrame {
            seq: 1,
            pts_us: 10,
            width: 640,
            height: 360,
            flags: 0,
            codec: StreamCodec::H264AnnexB,
            payload: vec![1],
            changed: Vec::new(),
        };
        let tiles = EncodedVideoFrame {
            seq: 1 << 63,
            codec: StreamCodec::LosslessTiles,
            ..video.clone()
        };
        assert!(slot.push_lossless(tiles.clone()).is_ok());
        assert!(slot.push_lossless(tiles).is_err(), "one at a time");
        assert!(!slot.push(video));
        assert_eq!(
            slot.pop_async().await.unwrap().codec,
            StreamCodec::H264AnnexB
        );
        assert_eq!(
            slot.pop_async().await.unwrap().codec,
            StreamCodec::LosslessTiles
        );
        assert!(!slot.lossless_waiting());
    }
}
