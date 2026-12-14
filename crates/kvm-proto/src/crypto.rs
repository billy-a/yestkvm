use crate::messages::{FastDatagram, NOISE_PATTERN_PAIRING, ReplayGuard};
use crate::transport::TransportError;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{AeadInOut, KeyInit};
use kvm_core::PeerId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Wire length of an authenticated ChaCha20-Poly1305 UDP fast datagram:
/// `[seq: 8B BE][encrypted FastDatagram: 16B][Poly1305 tag: 16B]`.
pub const ENCRYPTED_DATAGRAM_LEN: usize = 8 + FastDatagram::WIRE_LEN + 16;

/// Maximum plaintext chunk encoded into a single Noise TCP frame (`65535 - 16 tag - 1 flag`).
const MAX_NOISE_CHUNK_PLAINTEXT: usize = 60_000;

/// Maximum reassembled control message size (`16 MiB`) to prevent unbounded memory allocation.
const MAX_CONTROL_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Persistent X25519 static identity keypair for Noise handshakes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StaticKeypair {
    pub private: [u8; 32],
    pub public: [u8; 32],
}

impl StaticKeypair {
    /// Generates a fresh Curve25519 keypair via `snow`'s default crypto resolver.
    pub fn generate() -> Result<Self, TransportError> {
        let params = NOISE_PATTERN_PAIRING
            .parse()
            .map_err(|e| TransportError::Encryption(format!("invalid Noise params: {e}")))?;
        let kp = snow::Builder::new(params)
            .generate_keypair()
            .map_err(|e| TransportError::Encryption(format!("keypair generation failed: {e}")))?;
        let private: [u8; 32] = kp
            .private
            .try_into()
            .map_err(|_| TransportError::Encryption("unexpected private key length".into()))?;
        let public: [u8; 32] = kp
            .public
            .try_into()
            .map_err(|_| TransportError::Encryption("unexpected public key length".into()))?;
        Ok(Self { private, public })
    }

    pub const fn peer_id(&self) -> PeerId {
        PeerId::from_bytes(self.public)
    }
}

/// Generates 32 cryptographically secure random bytes.
pub fn random_bytes_32() -> Result<[u8; 32], TransportError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|e| TransportError::Encryption(format!("CSPRNG failure: {e}")))?;
    Ok(bytes)
}

/// Authenticated directional AEAD cipher (`ChaCha20-Poly1305`) for fast UDP datagrams.
pub struct UdpCipher {
    cipher: ChaCha20Poly1305,
}

impl UdpCipher {
    pub fn from_key(key: &[u8; 32]) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new(key.into()),
        }
    }

    /// Derives independent directional `(tx, rx)` UDP ciphers from BOTH the Noise handshake
    /// hash and a high-entropy `udp_secret` sent inside the encrypted Noise TCP channel.
    pub fn derive_directional_pair(
        handshake_hash: &[u8],
        udp_secret: &[u8; 32],
        is_initiator: bool,
    ) -> (Self, Self) {
        let i2r = derive_subkey(b"yestkvm-udp-i2r-v1", handshake_hash, udp_secret);
        let r2i = derive_subkey(b"yestkvm-udp-r2i-v1", handshake_hash, udp_secret);
        if is_initiator {
            (Self::from_key(&i2r), Self::from_key(&r2i))
        } else {
            (Self::from_key(&r2i), Self::from_key(&i2r))
        }
    }

    /// Encrypts `datagram` into a 40-byte authenticated packet on the stack (zero heap allocation).
    pub fn encrypt(
        &self,
        datagram: FastDatagram,
    ) -> Result<[u8; ENCRYPTED_DATAGRAM_LEN], TransportError> {
        let seq_bytes = datagram.seq.to_be_bytes();
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[4..12].copy_from_slice(&seq_bytes);

        let mut payload = datagram.encode();
        let tag = self
            .cipher
            .encrypt_inout_detached((&nonce_bytes).into(), &seq_bytes, (&mut payload[..]).into())
            .map_err(|_| TransportError::Encryption("UDP AEAD encryption failed".into()))?;

        let mut out = [0u8; ENCRYPTED_DATAGRAM_LEN];
        out[0..8].copy_from_slice(&seq_bytes);
        out[8..8 + FastDatagram::WIRE_LEN].copy_from_slice(&payload);
        out[8 + FastDatagram::WIRE_LEN..].copy_from_slice(&tag);
        Ok(out)
    }

    /// Authenticates and decodes a UDP packet on the stack, returning `Ok(None)` if stale/out-of-order.
    ///
    /// Security invariant: `replay` is checked prior to decryption to skip stale packets cheaply
    /// and is committed ONLY AFTER Poly1305 tag verification succeeds.
    pub fn decrypt_verified(
        &self,
        packet: &[u8],
        replay: &mut ReplayGuard,
    ) -> Result<Option<FastDatagram>, TransportError> {
        if packet.len() != ENCRYPTED_DATAGRAM_LEN {
            return Err(TransportError::Encryption(format!(
                "invalid encrypted datagram length: {}",
                packet.len()
            )));
        }

        let seq_bytes: [u8; 8] = packet[0..8].try_into().expect("length checked");
        let header_seq = u64::from_be_bytes(seq_bytes);
        if !replay.would_accept(header_seq) {
            return Ok(None);
        }

        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[4..12].copy_from_slice(&seq_bytes);

        let mut payload: [u8; FastDatagram::WIRE_LEN] = packet[8..8 + FastDatagram::WIRE_LEN]
            .try_into()
            .expect("length checked");
        let tag_bytes: [u8; 16] = packet[8 + FastDatagram::WIRE_LEN..]
            .try_into()
            .expect("length checked");
        self.cipher
            .decrypt_inout_detached(
                (&nonce_bytes).into(),
                &seq_bytes,
                (&mut payload[..]).into(),
                (&tag_bytes).into(),
            )
            .map_err(|_| TransportError::Encryption("UDP AEAD authentication failed".into()))?;

        let dgram = FastDatagram::decode(&payload)?;
        if dgram.seq != header_seq {
            return Err(TransportError::Encryption(
                "UDP sequence header mismatch".into(),
            ));
        }

        replay.commit(header_seq);
        Ok(Some(dgram))
    }
}

fn derive_subkey(domain: &[u8], handshake_hash: &[u8], udp_secret: &[u8; 32]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(handshake_hash);
    hasher.update(udp_secret);
    hasher.finalize().into()
}

/// Writes an unencrypted Noise handshake message framed by a 2-byte big-endian length.
pub async fn write_handshake_frame<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    msg: &[u8],
) -> Result<(), TransportError> {
    let len = u16::try_from(msg.len())
        .map_err(|_| TransportError::Encryption("handshake frame exceeds u16".into()))?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(msg).await?;
    Ok(())
}

/// Reads an unencrypted Noise handshake message framed by a 2-byte big-endian length.
pub async fn read_handshake_frame<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>, TransportError> {
    let mut len_buf = [0u8; 2];
    reader.read_exact(&mut len_buf).await?;
    let len = u16::from_be_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(buf)
}

/// Encrypts and writes an arbitrarily sized payload over Noise transport mode via chunked frames.
///
/// The `snow::TransportState` mutex is locked solely for in-memory encryption (never across `.await`).
pub async fn write_encrypted_payload<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    transport: &Mutex<snow::TransportState>,
    payload: &[u8],
) -> Result<(), TransportError> {
    let mut plain_buf = Vec::with_capacity(payload.len().min(MAX_NOISE_CHUNK_PLAINTEXT) + 1);
    let mut wire_buf = Vec::with_capacity(2 + payload.len().min(MAX_NOISE_CHUNK_PLAINTEXT) + 64);
    write_encrypted_payload_with_bufs(writer, transport, payload, &mut plain_buf, &mut wire_buf)
        .await
}

/// Encrypts and writes an arbitrarily sized payload using caller-provided scratch buffers,
/// coalescing each length prefix and ciphertext into a single `write_all` call so TCP Delayed
/// ACK never stalls a 2-byte header from its frame body.
pub async fn write_encrypted_payload_with_bufs<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    transport: &Mutex<snow::TransportState>,
    payload: &[u8],
    plain_buf: &mut Vec<u8>,
    wire_buf: &mut Vec<u8>,
) -> Result<(), TransportError> {
    let total_chunks = payload.len().div_ceil(MAX_NOISE_CHUNK_PLAINTEXT).max(1);

    for idx in 0..total_chunks {
        let start = idx * MAX_NOISE_CHUNK_PLAINTEXT;
        let end = (start + MAX_NOISE_CHUNK_PLAINTEXT).min(payload.len());
        let is_final = u8::from(idx + 1 == total_chunks);

        plain_buf.clear();
        plain_buf.push(is_final);
        plain_buf.extend_from_slice(&payload[start..end]);

        wire_buf.resize(2 + plain_buf.len() + 32, 0);
        let enc_len = {
            let mut guard = transport
                .lock()
                .map_err(|_| TransportError::Encryption("Noise transport lock poisoned".into()))?;
            guard
                .write_message(plain_buf, &mut wire_buf[2..])
                .map_err(|e| TransportError::Encryption(format!("Noise encrypt failed: {e}")))?
        };
        let frame_len = u16::try_from(enc_len)
            .map_err(|_| TransportError::Encryption("encrypted frame exceeds u16".into()))?;
        wire_buf[..2].copy_from_slice(&frame_len.to_be_bytes());
        writer.write_all(&wire_buf[..2 + enc_len]).await?;
    }
    Ok(())
}

/// Reads and decrypts a complete chunked Noise transport payload.
pub async fn read_encrypted_payload<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    transport: &Mutex<snow::TransportState>,
) -> Result<Vec<u8>, TransportError> {
    let mut plain_buf = vec![0u8; 65_536];
    let mut cipher_buf = Vec::with_capacity(4096);
    read_encrypted_payload_with_bufs(reader, transport, &mut plain_buf, &mut cipher_buf).await
}

/// Reads and decrypts a complete chunked Noise transport payload using caller-provided scratch
/// buffers to avoid per-message heap allocations on the control path.
pub async fn read_encrypted_payload_with_bufs<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    transport: &Mutex<snow::TransportState>,
    plain_buf: &mut Vec<u8>,
    cipher_buf: &mut Vec<u8>,
) -> Result<Vec<u8>, TransportError> {
    if plain_buf.len() < 65_536 {
        plain_buf.resize(65_536, 0);
    }
    let mut out = Vec::new();

    loop {
        let mut len_buf = [0u8; 2];
        reader.read_exact(&mut len_buf).await?;
        let frame_len = u16::from_be_bytes(len_buf) as usize;
        if frame_len == 0 {
            return Err(TransportError::Encryption(
                "received empty encrypted frame".into(),
            ));
        }

        cipher_buf.resize(frame_len, 0);
        reader.read_exact(&mut cipher_buf[..frame_len]).await?;

        let dec_len = {
            let mut guard = transport
                .lock()
                .map_err(|_| TransportError::Encryption("Noise transport lock poisoned".into()))?;
            guard
                .read_message(&cipher_buf[..frame_len], plain_buf)
                .map_err(|e| TransportError::Encryption(format!("Noise decrypt failed: {e}")))?
        };

        if dec_len == 0 {
            return Err(TransportError::Encryption(
                "missing frame continuation byte".into(),
            ));
        }

        let is_final = plain_buf[0] == 1;
        let chunk = &plain_buf[1..dec_len];
        if out.len() + chunk.len() > MAX_CONTROL_PAYLOAD_BYTES {
            return Err(TransportError::Encryption(
                "control payload exceeded 16 MiB limit".into(),
            ));
        }
        out.extend_from_slice(chunk);

        if is_final {
            break;
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::AsyncWrite;

    struct WriteCountingSink<W> {
        inner: W,
        write_calls: usize,
    }

    impl<W: AsyncWrite + Unpin> AsyncWrite for WriteCountingSink<W> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.write_calls += 1;
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    fn make_transport_pair() -> (Mutex<snow::TransportState>, Mutex<snow::TransportState>) {
        let params: snow::params::NoiseParams = NOISE_PATTERN_PAIRING.parse().unwrap();
        let kp_i = snow::Builder::new(params.clone())
            .generate_keypair()
            .unwrap();
        let kp_r = snow::Builder::new(params.clone())
            .generate_keypair()
            .unwrap();
        let mut hs_i = snow::Builder::new(params.clone())
            .local_private_key(&kp_i.private)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut hs_r = snow::Builder::new(params)
            .local_private_key(&kp_r.private)
            .unwrap()
            .build_responder()
            .unwrap();

        let mut buf = vec![0u8; 4096];
        let mut out = vec![0u8; 4096];
        let n = hs_i.write_message(&[], &mut buf).unwrap();
        hs_r.read_message(&buf[..n], &mut out).unwrap();
        let n = hs_r.write_message(&[], &mut buf).unwrap();
        hs_i.read_message(&buf[..n], &mut out).unwrap();
        let n = hs_i.write_message(&[], &mut buf).unwrap();
        hs_r.read_message(&buf[..n], &mut out).unwrap();

        (
            Mutex::new(hs_i.into_transport_mode().unwrap()),
            Mutex::new(hs_r.into_transport_mode().unwrap()),
        )
    }

    #[tokio::test]
    async fn single_chunk_coalesces_header_and_ciphertext_into_one_write() {
        let (tx_state, rx_state) = make_transport_pair();
        let (client, mut server) = tokio::io::duplex(8192);
        let mut sink = WriteCountingSink {
            inner: client,
            write_calls: 0,
        };

        let payload = b"ping-pong-coalesced-frame";
        write_encrypted_payload(&mut sink, &tx_state, payload)
            .await
            .unwrap();
        assert_eq!(sink.write_calls, 1);
        drop(sink);

        let recovered = read_encrypted_payload(&mut server, &rx_state)
            .await
            .unwrap();
        assert_eq!(recovered, payload);
    }

    #[tokio::test]
    async fn multi_chunk_roundtrip_with_reusable_buffers() {
        let (tx_state, rx_state) = make_transport_pair();
        let (mut client, mut server) = tokio::io::duplex(256 * 1024);

        let payload = vec![0xA5u8; MAX_NOISE_CHUNK_PLAINTEXT * 2 + 512];
        let expected = payload.clone();
        let writer_task = tokio::spawn(async move {
            let mut plain = Vec::new();
            let mut wire = Vec::new();
            write_encrypted_payload_with_bufs(
                &mut client,
                &tx_state,
                &payload,
                &mut plain,
                &mut wire,
            )
            .await
            .unwrap();
        });

        let mut r_plain = Vec::new();
        let mut r_cipher = Vec::new();
        let recovered =
            read_encrypted_payload_with_bufs(&mut server, &rx_state, &mut r_plain, &mut r_cipher)
                .await
                .unwrap();
        writer_task.await.unwrap();
        assert_eq!(recovered, expected);
    }
}
