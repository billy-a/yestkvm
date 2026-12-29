//! Whether the microphone and gamepads of this PC can be shared, and what is in the way. Both PCs
//! count: this one needs the device, and the other one the driver that shows it to its programs.

use crate::ConnectedPeer;
use kvm_core::DeviceDrivers;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum LocalMicrophone {
    #[default]
    Missing,
    Found(String),
    /// The default microphone is the end of the virtual cable. It only has what another PC sent.
    OnlyVirtual(String),
}

/// What this PC has to share, and which drivers it has for the devices of others.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalDevices {
    pub microphone: LocalMicrophone,
    pub gamepads: u8,
    pub drivers: DeviceDrivers,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Check {
    Ok,
    /// Worth knowing, but nothing is broken.
    Note,
    Missing,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Sharing {
    /// Turning it on would do something now.
    pub possible: bool,
    pub checks: Vec<(Check, String)>,
}

impl Sharing {
    pub fn of_microphone(local: &LocalDevices, peers: &[ConnectedPeer]) -> Self {
        let here = match &local.microphone {
            LocalMicrophone::Found(name) => (Check::Ok, format!("This PC: {name}")),
            LocalMicrophone::Missing => (Check::Missing, "This PC: no microphone found".into()),
            LocalMicrophone::OnlyVirtual(name) => (
                Check::Missing,
                format!(
                    "This PC: the default microphone is {name}, which is not a real one. Pick \
                     another in the sound settings of Windows"
                ),
            ),
        };
        Self::new(here, peers, "VB-CABLE", "Receive a microphone", |d| {
            d.microphone
        })
    }

    pub fn of_gamepads(local: &LocalDevices, peers: &[ConnectedPeer]) -> Self {
        let here = match local.gamepads {
            0 => (
                Check::Note,
                "This PC: no gamepad plugged in yet".to_string(),
            ),
            1 => (Check::Ok, "This PC: 1 gamepad".into()),
            n => (Check::Ok, format!("This PC: {n} gamepads")),
        };
        Self::new(here, peers, "ViGEmBus", "Receive gamepads", |d| d.gamepad)
    }

    fn new(
        here: (Check, String),
        peers: &[ConnectedPeer],
        driver: &str,
        setting: &str,
        has: fn(DeviceDrivers) -> bool,
    ) -> Self {
        let mut checks = vec![here];
        if peers.is_empty() {
            checks.push((Check::Missing, "Connect to another PC first".into()));
        }
        checks.extend(peers.iter().map(|peer| {
            let name = &peer.display_name;
            match peer.drivers.map(has) {
                Some(true) => (Check::Ok, format!("{name}: {driver} is installed")),
                Some(false) => (
                    Check::Missing,
                    format!("{name}: {driver} is missing. Click Install there, next to {setting}"),
                ),
                None => (
                    Check::Missing,
                    format!("{name}: update Yest KVM there first"),
                ),
            }
        }));
        // Several PCs: one that can take it is enough.
        let someone_ready = peers.iter().any(|p| p.drivers.is_some_and(has));
        Self {
            possible: checks[0].0 != Check::Missing && someone_ready,
            checks,
        }
    }

    /// Why it can't be turned on.
    pub fn problem(&self) -> Option<String> {
        if self.possible {
            return None;
        }
        let missing = self.checks.iter().filter(|(c, _)| *c == Check::Missing);
        let texts: Vec<&str> = missing.map(|(_, text)| text.as_str()).collect();
        Some(format!("{}.", texts.join(". ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_core::PeerId;

    fn peer(name: &str, drivers: Option<DeviceDrivers>) -> ConnectedPeer {
        ConnectedPeer {
            peer_id: PeerId::from_bytes([1; 32]),
            display_name: name.into(),
            edge: None,
            main: true,
            controlled: false,
            drivers,
            problem: None,
        }
    }

    const BOTH: DeviceDrivers = DeviceDrivers {
        microphone: true,
        gamepad: true,
    };

    fn local() -> LocalDevices {
        LocalDevices {
            microphone: LocalMicrophone::Found("Headset".into()),
            ..LocalDevices::default()
        }
    }

    #[test]
    fn a_microphone_needs_the_device_here_and_the_driver_there() {
        let possible = |local: &LocalDevices, peers: &[ConnectedPeer]| {
            let sharing = Sharing::of_microphone(local, peers);
            assert_eq!(sharing.possible, sharing.problem().is_none());
            sharing.possible
        };
        assert!(!possible(&local(), &[]), "not connected");
        assert!(!possible(
            &local(),
            &[peer("B", Some(DeviceDrivers::default()))]
        ));
        assert!(!possible(&local(), &[peer("B", None)]), "too old to tell");
        assert!(possible(&local(), &[peer("B", Some(BOTH))]));
        assert!(!possible(
            &LocalDevices::default(),
            &[peer("B", Some(BOTH))]
        ));
        let virtual_only = LocalDevices {
            microphone: LocalMicrophone::OnlyVirtual("CABLE Output".into()),
            ..local()
        };
        assert!(!possible(&virtual_only, &[peer("B", Some(BOTH))]));
        let two = [peer("B", None), peer("C", Some(BOTH))];
        assert!(possible(&local(), &two), "one of them is enough");
    }

    #[test]
    fn a_gamepad_can_be_plugged_in_later() {
        let sharing = Sharing::of_gamepads(&LocalDevices::default(), &[peer("B", Some(BOTH))]);
        assert!(sharing.possible);
        assert_eq!(sharing.checks[0].0, Check::Note);
        let microphone_only = DeviceDrivers {
            microphone: true,
            gamepad: false,
        };
        let sharing = Sharing::of_gamepads(
            &LocalDevices::default(),
            &[peer("B", Some(microphone_only))],
        );
        assert_eq!(
            sharing.problem().unwrap(),
            "B: ViGEmBus is missing. Click Install there, next to Receive gamepads."
        );
    }
}
