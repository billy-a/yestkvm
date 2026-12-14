use crate::crypto::{
    StaticKeypair, UdpCipher, random_bytes_32, read_encrypted_payload, read_handshake_frame,
    write_encrypted_payload, write_handshake_frame,
};
use crate::messages::{
    ControlMessage, ControlPriority, FastDatagram, HANDSHAKE_MODE_IK_PINNED,
    HANDSHAKE_MODE_XX_PAIRING, NOISE_PATTERN_PAIRING, NOISE_PATTERN_SESSION, PROTOCOL_VERSION,
    ProtoError, ReplayGuard,
};
use crate::transport::{TransportError, TransportSession};
use kvm_core::{LockFreeDeltaCoalescer, NetworkQuality, PeerId};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

/// Callback deciding whether to trust a new peer during 6-digit TOFU pairing.
pub type TofuVerifier = Arc<dyn Fn(&[u8; 32], &[u8; 32]) -> bool + Send + Sync>;

/// Predicate checking whether an authenticated peer identity is already pinned.
pub type PinnedPeerPredicate = Arc<dyn Fn(&PeerId) -> bool + Send + Sync>;

/// Policy callback deciding whether to accept an authenticated peer after Noise key exchange.
#[derive(Clone)]
pub enum PeerAuthPolicy {
    /// Trust On First Use pairing: receives `(local_pubkey, remote_pubkey)` so caller can
    /// derive/display the 6-digit confirmation code and approve or reject.
    TofuPairing(TofuVerifier),
    /// Reconnects only if the remote static [`PeerId`] is already pinned.
    PinnedOnly(PinnedPeerPredicate),
}

impl PeerAuthPolicy {
    fn authorize(&self, local_pub: &[u8; 32], remote_pub: &[u8; 32]) -> bool {
        match self {
            Self::TofuPairing(f) => f(local_pub, remote_pub),
            Self::PinnedOnly(f) => f(&PeerId::from_bytes(*remote_pub)),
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
            watchdog_timeout: Duration::from_millis(2000),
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

/// Listener accepting incoming encrypted KVM connections (`Noise_XX` pairing & `Noise_IK` pinned).
pub struct HybridListener {
    tcp_listener: TcpListener,
    udp_bind_addr: SocketAddr,
    local_keypair: StaticKeypair,
    display_name: String,
    config: HybridConfig,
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
        })
    }

    pub fn local_tcp_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.tcp_listener.local_addr()?)
    }

    pub fn udp_bind_addr(&self) -> SocketAddr {
        self.udp_bind_addr
    }

    /// Accepts and authenticates one incoming peer connection.
    pub async fn accept(&self, policy: PeerAuthPolicy) -> Result<HybridSession, TransportError> {
        let (mut stream, remote_addr) = self.tcp_listener.accept().await?;
        stream.set_nodelay(true)?;

        let mut preamble = [0u8; 2];
        stream.read_exact(&mut preamble).await?;
        if preamble[0] != PROTOCOL_VERSION {
            return Err(TransportError::Encryption(format!(
                "unsupported protocol version {}",
                preamble[0]
            )));
        }

        let (mut hs, is_ik) = match preamble[1] {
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
        let msg1 = read_handshake_frame(&mut stream).await?;
        hs.read_message(&msg1, &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise handshake msg1: {e}")))?;

        if is_ik {
            let remote_static = extract_remote_static(&hs)?;
            if !policy.authorize(&self.local_keypair.public, &remote_static) {
                return Err(TransportError::Encryption(
                    "peer static key is not pinned".into(),
                ));
            }
        }

        // Message 2: responder -> initiator
        let len = hs
            .write_message(&[], &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise handshake msg2: {e}")))?;
        write_handshake_frame(&mut stream, &scratch[..len]).await?;

        if !is_ik {
            // Message 3 for XX: initiator -> responder
            let msg3 = read_handshake_frame(&mut stream).await?;
            hs.read_message(&msg3, &mut scratch)
                .map_err(|e| TransportError::Encryption(format!("Noise handshake msg3: {e}")))?;
        }

        let remote_pub = extract_remote_static(&hs)?;
        if !is_ik && !policy.authorize(&self.local_keypair.public, &remote_pub) {
            return Err(TransportError::Encryption(
                "TOFU pairing rejected by user policy".into(),
            ));
        }

        let handshake_hash = hs.get_handshake_hash().to_vec();
        let transport = hs
            .into_transport_mode()
            .map_err(|e| TransportError::Encryption(format!("Noise transport mode: {e}")))?;
        let transport_mutex = Arc::new(Mutex::new(transport));

        let (mut tcp_read, mut tcp_write) = stream.into_split();
        let remote_setup_bytes = read_encrypted_payload(&mut tcp_read, &transport_mutex).await?;
        let remote_setup: SessionSetup = postcard::from_bytes(&remote_setup_bytes)
            .map_err(|e| ProtoError::Serialization(e.to_string()))?;
        let udp_secret = remote_setup.udp_secret.ok_or_else(|| {
            TransportError::Encryption("initiator omitted UDP session secret".into())
        })?;

        let udp_socket = bind_udp_socket(self.udp_bind_addr, remote_addr.ip()).await?;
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
        Ok(HybridSession::spawn_tasks(
            PeerId::from_bytes(remote_pub),
            remote_setup.display_name,
            remote_udp_addr,
            udp_socket,
            &handshake_hash,
            &udp_secret,
            false,
            transport_mutex,
            tcp_read,
            tcp_write,
            self.config,
        ))
    }
}

/// Active encrypted hybrid UDP+TCP session with a single paired peer.
pub struct HybridSession {
    peer_id: PeerId,
    peer_name: String,
    remote_udp_addr: SocketAddr,
    udp_socket: Arc<UdpSocket>,
    udp_tx_cipher: Arc<UdpCipher>,
    critical_tx: mpsc::Sender<ControlMessage>,
    normal_tx: mpsc::Sender<ControlMessage>,
    bulk_tx: mpsc::Sender<ControlMessage>,
    events_rx: flume::Receiver<SessionEvent>,
    closed: Arc<AtomicBool>,
    shutdown: Arc<Notify>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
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
        // Msg 1: -> e
        let len = hs
            .write_message(&[], &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise msg1: {e}")))?;
        write_handshake_frame(&mut stream, &scratch[..len]).await?;

        // Msg 2: <- e, ee, s, es
        let msg2 = read_handshake_frame(&mut stream).await?;
        hs.read_message(&msg2, &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise msg2: {e}")))?;

        let remote_pub = extract_remote_static(&hs)?;
        if !policy.authorize(&local_keypair.public, &remote_pub) {
            return Err(TransportError::Encryption(
                "TOFU pairing rejected on initiator".into(),
            ));
        }

        // Msg 3: -> s, se
        let len = hs
            .write_message(&[], &mut scratch)
            .map_err(|e| TransportError::Encryption(format!("Noise msg3: {e}")))?;
        write_handshake_frame(&mut stream, &scratch[..len]).await?;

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
        let mut stream = TcpStream::connect(tcp_addr).await?;
        stream.set_nodelay(true)?;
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

        let msg2 = read_handshake_frame(&mut stream).await?;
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

    pub fn events(&self) -> &flume::Receiver<SessionEvent> {
        &self.events_rx
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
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
        handshake_hash: &[u8],
        udp_secret: &[u8; 32],
        is_initiator: bool,
        transport: Arc<Mutex<snow::TransportState>>,
        mut tcp_read: tokio::net::tcp::OwnedReadHalf,
        mut tcp_write: tokio::net::tcp::OwnedWriteHalf,
        config: HybridConfig,
    ) -> Self {
        let (udp_tx_cipher, udp_rx_cipher) =
            UdpCipher::derive_directional_pair(handshake_hash, udp_secret, is_initiator);
        let udp_tx_cipher = Arc::new(udp_tx_cipher);
        let udp_rx_cipher = Arc::new(udp_rx_cipher);

        let (critical_tx, mut critical_rx) = mpsc::channel::<ControlMessage>(512);
        let (normal_tx, mut normal_rx) = mpsc::channel::<ControlMessage>(256);
        let (bulk_tx, mut bulk_rx) = mpsc::channel::<ControlMessage>(256);
        let (events_tx, events_rx) = flume::unbounded();

        let closed = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(Notify::new());
        let last_rx_ms = Arc::new(AtomicU64::new(0));
        let start_instant = Instant::now();

        let disconnect = |tx: &flume::Sender<SessionEvent>,
                          closed_flag: &AtomicBool,
                          notify: &Notify,
                          reason: String| {
            if !closed_flag.swap(true, Ordering::AcqRel) {
                let _ = tx.send(SessionEvent::Disconnected(reason));
                notify.notify_waiters();
            }
        };

        // 1. Priority-biased TCP writer task (Critical > Normal > Bulk)
        let write_transport = Arc::clone(&transport);
        let write_events = events_tx.clone();
        let write_closed = Arc::clone(&closed);
        let write_shutdown = Arc::clone(&shutdown);
        let writer_handle = tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    () = write_shutdown.notified() => break,
                    Some(m) = critical_rx.recv() => m,
                    Some(m) = normal_rx.recv() => m,
                    Some(m) = bulk_rx.recv() => m,
                    else => break,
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
                if let Err(e) =
                    write_encrypted_payload(&mut tcp_write, &write_transport, &bytes).await
                {
                    disconnect(
                        &write_events,
                        &write_closed,
                        &write_shutdown,
                        format!("TCP write closed: {e}"),
                    );
                    break;
                }
            }
        });

        // 2. TCP reader task
        let read_transport = Arc::clone(&transport);
        let read_events = events_tx.clone();
        let read_closed = Arc::clone(&closed);
        let read_shutdown = Arc::clone(&shutdown);
        let read_last_ms = Arc::clone(&last_rx_ms);
        let reader_handle = tokio::spawn(async move {
            loop {
                let payload = tokio::select! {
                    () = read_shutdown.notified() => break,
                    res = read_encrypted_payload(&mut tcp_read, &read_transport) => match res {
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

                match postcard::from_bytes::<ControlMessage>(&payload) {
                    Ok(ControlMessage::Heartbeat { .. }) => {}
                    Ok(msg) => {
                        if read_events.send(SessionEvent::Control(msg)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        disconnect(
                            &read_events,
                            &read_closed,
                            &read_shutdown,
                            format!("control decode error: {e}"),
                        );
                        break;
                    }
                }
            }
        });

        // 3. UDP receiver task with ReplayGuard + Windows WSAECONNRESET tolerance
        let udp_rx_sock = Arc::clone(&udp_socket);
        let udp_events = events_tx.clone();
        let udp_shutdown = Arc::clone(&shutdown);
        let udp_last_ms = Arc::clone(&last_rx_ms);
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

        // 4. Heartbeat & watchdog task
        let hb_tx = critical_tx.clone();
        let hb_events = events_tx;
        let hb_closed = Arc::clone(&closed);
        let hb_shutdown = Arc::clone(&shutdown);
        let hb_last_ms = Arc::clone(&last_rx_ms);
        let hb_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(config.heartbeat_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let timeout_ms = config.watchdog_timeout.as_millis() as u64;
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
                        let _ = hb_tx.try_send(ControlMessage::Heartbeat { timestamp_ms: now_ms });
                    }
                }
            }
        });

        Self {
            peer_id,
            peer_name,
            remote_udp_addr,
            udp_socket,
            udp_tx_cipher,
            critical_tx,
            normal_tx,
            bulk_tx,
            events_rx,
            closed,
            shutdown,
            tasks: Mutex::new(vec![writer_handle, reader_handle, udp_handle, hb_handle]),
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
            Ok(_) => Ok(()),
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
}

/// Adaptive background drain pumping coalesced `(dx, dy)` mouse deltas over UDP.
pub struct CoalescerPump {
    coalescer: Arc<LockFreeDeltaCoalescer>,
    session: Arc<dyn TransportSession>,
    next_seq: AtomicU64,
}

impl CoalescerPump {
    pub fn new(coalescer: Arc<LockFreeDeltaCoalescer>, session: Arc<dyn TransportSession>) -> Self {
        Self {
            coalescer,
            session,
            next_seq: AtomicU64::new(1),
        }
    }

    /// Zero-wait flush called immediately before discrete clicks, scroll, or keyboard events.
    pub fn flush_now(&self) -> Result<bool, TransportError> {
        let drained = self.coalescer.drain();
        if drained.dx == 0 && drained.dy == 0 {
            return Ok(false);
        }
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        self.session.send_fast_datagram(FastDatagram {
            seq,
            dx: drained.dx,
            dy: drained.dy,
        })?;
        Ok(true)
    }

    /// Spawns the periodic adaptive drain task calibrated by `quality` (1ms / 2ms / 4ms).
    pub fn spawn(
        self: &Arc<Self>,
        quality: NetworkQuality,
        stop: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        let pump = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(quality.flush_interval());
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while !stop.load(Ordering::Acquire) {
                ticker.tick().await;
                if let Err(TransportError::Disconnected) = pump.flush_now() {
                    break;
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

    let (mut tcp_read, mut tcp_write) = stream.into_split();
    write_encrypted_payload(&mut tcp_write, &transport_mutex, &setup_bytes).await?;

    let ack_bytes = read_encrypted_payload(&mut tcp_read, &transport_mutex).await?;
    let ack: SessionSetup =
        postcard::from_bytes(&ack_bytes).map_err(|e| ProtoError::Serialization(e.to_string()))?;

    let remote_udp_addr = SocketAddr::new(remote_ip, ack.udp_port);
    Ok(HybridSession::spawn_tasks(
        PeerId::from_bytes(remote_pub),
        ack.display_name,
        remote_udp_addr,
        udp_socket,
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
    Ok(Arc::new(UdpSocket::bind(bind_addr).await?))
}

fn extract_remote_static(hs: &snow::HandshakeState) -> Result<[u8; 32], TransportError> {
    let slice = hs
        .get_remote_static()
        .ok_or_else(|| TransportError::Encryption("missing remote static key".into()))?;
    slice
        .try_into()
        .map_err(|_| TransportError::Encryption("remote static key length != 32".into()))
}
