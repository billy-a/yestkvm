use crate::crypto::{
    StaticKeypair, UdpCipher, random_bytes_32, read_encrypted_payload,
    read_encrypted_payload_with_bufs, read_handshake_frame, write_encrypted_payload,
    write_encrypted_payload_with_bufs, write_handshake_frame,
};
use crate::messages::{
    ControlMessage, ControlPriority, FastDatagram, HANDSHAKE_MODE_IK_PINNED,
    HANDSHAKE_MODE_VIDEO_STREAM, HANDSHAKE_MODE_XX_PAIRING, NOISE_PATTERN_PAIRING,
    NOISE_PATTERN_SESSION, PROTOCOL_VERSION, ProtoError, ReplayGuard,
};
use crate::pairing::{self, Decision, PairingPolicy};
use crate::transport::{TransportError, TransportSession};
use kvm_core::{LockFreeDeltaCoalescer, NetworkQuality, PeerId};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

/// Predicate checking whether an authenticated peer identity is already pinned.
pub type PinnedPeerPredicate = Arc<dyn Fn(&PeerId) -> bool + Send + Sync>;

/// Policy callback deciding whether to accept an authenticated peer after Noise key exchange.
#[derive(Clone)]
pub enum PeerAuthPolicy {
    /// Trust On First Use pairing: the user compares a 6-digit code.
    TofuPairing(PairingPolicy),
    /// Reconnects only if the remote static [`PeerId`] is already pinned.
    PinnedOnly(PinnedPeerPredicate),
}

impl PeerAuthPolicy {
    fn decide(&self, remote_pub: &[u8; 32], code: Option<pairing::PairingCode>) -> Decision {
        match self {
            Self::TofuPairing(f) => f(remote_pub, code),
            Self::PinnedOnly(f) if f(&PeerId::from_bytes(*remote_pub)) => Decision::Allow,
            Self::PinnedOnly(_) => Decision::Refuse("that PC is not paired with this one"),
        }
    }
}

/// Configuration for hybrid UDP+TCP session heartbeats and coalescing.
#[derive(Copy, Clone, Debug)]
pub struct HybridConfig {
    pub heartbeat_interval: Duration,
    pub watchdog_timeout: Duration,
    pub network_quality: NetworkQuality,
}

impl Default for HybridConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_millis(500),
            watchdog_timeout: Duration::from_millis(5000),
            network_quality: NetworkQuality::WifiGood,
        }
    }
}

/// Inbound events emitted by a [`HybridSession`] toward the daemon coordinator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionEvent {
    FastDelta(FastDatagram),
    Control(ControlMessage),
    Disconnected(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SessionSetup {
    udp_port: u16,
    udp_secret: Option<[u8; 32]>,
    display_name: String,
}

type PendingVideoStreams = HashMap<u64, ([u8; 32], oneshot::Sender<TcpStream>)>;

/// Rendezvous registry routing multiplexed `[PROTOCOL_VERSION, HANDSHAKE_MODE_VIDEO_STREAM]`
/// connections accepted on [`HybridListener`] to their awaiting stream tasks.
#[derive(Clone, Default)]
pub struct VideoStreamBroker {
    pending: Arc<Mutex<PendingVideoStreams>>,
}

impl VideoStreamBroker {
    pub fn register(
        &self,
        stream_id: u64,
        expected_token: [u8; 32],
    ) -> oneshot::Receiver<TcpStream> {
        let (tx, rx) = oneshot::channel();
        if let Ok(mut guard) = self.pending.lock() {
            guard.insert(stream_id, (expected_token, tx));
        }
        rx
    }

    pub fn cancel(&self, stream_id: u64) {
        if let Ok(mut guard) = self.pending.lock() {
            guard.remove(&stream_id);
        }
    }

    pub fn fulfill(&self, stream_id: u64, auth_token: &[u8; 32], stream: TcpStream) -> bool {
        let matched = {
            let Ok(mut guard) = self.pending.lock() else {
                return false;
            };
            let matches = guard.get(&stream_id).is_some_and(|(expected, _)| {
                let mut diff = 0u8;
                for (a, b) in expected.iter().zip(auth_token.iter()) {
                    diff |= a ^ b;
                }
                diff == 0
            });
            if matches {
                guard.remove(&stream_id)
            } else {
                None
            }
        };
        matched.is_some_and(|(_, tx)| tx.send(stream).is_ok())
    }
}

/// A PC answers at once in a handshake. Whoever does not would only keep a connection open.
async fn in_time<T>(
    step: impl Future<Output = Result<T, TransportError>>,
) -> Result<T, TransportError> {
    tokio::time::timeout(Duration::from_secs(10), step)
        .await
        .unwrap_or_else(|_| {
            Err(TransportError::Refused(
                "the other PC did not answer".into(),
            ))
        })
}

async fn dispatch_video_stream(mut stream: TcpStream, broker: VideoStreamBroker) {
    let mut header = [0u8; 40];
    if tokio::time::timeout(Duration::from_secs(3), stream.read_exact(&mut header))
        .await
        .is_ok_and(|r| r.is_ok())
    {
        let stream_id = u64::from_be_bytes(header[0..8].try_into().unwrap_or([0; 8]));
        let mut token = [0u8; 32];
        token.copy_from_slice(&header[8..40]);
        let _ = broker.fulfill(stream_id, &token, stream);
    }
}

/// The least time between two pairing codes.
const PAIRING_INTERVAL: Duration = Duration::from_secs(1);

/// Listener accepting incoming encrypted KVM connections (`Noise_XX` pairing & `Noise_IK` pinned)
/// as well as multiplexed video-stream channels on the same `listen_port`.
pub struct HybridListener {
    tcp_listener: TcpListener,
    udp_bind_addr: SocketAddr,
    local_keypair: StaticKeypair,
    display_name: String,
    config: HybridConfig,
    video_broker: VideoStreamBroker,
    last_pairing: tokio::sync::Mutex<Option<tokio::time::Instant>>,
}

impl HybridListener {
    pub async fn bind(
        tcp_addr: SocketAddr,
        udp_bind_addr: SocketAddr,
        local_keypair: StaticKeypair,
        display_name: impl Into<String>,
        config: HybridConfig,
    ) -> Result<Self, TransportError> {
        let tcp_listener = TcpListener::bind(tcp_addr).await?;
        Ok(Self {
            tcp_listener,
            udp_bind_addr,
            local_keypair,
            display_name: display_name.into(),
            config,
            video_broker: VideoStreamBroker::default(),
            last_pairing: tokio::sync::Mutex::new(None),
        })
    }

    /// The PC that connects knows the code as soon as it has our number, and can leave before the
    /// user here sees anything. This keeps it from trying until the code fits.
    async fn wait_for_pairing_turn(&self) {
        let mut last = self.last_pairing.lock().await;
        if let Some(last) = *last {
            tokio::time::sleep_until(last + PAIRING_INTERVAL).await;
        }
        *last = Some(tokio::time::Instant::now());
    }

    pub fn local_tcp_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.tcp_listener.local_addr()?)
    }

    pub fn udp_bind_addr(&self) -> SocketAddr {
        self.udp_bind_addr
    }

    pub fn video_broker(&self) -> VideoStreamBroker {
        self.video_broker.clone()
    }

    /// Accepts and authenticates one incoming peer connection.
    pub async fn accept(&self, policy: PeerAuthPolicy) -> Result<HybridSession, TransportError> {
        loop {
            let (stream, remote_addr) = self.accept_socket().await?;
            if let Some(session) = self.answer(stream, remote_addr, policy.clone()).await? {
                return Ok(session);
            }
        }
    }

    pub async fn accept_socket(&self) -> Result<(TcpStream, SocketAddr), TransportError> {
        Ok(self.tcp_listener.accept().await?)
    }

    /// Finds out what an accepted socket is for. `None` when it was video for a running session.
    pub async fn answer(
        &self,
        mut stream: TcpStream,
        remote_addr: SocketAddr,
        policy: PeerAuthPolicy,
    ) -> Result<Option<HybridSession>, TransportError> {
        stream.set_nodelay(true)?;
        configure_low_latency_tcp_stream(&stream);
        let mut preamble = [0u8; 2];
        let read = in_time(async { Ok(stream.read_exact(&mut preamble).await) }).await?;
        // The other PC only wanted to know whether it gets through.
        if matches!(&read, Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof) {
            return Ok(None);
        }
        read?;
        if preamble[0] != PROTOCOL_VERSION {
            return Err(TransportError::Encryption(format!(
                "unsupported protocol version {}",
                preamble[0]
            )));
        }
        if preamble[1] == HANDSHAKE_MODE_VIDEO_STREAM {
            dispatch_video_stream(stream, self.video_broker.clone()).await;
            return Ok(None);
        }
        let preamble1 = preamble[1];

        let (mut hs, is_ik) = match preamble1 {
            HANDSHAKE_MODE_XX_PAIRING => {
                if !matches!(policy, PeerAuthPolicy::TofuPairing(_)) {
                    return Err(TransportError::Encryption(
                        "pairing mode rejected by PinnedOnly policy".into(),
                    ));
                }
                let params = NOISE_PATTERN_PAIRING
                    .parse()
                    .map_err(|e| TransportError::Encryption(format!("Noise params error: {e}")))?;
                let builder = snow::Builder::new(params)
                    .local_private_key(&self.local_keypair.private)
                    .map_err(|e| TransportError::Encryption(format!("Noise key error: {e}")))?;
                let hs = builder
                    .build_responder()
                    .map_err(|e| TransportError::Encryption(format!("Noise responder: {e}")))?;
                (hs, false)
            }
            HANDSHAKE_MODE_IK_PINNED => {
                let params = NOISE_PATTERN_SESSION
                    .parse()
                    .map_err(|e| TransportError::Encryption(format!("Noise params error: {e}")))?;
                let builder = snow::Builder::new(params)
                    .local_private_key(&self.local_keypair.private)
                    .map_err(|e| TransportError::Encryption(format!("Noise key error: {e}")))?;
                let hs = builder
                    .build_responder()
                    .map_err(|e| TransportError::Encryption(format!("Noise responder: {e}")))?;
                (hs, true)
            }
            other => {
                return Err(TransportError::Encryption(format!(
                    "unknown handshake mode {other}"
                )));
            }
        };

        let mut scratch = vec![0u8; 65_536];
        // Message 1: initiator -> responder (<- e / <- e, es, s, ss)
        let msg1 = in_time(read_handshake_frame(&mut stream)).await?;
        let len = hs
            .read_message(&msg1, &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise handshake msg1: {e}")))?;

        let mut pairing = None;
        if is_ik {
            let remote_static = extract_remote_static(&hs)?;
            // There is no code in this handshake, so nothing to ask the user.
            if !matches!(policy.decide(&remote_static, None), Decision::Allow) {
                return Err(TransportError::Refused(
                    "that PC is not paired with this one".into(),
                ));
            }
        } else if let Some(commitment) = pairing::part(&scratch[..len]) {
            self.wait_for_pairing_turn().await;
            pairing = Some(pairing::Callee::new(commitment)?);
        }

        // Message 2: responder -> initiator
        let number = pairing.as_ref().map_or(&[][..], |p| &p.number);
        let len = hs
            .write_message(number, &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise handshake msg2: {e}")))?;
        write_handshake_frame(&mut stream, &scratch[..len]).await?;

        let mut their_number = None;
        if !is_ik {
            // Message 3 for XX: initiator -> responder
            let msg3 = in_time(read_handshake_frame(&mut stream)).await?;
            let len = hs
                .read_message(&msg3, &mut scratch)
                .map_err(|e| TransportError::Encryption(format!("Noise handshake msg3: {e}")))?;
            their_number = pairing::part(&scratch[..len]);
        }

        let remote_pub = extract_remote_static(&hs)?;
        if !is_ik {
            let code = pairing
                .map(|p| p.code(&self.local_keypair.public, &remote_pub, their_number))
                .transpose()?;
            policy.decide(&remote_pub, code).settle(&stream).await?;
        }

        let handshake_hash = hs.get_handshake_hash().to_vec();
        let transport = hs
            .into_transport_mode()
            .map_err(|e| TransportError::Encryption(format!("Noise transport mode: {e}")))?;
        let transport_mutex = Arc::new(Mutex::new(transport));

        let tcp_local_ip = stream.local_addr().ok().map(|a| a.ip());
        let tcp_raw = capture_raw_tcp_socket(&stream);
        let (mut tcp_read, mut tcp_write) = stream.into_split();
        let remote_setup_bytes = read_encrypted_payload(&mut tcp_read, &transport_mutex).await?;
        let remote_setup: SessionSetup = postcard::from_bytes(&remote_setup_bytes)
            .map_err(|e| ProtoError::Serialization(e.to_string()))?;
        let udp_secret = remote_setup.udp_secret.ok_or_else(|| {
            TransportError::Encryption("initiator omitted UDP session secret".into())
        })?;

        let udp_req = match (self.udp_bind_addr.ip().is_unspecified(), tcp_local_ip) {
            (true, Some(IpAddr::V4(v4)))
                if v4.octets()[0] == 192 && v4.octets()[1] == 168 && v4.octets()[2] == 137 =>
            {
                SocketAddr::new(IpAddr::V4(v4), 0)
            }
            _ => self.udp_bind_addr,
        };
        let udp_socket = match bind_udp_socket(udp_req, remote_addr.ip()).await {
            // The session with another PC has the usual port, or Windows keeps it for itself. The
            // other side is told which one it is.
            Err(TransportError::Io(_)) if udp_req.port() != 0 => {
                bind_udp_socket(SocketAddr::new(udp_req.ip(), 0), remote_addr.ip()).await?
            }
            other => other?,
        };
        let local_udp_port = udp_socket.local_addr()?.port();
        let ack_setup = SessionSetup {
            udp_port: local_udp_port,
            udp_secret: None,
            display_name: self.display_name.clone(),
        };
        let ack_bytes = postcard::to_stdvec(&ack_setup)
            .map_err(|e| ProtoError::Serialization(e.to_string()))?;
        write_encrypted_payload(&mut tcp_write, &transport_mutex, &ack_bytes).await?;

        let remote_udp_addr = SocketAddr::new(remote_addr.ip(), remote_setup.udp_port);
        Ok(Some(HybridSession::spawn_tasks(
            PeerId::from_bytes(remote_pub),
            kvm_core::tidy_name(&remote_setup.display_name),
            remote_udp_addr,
            udp_socket,
            tcp_raw,
            &handshake_hash,
            &udp_secret,
            false,
            transport_mutex,
            tcp_read,
            tcp_write,
            self.config,
        )))
    }
}

/// Live transport telemetry snapshot exported from [`HybridSession`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionMetricsSnapshot {
    pub rtt_us: u64,
    pub rtt_min_us: u64,
    pub rtt_avg_us: u64,
    pub jitter_us: u64,
    pub udp_tx_packets: u64,
    pub udp_rx_packets: u64,
    pub udp_dropped_packets: u64,
    pub tcp_tx_messages: u64,
    pub tcp_rx_messages: u64,
    pub uptime_secs: u64,
    pub remote_endpoint: String,
    pub network_quality: String,
}

struct SessionMetrics {
    start_instant: Instant,
    ping_seq: AtomicU64,
    rtt_us: AtomicU64,
    rtt_min_us: AtomicU64,
    rtt_avg_us: AtomicU64,
    jitter_us: AtomicU64,
    last_rtt_us: AtomicU64,
    adaptive_avg_us: AtomicU64,
    adaptive_jitter_us: AtomicU64,
    adaptive_flush_us: AtomicU64,
    udp_tx_packets: AtomicU64,
    udp_rx_packets: AtomicU64,
    udp_dropped_packets: AtomicU64,
    last_udp_rx_seq: AtomicU64,
    tcp_tx_messages: AtomicU64,
    tcp_rx_messages: AtomicU64,
}

impl SessionMetrics {
    fn new(start_instant: Instant) -> Self {
        Self {
            start_instant,
            ping_seq: AtomicU64::new(1),
            rtt_us: AtomicU64::new(0),
            rtt_min_us: AtomicU64::new(0),
            rtt_avg_us: AtomicU64::new(0),
            jitter_us: AtomicU64::new(0),
            last_rtt_us: AtomicU64::new(0),
            adaptive_avg_us: AtomicU64::new(0),
            adaptive_jitter_us: AtomicU64::new(0),
            adaptive_flush_us: AtomicU64::new(0),
            udp_tx_packets: AtomicU64::new(0),
            udp_rx_packets: AtomicU64::new(0),
            udp_dropped_packets: AtomicU64::new(0),
            last_udp_rx_seq: AtomicU64::new(0),
            tcp_tx_messages: AtomicU64::new(0),
            tcp_rx_messages: AtomicU64::new(0),
        }
    }

    fn record_pong(&self, echo_us: u64) {
        let now_us = self.start_instant.elapsed().as_micros() as u64;
        let sample = now_us.saturating_sub(echo_us).max(1);
        self.rtt_us.store(sample, Ordering::Release);

        let prev_min = self.rtt_min_us.load(Ordering::Acquire);
        let new_min = if prev_min == 0 {
            sample
        } else {
            prev_min.min(sample)
        };
        self.rtt_min_us.store(new_min, Ordering::Release);

        let prev_avg = self.rtt_avg_us.load(Ordering::Acquire);
        let new_avg = if prev_avg == 0 {
            sample
        } else {
            (prev_avg * 7 + sample) / 8
        };
        self.rtt_avg_us.store(new_avg, Ordering::Release);

        let prev_last = self.last_rtt_us.swap(sample, Ordering::AcqRel);
        if prev_last != 0 {
            let delta = sample.abs_diff(prev_last);
            let prev_jitter = self.jitter_us.load(Ordering::Acquire);
            let updated = (prev_jitter * 7 + delta) / 8;
            self.jitter_us.store(updated, Ordering::Release);
        }

        // Spike-resistant EWMA exclusively for adaptive mouse flush cadence so an isolated
        // beacon/IRQ hiccup does not unnecessarily throttle 1000 Hz cursor smoothness.
        let prev_ad_avg = self.adaptive_avg_us.load(Ordering::Acquire);
        let damped_sample =
            if prev_ad_avg > 0 && sample > prev_ad_avg.saturating_mul(4) && sample > 20_000 {
                prev_ad_avg.saturating_mul(2)
            } else {
                sample
            };
        let ad_avg = if prev_ad_avg == 0 {
            damped_sample
        } else {
            (prev_ad_avg * 7 + damped_sample) / 8
        };
        self.adaptive_avg_us.store(ad_avg, Ordering::Release);

        let ad_jitter = if prev_last != 0 {
            let damped_delta = damped_sample.abs_diff(prev_last);
            let prev_ad_j = self.adaptive_jitter_us.load(Ordering::Acquire);
            let cap_delta = if prev_ad_j > 0
                && damped_delta > prev_ad_j.saturating_mul(4)
                && damped_delta > 20_000
            {
                prev_ad_j.saturating_mul(2)
            } else {
                damped_delta
            };
            let updated = (prev_ad_j * 7 + cap_delta) / 8;
            self.adaptive_jitter_us.store(updated, Ordering::Release);
            updated
        } else {
            self.adaptive_jitter_us.load(Ordering::Acquire)
        };

        let flush_us = if ad_avg < 6_000 && ad_jitter < 3_000 {
            1_000
        } else if ad_jitter > 8_000 || ad_avg > 18_000 {
            4_000
        } else {
            2_000
        };
        self.adaptive_flush_us.store(flush_us, Ordering::Release);
    }
}

/// Active encrypted hybrid UDP+TCP session with a single paired peer.
pub struct HybridSession {
    peer_id: PeerId,
    peer_name: String,
    is_initiator: bool,
    remote_udp_addr: SocketAddr,
    network_quality: NetworkQuality,
    udp_socket: Arc<UdpSocket>,
    udp_tx_cipher: Arc<UdpCipher>,
    critical_tx: mpsc::Sender<ControlMessage>,
    normal_tx: mpsc::Sender<ControlMessage>,
    bulk_tx: mpsc::Sender<ControlMessage>,
    events_rx: flume::Receiver<SessionEvent>,
    metrics: Arc<SessionMetrics>,
    closed: Arc<AtomicBool>,
    shutdown: Arc<Notify>,
    started: Instant,
    last_rx_ms: Arc<AtomicU64>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    #[cfg(target_os = "windows")]
    _qos_guard: Option<QosFlowGuard>,
}

impl HybridSession {
    /// Connects to a peer using `Noise_XX` TOFU pairing.
    pub async fn connect_pairing(
        tcp_addr: SocketAddr,
        udp_bind_addr: SocketAddr,
        local_keypair: &StaticKeypair,
        display_name: impl Into<String>,
        policy: PeerAuthPolicy,
        config: HybridConfig,
    ) -> Result<Self, TransportError> {
        let mut stream = TcpStream::connect(tcp_addr).await?;
        stream.set_nodelay(true)?;
        configure_low_latency_tcp_stream(&stream);
        stream
            .write_all(&[PROTOCOL_VERSION, HANDSHAKE_MODE_XX_PAIRING])
            .await?;

        let params = NOISE_PATTERN_PAIRING
            .parse()
            .map_err(|e| TransportError::Encryption(format!("Noise params error: {e}")))?;
        let mut hs = snow::Builder::new(params)
            .local_private_key(&local_keypair.private)
            .map_err(|e| TransportError::Encryption(format!("Noise key error: {e}")))?
            .build_initiator()
            .map_err(|e| TransportError::Encryption(format!("Noise initiator: {e}")))?;

        let mut scratch = vec![0u8; 65_536];
        let pairing = pairing::Caller::new(local_keypair.public)?;
        // Msg 1: -> e
        let len = hs
            .write_message(&pairing.commitment(), &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise msg1: {e}")))?;
        write_handshake_frame(&mut stream, &scratch[..len]).await?;

        // Msg 2: <- e, ee, s, es
        let msg2 = in_time(read_handshake_frame(&mut stream)).await?;
        let len = hs
            .read_message(&msg2, &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise msg2: {e}")))?;

        let remote_pub = extract_remote_static(&hs)?;
        let code = pairing::part(&scratch[..len]).map(|n| pairing.code(&remote_pub, &n));
        let decision = policy.decide(&remote_pub, code);
        if let Decision::Refuse(reason) = decision {
            return Err(TransportError::Refused(reason.into()));
        }

        // Msg 3: -> s, se. The other PC needs the number to show the code, so it goes out before
        // the user here has answered.
        let len = hs
            .write_message(&pairing.number, &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise msg3: {e}")))?;
        write_handshake_frame(&mut stream, &scratch[..len]).await?;
        decision.settle(&stream).await?;

        finish_initiator_setup(
            stream,
            hs,
            remote_pub,
            udp_bind_addr,
            display_name.into(),
            config,
        )
        .await
    }

    /// Connects directly to an already-pinned peer via 1-RTT `Noise_IK`.
    pub async fn connect_pinned(
        tcp_addr: SocketAddr,
        udp_bind_addr: SocketAddr,
        local_keypair: &StaticKeypair,
        remote_static_pub: &[u8; 32],
        display_name: impl Into<String>,
        config: HybridConfig,
    ) -> Result<Self, TransportError> {
        Self::connect_pinned_bound(
            None,
            tcp_addr,
            udp_bind_addr,
            local_keypair,
            remote_static_pub,
            display_name,
            config,
        )
        .await
    }

    /// Connects directly to an already-pinned peer via 1-RTT `Noise_IK`, optionally pinning
    /// the outbound TCP socket to `local_bind_ip` (e.g. a dedicated Wi-Fi Direct P2P adapter).
    pub async fn connect_pinned_bound(
        local_bind_ip: Option<IpAddr>,
        tcp_addr: SocketAddr,
        udp_bind_addr: SocketAddr,
        local_keypair: &StaticKeypair,
        remote_static_pub: &[u8; 32],
        display_name: impl Into<String>,
        config: HybridConfig,
    ) -> Result<Self, TransportError> {
        let mut stream = if let Some(ip) = local_bind_ip {
            let sock = match ip {
                IpAddr::V4(_) => TcpSocket::new_v4()?,
                IpAddr::V6(_) => TcpSocket::new_v6()?,
            };
            sock.bind(SocketAddr::new(ip, 0))?;
            sock.connect(tcp_addr).await?
        } else {
            TcpStream::connect(tcp_addr).await?
        };
        stream.set_nodelay(true)?;
        configure_low_latency_tcp_stream(&stream);
        stream
            .write_all(&[PROTOCOL_VERSION, HANDSHAKE_MODE_IK_PINNED])
            .await?;

        let params = NOISE_PATTERN_SESSION
            .parse()
            .map_err(|e| TransportError::Encryption(format!("Noise params error: {e}")))?;
        let mut hs = snow::Builder::new(params)
            .local_private_key(&local_keypair.private)
            .map_err(|e| TransportError::Encryption(format!("Noise key error: {e}")))?
            .remote_public_key(remote_static_pub)
            .map_err(|e| TransportError::Encryption(format!("Noise remote key error: {e}")))?
            .build_initiator()
            .map_err(|e| TransportError::Encryption(format!("Noise initiator: {e}")))?;

        let mut scratch = vec![0u8; 65_536];
        let len = hs
            .write_message(&[], &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise IK msg1: {e}")))?;
        write_handshake_frame(&mut stream, &scratch[..len]).await?;

        let msg2 = in_time(read_handshake_frame(&mut stream)).await?;
        hs.read_message(&msg2, &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise IK msg2: {e}")))?;

        finish_initiator_setup(
            stream,
            hs,
            *remote_static_pub,
            udp_bind_addr,
            display_name.into(),
            config,
        )
        .await
    }

    pub fn peer_name(&self) -> &str {
        &self.peer_name
    }

    pub fn local_udp_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.udp_socket.local_addr()?)
    }

    pub fn remote_udp_addr(&self) -> SocketAddr {
        self.remote_udp_addr
    }

    pub const fn remote_tcp_ip(&self) -> IpAddr {
        self.remote_udp_addr.ip()
    }

    pub const fn is_initiator(&self) -> bool {
        self.is_initiator
    }

    pub fn events(&self) -> &flume::Receiver<SessionEvent> {
        &self.events_rx
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// How long nothing has come from the peer. It sends something at least every
    /// [`HybridConfig::heartbeat_interval`].
    pub fn silent_for(&self) -> Duration {
        self.started.elapsed().saturating_sub(Duration::from_millis(
            self.last_rx_ms.load(Ordering::Acquire),
        ))
    }

    /// Triggers an immediate microsecond-resolution RTT probe over the critical TCP control lane.
    pub fn send_ping_now(&self) {
        if self.is_closed() {
            return;
        }
        let seq = self.metrics.ping_seq.fetch_add(1, Ordering::Relaxed);
        let sent_us = self.metrics.start_instant.elapsed().as_micros() as u64;
        let _ = self
            .critical_tx
            .try_send(ControlMessage::Ping { seq, sent_us });
    }

    /// Returns a point-in-time snapshot of RTT, jitter, and UDP/TCP packet counters.
    pub fn metrics_snapshot(&self) -> SessionMetricsSnapshot {
        let adaptive_us = self.metrics.adaptive_flush_us.load(Ordering::Acquire);
        let quality = match adaptive_us {
            1_000 => "LAN Fast (1000 Hz / 1 ms)",
            2_000 => "Wi-Fi Good (500 Hz / 2 ms)",
            4_000 => "Wi-Fi Jitter (250 Hz / 4 ms)",
            _ => match self.network_quality {
                NetworkQuality::Ethernet => "Ethernet (1000 Hz / 1 ms)",
                NetworkQuality::WifiGood => "Wi-Fi Good (500 Hz / 2 ms)",
                NetworkQuality::WifiJitter => "Wi-Fi Jitter (250 Hz / 4 ms)",
            },
        };
        SessionMetricsSnapshot {
            rtt_us: self.metrics.rtt_us.load(Ordering::Acquire),
            rtt_min_us: self.metrics.rtt_min_us.load(Ordering::Acquire),
            rtt_avg_us: self.metrics.rtt_avg_us.load(Ordering::Acquire),
            jitter_us: self.metrics.jitter_us.load(Ordering::Acquire),
            udp_tx_packets: self.metrics.udp_tx_packets.load(Ordering::Acquire),
            udp_rx_packets: self.metrics.udp_rx_packets.load(Ordering::Acquire),
            udp_dropped_packets: self.metrics.udp_dropped_packets.load(Ordering::Acquire),
            tcp_tx_messages: self.metrics.tcp_tx_messages.load(Ordering::Acquire),
            tcp_rx_messages: self.metrics.tcp_rx_messages.load(Ordering::Acquire),
            uptime_secs: self.metrics.start_instant.elapsed().as_secs(),
            remote_endpoint: self.remote_udp_addr.to_string(),
            network_quality: quality.into(),
        }
    }

    /// Closes the session and cancels background I/O tasks.
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.shutdown.notify_waiters();
        }
        if let Ok(mut guard) = self.tasks.lock() {
            for handle in guard.drain(..) {
                handle.abort();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_tasks(
        peer_id: PeerId,
        peer_name: String,
        remote_udp_addr: SocketAddr,
        udp_socket: Arc<UdpSocket>,
        tcp_raw_socket: Option<usize>,
        handshake_hash: &[u8],
        udp_secret: &[u8; 32],
        is_initiator: bool,
        transport: Arc<Mutex<snow::TransportState>>,
        mut tcp_read: tokio::net::tcp::OwnedReadHalf,
        mut tcp_write: tokio::net::tcp::OwnedWriteHalf,
        config: HybridConfig,
    ) -> Self {
        #[cfg(target_os = "windows")]
        let qos_guard = register_qos_flows(tcp_raw_socket, &udp_socket, remote_udp_addr);
        #[cfg(not(target_os = "windows"))]
        let _ = tcp_raw_socket;

        let (udp_tx_cipher, udp_rx_cipher) =
            UdpCipher::derive_directional_pair(handshake_hash, udp_secret, is_initiator);
        let udp_tx_cipher = Arc::new(udp_tx_cipher);
        let udp_rx_cipher = Arc::new(udp_rx_cipher);

        let (critical_tx, mut critical_rx) = mpsc::channel::<ControlMessage>(512);
        let (normal_tx, mut normal_rx) = mpsc::channel::<ControlMessage>(256);
        let (bulk_tx, mut bulk_rx) = mpsc::channel::<ControlMessage>(1024);
        let (events_tx, events_rx) = flume::unbounded();

        let closed = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(Notify::new());
        let last_rx_ms = Arc::new(AtomicU64::new(0));
        let start_instant = Instant::now();
        let metrics = Arc::new(SessionMetrics::new(start_instant));

        let disconnect = |tx: &flume::Sender<SessionEvent>,
                          closed_flag: &AtomicBool,
                          notify: &Notify,
                          reason: String| {
            if !closed_flag.swap(true, Ordering::AcqRel) {
                let _ = tx.send(SessionEvent::Disconnected(reason));
                notify.notify_waiters();
            }
        };

        // 1. Priority-biased TCP writer task with bulk pacing & critical preemption
        let write_transport = Arc::clone(&transport);
        let write_events = events_tx.clone();
        let write_closed = Arc::clone(&closed);
        let write_shutdown = Arc::clone(&shutdown);
        let write_metrics = Arc::clone(&metrics);
        let writer_handle = tokio::spawn(async move {
            let mut next_bulk_at = Instant::now();
            let mut plain_buf = Vec::with_capacity(2048);
            let mut wire_buf = Vec::with_capacity(2048);
            loop {
                let now = Instant::now();
                let (msg, is_critical, is_bulk) = if next_bulk_at <= now {
                    tokio::select! {
                        biased;
                        () = write_shutdown.notified() => break,
                        Some(m) = critical_rx.recv() => (m, true, false),
                        Some(m) = normal_rx.recv() => (m, false, false),
                        Some(m) = bulk_rx.recv() => (m, false, true),
                        else => break,
                    }
                } else {
                    let wait = next_bulk_at.saturating_duration_since(now);
                    tokio::select! {
                        biased;
                        () = write_shutdown.notified() => break,
                        Some(m) = critical_rx.recv() => (m, true, false),
                        Some(m) = normal_rx.recv() => (m, false, false),
                        () = tokio::time::sleep(wait) => continue,
                        else => break,
                    }
                };

                let bytes = match postcard::to_stdvec(&msg) {
                    Ok(b) => b,
                    Err(e) => {
                        disconnect(
                            &write_events,
                            &write_closed,
                            &write_shutdown,
                            format!("serialize error: {e}"),
                        );
                        break;
                    }
                };
                if let Err(e) = write_encrypted_payload_with_bufs(
                    &mut tcp_write,
                    &write_transport,
                    &bytes,
                    &mut plain_buf,
                    &mut wire_buf,
                )
                .await
                {
                    disconnect(
                        &write_events,
                        &write_closed,
                        &write_shutdown,
                        format!("TCP write closed: {e}"),
                    );
                    break;
                }
                if is_critical {
                    let hold_until = Instant::now() + Duration::from_millis(20);
                    if hold_until > next_bulk_at {
                        next_bulk_at = hold_until;
                    }
                } else if is_bulk {
                    next_bulk_at = Instant::now() + Duration::from_millis(3);
                }
                write_metrics
                    .tcp_tx_messages
                    .fetch_add(1, Ordering::Relaxed);
            }
        });

        // 2. TCP reader task
        let read_transport = Arc::clone(&transport);
        let read_events = events_tx.clone();
        let read_closed = Arc::clone(&closed);
        let read_shutdown = Arc::clone(&shutdown);
        let read_last_ms = Arc::clone(&last_rx_ms);
        let read_pong_tx = critical_tx.clone();
        let read_metrics = Arc::clone(&metrics);
        let reader_handle = tokio::spawn(async move {
            let mut plain_buf = vec![0u8; 65_536];
            let mut cipher_buf = Vec::with_capacity(4096);
            loop {
                let payload = tokio::select! {
                    () = read_shutdown.notified() => break,
                    res = read_encrypted_payload_with_bufs(
                        &mut tcp_read,
                        &read_transport,
                        &mut plain_buf,
                        &mut cipher_buf,
                    ) => match res {
                        Ok(p) => p,
                        Err(e) => {
                            disconnect(
                                &read_events,
                                &read_closed,
                                &read_shutdown,
                                format!("TCP read closed: {e}"),
                            );
                            break;
                        }
                    }
                };

                read_last_ms.store(
                    start_instant.elapsed().as_millis() as u64,
                    Ordering::Release,
                );
                read_metrics.tcp_rx_messages.fetch_add(1, Ordering::Relaxed);

                match postcard::from_bytes::<ControlMessage>(&payload) {
                    Ok(ControlMessage::Heartbeat { .. }) => {}
                    Ok(ControlMessage::Ping { seq, sent_us }) => {
                        let _ = read_pong_tx.try_send(ControlMessage::Pong {
                            seq,
                            echo_us: sent_us,
                        });
                    }
                    Ok(ControlMessage::Pong { echo_us, .. }) => {
                        read_metrics.record_pong(echo_us);
                    }
                    Ok(msg) => {
                        if read_events.send(SessionEvent::Control(msg)).is_err() {
                            break;
                        }
                    }
                    // Each message is decrypted and authenticated on its own, so one this version
                    // does not know can be left out. The other PC may be newer.
                    Err(e) => tracing::warn!(%e, "ignored an unknown message from the other PC"),
                }
            }
        });

        // 3. UDP receiver task with ReplayGuard + Windows WSAECONNRESET tolerance
        let udp_rx_sock = Arc::clone(&udp_socket);
        let udp_events = events_tx.clone();
        let udp_shutdown = Arc::clone(&shutdown);
        let udp_last_ms = Arc::clone(&last_rx_ms);
        let udp_metrics = Arc::clone(&metrics);
        let udp_handle = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let mut replay = ReplayGuard::new();
            loop {
                let recv_res = tokio::select! {
                    () = udp_shutdown.notified() => break,
                    res = udp_rx_sock.recv_from(&mut buf) => res,
                };
                match recv_res {
                    Ok((len, src)) => {
                        if src.ip() != remote_udp_addr.ip() {
                            continue;
                        }
                        match udp_rx_cipher.decrypt_verified(&buf[..len], &mut replay) {
                            Ok(Some(dgram)) => {
                                udp_last_ms.store(
                                    start_instant.elapsed().as_millis() as u64,
                                    Ordering::Release,
                                );
                                udp_metrics.udp_rx_packets.fetch_add(1, Ordering::Relaxed);
                                let prev = udp_metrics
                                    .last_udp_rx_seq
                                    .swap(dgram.seq, Ordering::Relaxed);
                                if prev > 0 && dgram.seq > prev + 1 {
                                    udp_metrics
                                        .udp_dropped_packets
                                        .fetch_add(dgram.seq - prev - 1, Ordering::Relaxed);
                                }
                                if udp_events.send(SessionEvent::FastDelta(dgram)).is_err() {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(e) => {
                                tracing::debug!("ignored invalid UDP packet from {src}: {e}");
                            }
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(e) => {
                        tracing::debug!("UDP socket receiver exited: {e}");
                        break;
                    }
                }
            }
        });

        // 4. Heartbeat, RTT probe & watchdog task
        let hb_tx = critical_tx.clone();
        let hb_events = events_tx;
        let hb_closed = Arc::clone(&closed);
        let hb_shutdown = Arc::clone(&shutdown);
        let hb_last_ms = Arc::clone(&last_rx_ms);
        let hb_metrics = Arc::clone(&metrics);
        let hb_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(config.heartbeat_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let timeout_ms = config.watchdog_timeout.as_millis() as u64;
            let mut tick_count: u64 = 0;
            loop {
                tokio::select! {
                    () = hb_shutdown.notified() => break,
                    _ = ticker.tick() => {
                        let now_ms = start_instant.elapsed().as_millis() as u64;
                        let last = hb_last_ms.load(Ordering::Acquire);
                        if now_ms.saturating_sub(last) > timeout_ms {
                            disconnect(
                                &hb_events,
                                &hb_closed,
                                &hb_shutdown,
                                "peer heartbeat watchdog expired".into(),
                            );
                            break;
                        }
                        if tick_count.is_multiple_of(2) {
                            let seq = hb_metrics.ping_seq.fetch_add(1, Ordering::Relaxed);
                            let sent_us = start_instant.elapsed().as_micros() as u64;
                            let _ = hb_tx.try_send(ControlMessage::Ping { seq, sent_us });
                        } else {
                            let _ = hb_tx.try_send(ControlMessage::Heartbeat { timestamp_ms: now_ms });
                        }
                        tick_count = tick_count.saturating_add(1);
                    }
                }
            }
        });

        Self {
            peer_id,
            peer_name,
            is_initiator,
            remote_udp_addr,
            network_quality: config.network_quality,
            udp_socket,
            udp_tx_cipher,
            critical_tx,
            normal_tx,
            bulk_tx,
            events_rx,
            metrics,
            closed,
            shutdown,
            started: start_instant,
            last_rx_ms,
            tasks: Mutex::new(vec![writer_handle, reader_handle, udp_handle, hb_handle]),
            #[cfg(target_os = "windows")]
            _qos_guard: qos_guard,
        }
    }
}

impl Drop for HybridSession {
    fn drop(&mut self) {
        self.close();
    }
}

impl TransportSession for HybridSession {
    fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    fn send_fast_datagram(&self, datagram: FastDatagram) -> Result<(), TransportError> {
        if self.is_closed() {
            return Err(TransportError::Disconnected);
        }
        let packet = self.udp_tx_cipher.encrypt(datagram)?;
        match self.udp_socket.try_send_to(&packet, self.remote_udp_addr) {
            Ok(_) => {
                self.metrics.udp_tx_packets.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(TransportError::Io(e)),
        }
    }

    fn send_control(&self, message: ControlMessage) -> Result<(), TransportError> {
        if self.is_closed() {
            return Err(TransportError::Disconnected);
        }
        let tx = match message.priority() {
            ControlPriority::Critical => &self.critical_tx,
            ControlPriority::Normal => &self.normal_tx,
            ControlPriority::Bulk => &self.bulk_tx,
        };
        tx.try_send(message).map_err(|e| match e {
            mpsc::error::TrySendError::Closed(_) => TransportError::Disconnected,
            mpsc::error::TrySendError::Full(_) => {
                TransportError::Encryption("control send queue saturated".into())
            }
        })
    }

    fn recommended_flush_interval(&self, default: Duration) -> Duration {
        let adaptive_us = self.metrics.adaptive_flush_us.load(Ordering::Acquire);
        if adaptive_us > 0 {
            Duration::from_micros(adaptive_us)
        } else {
            default
        }
    }
}

/// Adaptive background drain pumping coalesced `(dx, dy)` mouse deltas over UDP.
pub struct CoalescerPump {
    coalescer: Arc<LockFreeDeltaCoalescer>,
    session: Arc<dyn TransportSession>,
    /// Number of the next packet. Held until it is sent: the other PC drops one that arrives after
    /// a higher number, and the movement in it.
    next_seq: Mutex<u64>,
    paused: AtomicBool,
}

impl CoalescerPump {
    pub fn new(coalescer: Arc<LockFreeDeltaCoalescer>, session: Arc<dyn TransportSession>) -> Self {
        Self {
            coalescer,
            session,
            next_seq: Mutex::new(1),
            paused: AtomicBool::new(false),
        }
    }

    /// Several sessions can share one coalescer. Only the one that has the mouse may drain it.
    pub fn set_paused(&self, paused: bool) {
        if self.paused.swap(paused, Ordering::AcqRel) && !paused {
            // Movement from before belongs to another PC.
            let _ = self.coalescer.drain();
        }
    }

    /// Zero-wait flush called immediately before discrete clicks, scroll, or keyboard events.
    pub fn flush_now(&self) -> Result<bool, TransportError> {
        if self.paused.load(Ordering::Acquire) {
            return Ok(false);
        }
        let mut next_seq = self.next_seq.lock().unwrap_or_else(|e| e.into_inner());
        let drained = self.coalescer.drain();
        if drained.dx == 0 && drained.dy == 0 {
            return Ok(false);
        }
        let seq = *next_seq;
        *next_seq += 1;
        self.session.send_fast_datagram(FastDatagram {
            seq,
            dx: drained.dx,
            dy: drained.dy,
        })?;
        Ok(true)
    }

    /// Spawns the periodic adaptive drain task calibrated by live RTT/jitter (1ms / 2ms / 4ms).
    pub fn spawn(
        self: &Arc<Self>,
        quality: NetworkQuality,
        stop: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        let pump = Arc::clone(self);
        let base = quality.flush_interval();
        tokio::spawn(async move {
            let mut current_interval = base;
            let mut ticker = tokio::time::interval(current_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while !stop.load(Ordering::Acquire) {
                ticker.tick().await;
                if let Err(TransportError::Disconnected) = pump.flush_now() {
                    break;
                }
                let desired = pump.session.recommended_flush_interval(base);
                if desired != current_interval {
                    current_interval = desired;
                    ticker = tokio::time::interval(current_interval);
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                }
            }
        })
    }
}

async fn finish_initiator_setup(
    stream: TcpStream,
    hs: snow::HandshakeState,
    remote_pub: [u8; 32],
    udp_bind_addr: SocketAddr,
    display_name: String,
    config: HybridConfig,
) -> Result<HybridSession, TransportError> {
    let remote_ip = stream.peer_addr()?.ip();
    let handshake_hash = hs.get_handshake_hash().to_vec();
    let transport = hs
        .into_transport_mode()
        .map_err(|e| TransportError::Encryption(format!("Noise transport mode: {e}")))?;
    let transport_mutex = Arc::new(Mutex::new(transport));

    let udp_socket = bind_udp_socket(udp_bind_addr, remote_ip).await?;
    let local_udp_port = udp_socket.local_addr()?.port();
    let udp_secret = random_bytes_32()?;

    let setup = SessionSetup {
        udp_port: local_udp_port,
        udp_secret: Some(udp_secret),
        display_name,
    };
    let setup_bytes =
        postcard::to_stdvec(&setup).map_err(|e| ProtoError::Serialization(e.to_string()))?;

    let tcp_raw = capture_raw_tcp_socket(&stream);
    let (mut tcp_read, mut tcp_write) = stream.into_split();
    write_encrypted_payload(&mut tcp_write, &transport_mutex, &setup_bytes).await?;

    let ack_bytes = read_encrypted_payload(&mut tcp_read, &transport_mutex).await?;
    let ack: SessionSetup =
        postcard::from_bytes(&ack_bytes).map_err(|e| ProtoError::Serialization(e.to_string()))?;

    let remote_udp_addr = SocketAddr::new(remote_ip, ack.udp_port);
    Ok(HybridSession::spawn_tasks(
        PeerId::from_bytes(remote_pub),
        kvm_core::tidy_name(&ack.display_name),
        remote_udp_addr,
        udp_socket,
        tcp_raw,
        &handshake_hash,
        &udp_secret,
        true,
        transport_mutex,
        tcp_read,
        tcp_write,
        config,
    ))
}

async fn bind_udp_socket(
    requested: SocketAddr,
    peer_ip: IpAddr,
) -> Result<Arc<UdpSocket>, TransportError> {
    let bind_addr = match (requested.ip(), peer_ip) {
        (IpAddr::V4(ip), IpAddr::V6(_)) if ip.is_unspecified() => SocketAddr::new(
            IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
            requested.port(),
        ),
        (IpAddr::V6(ip), IpAddr::V4(_)) if ip.is_unspecified() => SocketAddr::new(
            IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            requested.port(),
        ),
        _ => requested,
    };
    let sock = UdpSocket::bind(bind_addr).await?;
    configure_low_latency_udp_socket(&sock);
    Ok(Arc::new(sock))
}

fn capture_raw_tcp_socket(stream: &TcpStream) -> Option<usize> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawSocket;
        Some(stream.as_raw_socket() as usize)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = stream;
        None
    }
}

fn configure_low_latency_tcp_stream(stream: &TcpStream) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{
            SIO_TCP_SET_ACK_FREQUENCY, SO_RCVBUF, SO_SNDBUF, SOCKET, SOL_SOCKET, WSAIoctl,
            setsockopt,
        };
        let raw = SOCKET(stream.as_raw_socket() as usize);
        let buf_bytes = 262_144i32.to_ne_bytes();
        let ack_freq: u32 = 1;
        let mut bytes_returned: u32 = 0;
        // SAFETY: `raw` is an open TCP socket for the lifetime of `stream`; buffer sizes are validated.
        unsafe {
            let _ = setsockopt(raw, SOL_SOCKET, SO_SNDBUF, Some(&buf_bytes));
            let _ = setsockopt(raw, SOL_SOCKET, SO_RCVBUF, Some(&buf_bytes));
            let _ = WSAIoctl(
                raw,
                SIO_TCP_SET_ACK_FREQUENCY,
                Some((&raw const ack_freq).cast()),
                std::mem::size_of::<u32>() as u32,
                None,
                0,
                &raw mut bytes_returned,
                None,
                None,
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = stream;
}

#[cfg(target_os = "windows")]
struct QosFlowGuard(windows::Win32::Foundation::HANDLE);

#[cfg(target_os = "windows")]
// SAFETY: Windows qWave handles are thread-safe kernel handles closed once in `Drop`.
unsafe impl Send for QosFlowGuard {}

#[cfg(target_os = "windows")]
// SAFETY: Windows qWave handles may be held behind `HybridSession` across async tasks until drop.
unsafe impl Sync for QosFlowGuard {}

#[cfg(target_os = "windows")]
impl Drop for QosFlowGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created by `QOSCreateHandle` and is closed once on session end.
        unsafe {
            let _ = windows::Win32::NetworkManagement::QoS::QOSCloseHandle(self.0);
        }
    }
}

#[cfg(target_os = "windows")]
fn register_qos_flows(
    tcp_raw_socket: Option<usize>,
    udp_socket: &UdpSocket,
    remote_udp_addr: SocketAddr,
) -> Option<QosFlowGuard> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::NetworkManagement::QoS::{
        QOS_NON_ADAPTIVE_FLOW, QOS_VERSION, QOSAddSocketToFlow, QOSCreateHandle,
        QOSTrafficTypeControl, QOSTrafficTypeVoice,
    };
    use windows::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, IN_ADDR, IN6_ADDR, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6, SOCKET,
    };

    #[repr(C)]
    union SockAddrStorage {
        v4: SOCKADDR_IN,
        v6: SOCKADDR_IN6,
    }

    let version = QOS_VERSION {
        MajorVersion: 1,
        MinorVersion: 0,
    };
    let mut handle = HANDLE::default();
    // SAFETY: `version` is initialized and `handle` is an out-pointer to stack memory.
    let created = unsafe { QOSCreateHandle(&raw const version, &raw mut handle) };
    if !created.as_bool() || handle.is_invalid() {
        return None;
    }

    let guard = QosFlowGuard(handle);
    let mut any_flow = false;

    if let Some(raw) = tcp_raw_socket {
        let mut flow_id: u32 = 0;
        // SAFETY: `guard.0` is an open QoS handle and `raw` is the live connected TCP socket.
        let ok = unsafe {
            QOSAddSocketToFlow(
                guard.0,
                SOCKET(raw),
                None,
                QOSTrafficTypeControl,
                Some(QOS_NON_ADAPTIVE_FLOW),
                &raw mut flow_id,
            )
        };
        if ok.as_bool() {
            any_flow = true;
        }
    }

    let storage = match remote_udp_addr {
        SocketAddr::V4(v4) => SockAddrStorage {
            v4: SOCKADDR_IN {
                sin_family: AF_INET,
                sin_port: v4.port().to_be(),
                sin_addr: IN_ADDR {
                    S_un: windows::Win32::Networking::WinSock::IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(v4.ip().octets()),
                    },
                },
                sin_zero: [0; 8],
            },
        },
        SocketAddr::V6(v6) => SockAddrStorage {
            v6: SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: IN6_ADDR {
                    u: windows::Win32::Networking::WinSock::IN6_ADDR_0 {
                        Byte: v6.ip().octets(),
                    },
                },
                Anonymous: windows::Win32::Networking::WinSock::SOCKADDR_IN6_0 {
                    sin6_scope_id: v6.scope_id(),
                },
            },
        },
    };
    let mut udp_flow_id: u32 = 0;
    let udp_raw = SOCKET(udp_socket.as_raw_socket() as usize);
    // SAFETY: `guard.0` is an open QoS handle, `udp_raw` is bound, and `storage` starts with `SOCKADDR`.
    let udp_ok = unsafe {
        let addr_ptr: *const SOCKADDR = (&raw const storage).cast();
        QOSAddSocketToFlow(
            guard.0,
            udp_raw,
            Some(addr_ptr),
            QOSTrafficTypeVoice,
            Some(QOS_NON_ADAPTIVE_FLOW),
            &raw mut udp_flow_id,
        )
    };
    if udp_ok.as_bool() {
        any_flow = true;
    }

    if !any_flow {
        tracing::debug!("qWave QoS flows unavailable for {remote_udp_addr} (optional OS service)");
    }
    Some(guard)
}

fn configure_low_latency_udp_socket(sock: &UdpSocket) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{
            IP_TOS, IPPROTO_IP, SIO_UDP_CONNRESET, SO_RCVBUF, SO_SNDBUF, SOCKET, SOL_SOCKET,
            WSAIoctl, setsockopt,
        };
        let raw = SOCKET(sock.as_raw_socket() as usize);
        let buf_bytes = 262_144i32.to_ne_bytes();
        // DSCP EF (46 << 2 = 0xB8) signals WMM AC_VO low-latency voice/realtime queuing.
        let dscp_ef = 0xB8i32.to_ne_bytes();
        let disable_connreset: i32 = 0;
        let mut bytes_returned: u32 = 0;
        // SAFETY: `raw` is an open UDP socket for the lifetime of `sock`, and option buffers match C ABI.
        unsafe {
            let _ = setsockopt(raw, SOL_SOCKET, SO_SNDBUF, Some(&buf_bytes));
            let _ = setsockopt(raw, SOL_SOCKET, SO_RCVBUF, Some(&buf_bytes));
            let _ = setsockopt(raw, IPPROTO_IP.0, IP_TOS, Some(&dscp_ef));
            let _ = WSAIoctl(
                raw,
                SIO_UDP_CONNRESET,
                Some((&raw const disable_connreset).cast()),
                std::mem::size_of::<i32>() as u32,
                None,
                0,
                &raw mut bytes_returned,
                None,
                None,
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = sock;
}

fn extract_remote_static(hs: &snow::HandshakeState) -> Result<[u8; 32], TransportError> {
    let slice = hs
        .get_remote_static()
        .ok_or_else(|| TransportError::Encryption("missing remote static key".into()))?;
    slice
        .try_into()
        .map_err(|_| TransportError::Encryption("remote static key length != 32".into()))
}
