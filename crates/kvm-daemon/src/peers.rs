//! Which PCs to connect to, and at which edge each one is.

use kvm_core::{PeerId, ScreenEdge, WakeAdapter};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::Duration;

/// One for each edge of the screen.
pub const MAX_PEERS: usize = 4;

const EDGES: [ScreenEdge; MAX_PEERS] = [
    ScreenEdge::Right,
    ScreenEdge::Left,
    ScreenEdge::Top,
    ScreenEdge::Bottom,
];

/// A PC to connect to again, also after a restart of Yest KVM.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LastPeer {
    pub peer_id: PeerId,
    pub addr: SocketAddr,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerBook {
    /// PCs that were connected and that the user did not disconnect.
    #[serde(default)]
    pub known: Vec<LastPeer>,
    #[serde(default)]
    edges: Vec<(PeerId, ScreenEdge)>,
    #[serde(default)]
    wake: Vec<(PeerId, Vec<WakeAdapter>)>,
}

impl PeerBook {
    pub fn remember(&mut self, peer_id: PeerId, addr: SocketAddr) {
        self.forget(peer_id);
        self.known.push(LastPeer { peer_id, addr });
    }

    /// After a disconnect by the user, on either PC: no reconnecting until someone asks for it.
    pub fn forget(&mut self, peer_id: PeerId) {
        self.known.retain(|p| p.peer_id != peer_id);
    }

    pub fn wants(&self, peer_id: PeerId) -> bool {
        self.known.iter().any(|p| p.peer_id == peer_id)
    }

    /// Where to reconnect. Every second attempt uses the address the PC announces now, because
    /// its address may have changed.
    pub fn target(
        &self,
        peer_id: PeerId,
        attempt: u32,
        announced: Option<SocketAddr>,
    ) -> Option<SocketAddr> {
        let saved = self.known.iter().find(|p| p.peer_id == peer_id)?.addr;
        Some(announced.filter(|_| attempt % 2 == 1).unwrap_or(saved))
    }

    pub fn edge(&self, peer_id: PeerId) -> Option<ScreenEdge> {
        let (_, edge) = self.edges.iter().find(|(id, _)| *id == peer_id)?;
        Some(*edge)
    }

    /// How to wake a paired PC. Nothing for one that never said it.
    pub fn wake_adapters(&self, peer_id: PeerId) -> &[WakeAdapter] {
        let found = self.wake.iter().find(|(id, _)| *id == peer_id);
        found.map_or(&[], |(_, adapters)| adapters)
    }

    pub fn set_wake_adapters(&mut self, peer_id: PeerId, mut adapters: Vec<WakeAdapter>) {
        adapters.truncate(8);
        self.wake.retain(|(id, _)| *id != peer_id);
        if !adapters.is_empty() {
            self.wake.push((peer_id, adapters));
        }
    }

    pub fn set_edge(&mut self, peer_id: PeerId, edge: ScreenEdge) {
        self.edges.retain(|(id, _)| *id != peer_id);
        self.edges.push((peer_id, edge));
    }
}

/// An edge that none of the other PCs is at.
pub fn free_edge(taken: &[ScreenEdge]) -> Option<ScreenEdge> {
    EDGES.into_iter().find(|edge| !taken.contains(edge))
}

/// Whether a new session with a PC takes the place of the one that is running. Two PCs that
/// connect to each other at the same moment get two sessions, and must keep the same one.
pub fn replaces(new_dialed_by: PeerId, old_dialed_by: PeerId, age: Duration) -> bool {
    const SAME_MOMENT: Duration = Duration::from_secs(5);
    age > SAME_MOMENT || new_dialed_by.as_bytes() <= old_dialed_by.as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOW: PeerId = PeerId::from_bytes([1; 32]);
    const HIGH: PeerId = PeerId::from_bytes([9; 32]);

    #[test]
    fn reconnecting_tries_the_saved_and_the_announced_address_until_a_disconnect() {
        let saved: SocketAddr = "192.168.1.5:24800".parse().unwrap();
        let announced = "192.168.1.77:24800".parse().ok();
        let mut book = PeerBook::default();
        assert_eq!(book.target(HIGH, 0, None), None);
        book.remember(LOW, saved);
        book.remember(HIGH, saved);
        assert_eq!(book.target(HIGH, 1, None), Some(saved), "not announced yet");
        assert_eq!(book.target(HIGH, 0, announced), Some(saved));
        assert_eq!(book.target(HIGH, 1, announced), announced);
        book.forget(HIGH);
        assert_eq!(book.target(HIGH, 0, announced), None);
        assert!(!book.wants(HIGH), "would connect again at the next start");
        assert!(book.wants(LOW), "only that PC was disconnected");
    }

    #[test]
    fn every_pc_keeps_its_own_edge() {
        let mut book = PeerBook::default();
        book.set_edge(LOW, ScreenEdge::Right);
        book.set_edge(HIGH, ScreenEdge::Left);
        book.set_edge(LOW, ScreenEdge::Top);
        assert_eq!(book.edge(LOW), Some(ScreenEdge::Top));
        assert_eq!(book.edge(HIGH), Some(ScreenEdge::Left));
        assert_eq!(free_edge(&[ScreenEdge::Right]), Some(ScreenEdge::Left));
        assert_eq!(free_edge(&EDGES), None);
    }

    #[test]
    fn a_pc_can_be_woken_until_it_is_unpaired() {
        let adapter = WakeAdapter {
            address: [2, 0, 0, 0, 0, 1],
            ready: true,
        };
        let mut book = PeerBook::default();
        book.set_wake_adapters(LOW, vec![adapter; 100]);
        book.set_wake_adapters(HIGH, vec![adapter]);
        assert_eq!(
            book.wake_adapters(LOW).len(),
            8,
            "a peer can't fill the settings file"
        );
        book.forget(HIGH);
        assert_eq!(
            book.wake_adapters(HIGH),
            [adapter],
            "a disconnect does not matter"
        );
        book.set_wake_adapters(HIGH, Vec::new());
        assert_eq!(book.wake_adapters(HIGH), []);

        let text = serde_json::to_string(&book).unwrap();
        assert_eq!(serde_json::from_str::<PeerBook>(&text).unwrap(), book);
    }

    #[test]
    fn both_pcs_keep_the_same_one_of_two_sessions() {
        let now = Duration::from_millis(200);
        // The sessions can arrive in either order. The one LOW dialed stays.
        assert!(replaces(LOW, HIGH, now));
        assert!(!replaces(HIGH, LOW, now));
        // Later on a new one means that the old one is dead.
        assert!(replaces(HIGH, LOW, Duration::from_secs(60)));
        assert!(replaces(LOW, LOW, now), "dialed again");
    }
}
