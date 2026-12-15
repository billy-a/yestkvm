use crate::EncodedVideoFrame;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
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
        let ciphertext = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &frame.payload,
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
        Ok(EncodedVideoFrame {
            seq: env.seq,
            pts_us: env.pts_us,
            width: env.width,
            height: env.height,
            flags: env.flags,
            codec: env.codec,
            payload: plaintext,
        })
    }
}

/// Writes one encrypted length-prefixed [`EncodedVideoFrame`] over `stream`.
pub async fn write_encrypted_video_frame(
    stream: &mut (impl AsyncWriteExt + Unpin),
    cipher: &VideoFrameCipher,
    frame: &EncodedVideoFrame,
) -> Result<(), StreamTransportError> {
    let encoded = cipher.encrypt_frame(frame)?;
    if encoded.len() > MAX_VIDEO_FRAME_BYTES {
        return Err(StreamTransportError::FrameTooLarge(encoded.len()));
    }
    let len_bytes = (encoded.len() as u32).to_be_bytes();
    stream.write_all(&len_bytes).await?;
    stream.write_all(&encoded).await?;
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

/// Bounded depth-1 latest-frame slot so congested links drop stale frames cleanly rather than
/// buffering seconds of video lag. When an intermediate P-frame is dropped, callers trigger IDR.
pub struct LatestFrameSlot {
    queue: Mutex<VecDeque<EncodedVideoFrame>>,
    notify: Notify,
    closed: AtomicBool,
}

impl LatestFrameSlot {
    pub fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::with_capacity(2)),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
        }
    }

    /// Pushes `frame`, evicting an unconsumed older frame if present (`true` if a frame was dropped).
    pub fn push(&self, frame: EncodedVideoFrame) -> bool {
        let mut dropped = false;
        if let Ok(mut guard) = self.queue.lock() {
            if !guard.is_empty() {
                guard.clear();
                dropped = true;
            }
            guard.push_back(frame);
        }
        self.notify.notify_one();
        dropped
    }

    /// Closes the slot cleanly, waking any awaiting async sender.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Waits for the next latest frame (`None` once closed and empty).
    pub async fn pop_async(&self) -> Option<EncodedVideoFrame> {
        loop {
            if let Ok(mut guard) = self.queue.lock()
                && let Some(frame) = guard.pop_front()
            {
                return Some(frame);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            self.notify.notified().await;
        }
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
        };
        let wire = cipher.encrypt_frame(&frame).unwrap();
        let dec = cipher.decrypt_frame(&wire).unwrap();
        assert_eq!(dec, frame);

        let wrong = VideoFrameCipher::new(&key, 100, 1);
        assert!(wrong.decrypt_frame(&wire).is_err());
    }

    #[tokio::test]
    async fn latest_frame_slot_drops_stale_frame_without_blocking() {
        let slot = LatestFrameSlot::new();
        let f1 = EncodedVideoFrame {
            seq: 1,
            pts_us: 10,
            width: 640,
            height: 360,
            flags: FRAME_FLAG_KEYFRAME,
            codec: StreamCodec::H264AnnexB,
            payload: vec![1, 2],
        };
        let f2 = EncodedVideoFrame {
            seq: 2,
            ..f1.clone()
        };
        assert!(!slot.push(f1));
        assert!(slot.push(f2));
        let popped = slot.pop_async().await.unwrap();
        assert_eq!(popped.seq, 2);
    }
}
