//! Wake-on-LAN: starts a PC that is asleep by naming its network adapter in a broadcast.

use kvm_core::WakeAdapter;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};

/// Six times 0xFF, then the address of the adapter sixteen times.
fn magic_packet(address: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xFF; 102];
    packet[6..].as_chunks_mut().0.fill(address);
    packet
}

/// Asks the adapters to start their PC. `from` are the addresses of this PC: a broadcast only goes
/// out on the network of the address it is sent from.
pub fn wake(adapters: &[WakeAdapter], from: &[Ipv4Addr]) -> io::Result<()> {
    let mut result = Err(io::Error::other("this PC has no network"));
    for own in from {
        let sent = UdpSocket::bind((*own, 0)).and_then(|socket| {
            socket.set_broadcast(true)?;
            for adapter in adapters {
                socket.send_to(&magic_packet(adapter.address), (Ipv4Addr::BROADCAST, 9))?;
            }
            Ok(())
        });
        if sent.is_ok() || result.is_err() {
            result = sent;
        }
    }
    result
}

/// The network adapters of this PC that another one could wake it through.
#[cfg(target_os = "windows")]
pub fn own_adapters() -> Vec<WakeAdapter> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, MIB_IF_ROW2,
        MIB_IF_TABLE2,
    };
    use windows::Win32::NetworkManagement::Ndis::MediaConnectStateConnected;

    const HARDWARE: u8 = 1;
    const FILTER: u8 = 2;
    let is_real = |row: &&MIB_IF_ROW2| {
        let flags = row.InterfaceAndOperStatusFlags._bitfield;
        flags & (HARDWARE | FILTER) == HARDWARE
            && matches!(row.Type, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211)
            && row.PhysicalAddressLength == 6
    };
    let armed = devices_that_wake();
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: Windows allocates the table, which is read within its length and then freed.
    unsafe {
        if GetIfTable2(&raw mut table) != ERROR_SUCCESS {
            return Vec::new();
        }
        let first = (&raw const (*table).Table).cast::<MIB_IF_ROW2>();
        let rows = std::slice::from_raw_parts(first, (*table).NumEntries as usize);
        let found = rows.iter().filter(is_real).map(|row| WakeAdapter {
            address: std::array::from_fn(|i| row.PhysicalAddress[i]),
            ready: row.MediaConnectState == MediaConnectStateConnected
                && armed.contains(&text(&row.Description)),
        });
        let found = found.collect();
        FreeMibTable(table.cast());
        found
    }
}

#[cfg(not(target_os = "windows"))]
pub fn own_adapters() -> Vec<WakeAdapter> {
    Vec::new()
}

#[cfg(target_os = "windows")]
fn text(wide: &[u16]) -> String {
    let len = wide.iter().position(|c| *c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}

/// Names of the devices that Windows allows to wake this PC, like `powercfg /devicequery
/// wake_armed`.
#[cfg(target_os = "windows")]
fn devices_that_wake() -> Vec<String> {
    use windows::Win32::System::Power::{
        DEVICEPOWER_FILTER_DEVICES_PRESENT, DEVICEPOWER_FILTER_WAKEENABLED, DevicePowerEnumDevices,
    };
    let flags = DEVICEPOWER_FILTER_DEVICES_PRESENT | DEVICEPOWER_FILTER_WAKEENABLED;
    let mut names = Vec::new();
    for index in 0..64 {
        let mut name = [0u16; 512];
        let mut size = std::mem::size_of_val(&name) as u32;
        // SAFETY: The buffer is as large as `size` says.
        let found = unsafe {
            DevicePowerEnumDevices(
                index,
                flags,
                0,
                Some(name.as_mut_ptr().cast()),
                &raw mut size,
            )
        };
        if found == 0 {
            break;
        }
        names.push(text(&name));
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_packet_names_the_adapter_sixteen_times() {
        let packet = magic_packet([1, 2, 3, 4, 5, 6]);
        assert_eq!(packet[..6], [0xFF; 6]);
        assert!(packet[6..].chunks(6).all(|c| c == [1, 2, 3, 4, 5, 6]));
        assert_eq!(packet[6..].len(), 16 * 6);
    }

    #[test]
    fn one_network_that_works_is_enough() {
        let adapters = [WakeAdapter {
            address: [2, 0, 0, 0, 0, 1],
            ready: true,
        }];
        // Not an address of this PC, so it can't be sent from there.
        let foreign = Ipv4Addr::new(203, 0, 113, 7);
        assert!(wake(&adapters, &[foreign]).is_err());
        assert!(wake(&adapters, &[]).is_err());
        assert!(wake(&adapters, &[foreign, Ipv4Addr::LOCALHOST]).is_ok());
        assert!(wake(&adapters, &[Ipv4Addr::LOCALHOST, foreign]).is_ok());
    }

    /// `cargo test -p kvm-discovery -- --ignored --nocapture this_pc`
    #[test]
    #[ignore = "reads the network adapters of this PC"]
    #[cfg(target_os = "windows")]
    fn the_adapters_of_this_pc() {
        println!("may wake it: {:?}", devices_that_wake());
        let started = std::time::Instant::now();
        let adapters = own_adapters();
        println!("{} adapters, took {:?}", adapters.len(), started.elapsed());
        for adapter in adapters {
            println!("ready: {}", adapter.ready);
        }
    }
}
