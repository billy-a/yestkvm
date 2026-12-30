use crate::{
    DiscoveryError, DiscoveryEvent, MDNS_SERVICE_TYPE, NetworkProfileStatus, PeerDiscovery,
    PeerEndpoint, current_network_profile,
};
use kvm_core::PeerId;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// Parses a 64-character hexadecimal [`PeerId`] string.
pub fn parse_peer_id_hex(hex: &str) -> Option<PeerId> {
    // Also guards the slicing below: other text could have a character across two bytes.
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (i, slot) in bytes.iter_mut().enumerate() {
        let chunk = &hex[i * 2..i * 2 + 2];
        *slot = u8::from_str_radix(chunk, 16).ok()?;
    }
    Some(PeerId::from_bytes(bytes))
}

/// Automatic mDNS discovery (`mdns-sd`) with manual IP/hostname fallback for cross-VLAN setups.
pub struct MdnsPeerDiscovery {
    local_peer_id: PeerId,
    daemon: Option<ServiceDaemon>,
    service_fullname: Option<String>,
    events_tx: Option<flume::Sender<DiscoveryEvent>>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl MdnsPeerDiscovery {
    pub fn new(local_peer_id: PeerId) -> Self {
        Self {
            local_peer_id,
            daemon: None,
            service_fullname: None,
            events_tx: None,
            stop_flag: Arc::new(AtomicBool::new(false)),
            worker: None,
        }
    }
}

impl Drop for MdnsPeerDiscovery {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl PeerDiscovery for MdnsPeerDiscovery {
    fn start(
        &mut self,
        local_name: &str,
        control_port: u16,
        datagram_port: u16,
    ) -> Result<flume::Receiver<DiscoveryEvent>, DiscoveryError> {
        if self.daemon.is_some() {
            return Err(DiscoveryError::Backend(
                "mDNS discovery already started".into(),
            ));
        }

        let (events_tx, events_rx) = flume::unbounded();
        let profile: NetworkProfileStatus = current_network_profile();
        let _ = events_tx.send(DiscoveryEvent::NetworkProfileChanged(profile));

        let daemon = ServiceDaemon::new()
            .map_err(|e| DiscoveryError::Backend(format!("mdns-sd start failed: {e}")))?;

        let peer_hex = self.local_peer_id.to_string();
        let short = self.local_peer_id.short_hex();
        let instance_name = format!("{local_name}-{short}");
        let host_label: String = instance_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let host_name = format!("{host_label}.local.");

        let udp_port_str = datagram_port.to_string();
        let props = [
            ("peer_id", peer_hex.as_str()),
            ("udp_port", udp_port_str.as_str()),
            ("name", local_name),
            ("proto", "1"),
        ];

        let service_info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &instance_name,
            &host_name,
            "",
            control_port,
            &props[..],
        )
        .map_err(|e| DiscoveryError::Backend(format!("invalid mDNS ServiceInfo: {e}")))?
        .enable_addr_auto();

        let fullname = service_info.get_fullname().to_string();
        daemon
            .register(service_info)
            .map_err(|e| DiscoveryError::Backend(format!("mDNS register failed: {e}")))?;

        let browse_rx = daemon
            .browse(MDNS_SERVICE_TYPE)
            .map_err(|e| DiscoveryError::Backend(format!("mDNS browse failed: {e}")))?;

        self.stop_flag.store(false, Ordering::Release);
        let stop_flag = Arc::clone(&self.stop_flag);
        let local_id = self.local_peer_id;
        let tx = events_tx.clone();

        let worker = std::thread::Builder::new()
            .name("yestkvm-mdns-browse".into())
            .spawn(move || {
                let mut known_services: HashMap<String, PeerId> = HashMap::new();
                while !stop_flag.load(Ordering::Acquire) {
                    match browse_rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(ServiceEvent::ServiceResolved(info)) => {
                            let Some(peer_hex) = info.get_property_val_str("peer_id") else {
                                continue;
                            };
                            let Some(peer_id) = parse_peer_id_hex(peer_hex) else {
                                continue;
                            };
                            if peer_id == local_id {
                                continue;
                            }
                            let udp_port = info
                                .get_property_val_str("udp_port")
                                .and_then(|s| s.parse::<u16>().ok())
                                .unwrap_or(info.get_port().saturating_add(1));
                            let display_name = kvm_core::tidy_name(
                                info.get_property_val_str("name")
                                    .unwrap_or_else(|| info.get_hostname()),
                            );

                            let control_port = info.get_port();
                            // Yest KVM listens on IPv4 only. A PC that was found over IPv6 is
                            // announced again once its IPv4 address is known.
                            let addrs: Vec<SocketAddr> = info
                                .get_addresses()
                                .iter()
                                .filter(|addr| addr.is_ipv4())
                                .map(|addr| SocketAddr::new(addr.to_ip_addr(), control_port))
                                .collect();

                            if addrs.is_empty() {
                                continue;
                            }

                            known_services.insert(info.get_fullname().to_string(), peer_id);
                            let _ = tx.send(DiscoveryEvent::PeerFound(PeerEndpoint {
                                peer_id,
                                display_name,
                                addrs,
                                control_port,
                                datagram_port: udp_port,
                                discovered_via_mdns: true,
                            }));
                        }
                        Ok(ServiceEvent::ServiceRemoved(_ty, fullname)) => {
                            if let Some(peer_id) = known_services.remove(&fullname) {
                                let _ = tx.send(DiscoveryEvent::PeerRemoved(peer_id));
                            }
                        }
                        Ok(_) => {}
                        Err(flume::RecvTimeoutError::Timeout) => {}
                        Err(flume::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .map_err(|e| DiscoveryError::Backend(format!("spawn mDNS browse thread: {e}")))?;

        self.daemon = Some(daemon);
        self.service_fullname = Some(fullname);
        self.events_tx = Some(events_tx);
        self.worker = Some(worker);
        Ok(events_rx)
    }

    fn add_manual_endpoint(&mut self, host_or_ip: &str, port: u16) -> Result<(), DiscoveryError> {
        let addrs: Vec<SocketAddr> = (host_or_ip, port)
            .to_socket_addrs()
            .map_err(|e| DiscoveryError::Backend(format!("resolve manual endpoint: {e}")))?
            .collect();
        if addrs.is_empty() {
            return Err(DiscoveryError::Backend(format!(
                "no addresses resolved for {host_or_ip}:{port}"
            )));
        }

        if let Some(tx) = &self.events_tx {
            let _ = tx.send(DiscoveryEvent::PeerFound(PeerEndpoint {
                // Authenticated peer ID is established via Noise handshake upon connecting.
                peer_id: PeerId::from_bytes([0u8; 32]),
                display_name: host_or_ip.to_string(),
                addrs,
                control_port: port,
                datagram_port: port.saturating_add(1),
                discovered_via_mdns: false,
            }));
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<(), DiscoveryError> {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(daemon) = self.daemon.take() {
            if let Some(fullname) = self.service_fullname.take() {
                let _ = daemon.unregister(&fullname);
            }
            let _ = daemon.shutdown();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.events_tx = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_announced_id_can_be_anything() {
        let good = "ab".repeat(32);
        assert_eq!(parse_peer_id_hex(&good).unwrap().as_bytes(), &[0xAB; 32]);
        for bad in [
            "",
            "ab",
            // 64 bytes each, the first with characters across two of the 2-byte steps.
            &format!("a{}", "\u{20ac}".repeat(21)),
            &"+f".repeat(32),
            &"zz".repeat(32),
        ] {
            assert!(parse_peer_id_hex(bad).is_none(), "{bad}");
        }
    }
}
