//! Concurrent Windows Wi-Fi Direct P2P ("net-merge") transport manager.
//!
//! Creates an isolated peer-to-peer virtual interface (`Local Area Connection* ...` /
//! `192.168.137.x`) without tearing down either PC's existing Wi-Fi or Ethernet internet
//! connection. Includes upfront hardware capability probing so UI/tray toggles stay disabled
//! whenever either source or target PC lacks Wi-Fi Direct support.

#[cfg(target_os = "windows")]
mod pairing;
mod radio;
pub mod session;
pub mod setup;
#[cfg(target_os = "windows")]
mod wlan;

pub use radio::WifiRadio;

use std::net::IpAddr;

/// Hardware capability probe report for a single PC.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DirectLinkCapability {
    pub supported: bool,
    pub adapter_name: String,
    pub device_name: String,
    pub reason: String,
}

/// Whether `ip` is on a direct link. Windows uses `192.168.137.0/24` for the networks it opens.
pub fn is_p2p_ip(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(ip) if ip.octets()[..3] == [192, 168, 137])
}

/// Builds a concise, accurate human status label for Settings UI & CLI `diag`.
pub fn format_p2p_status_summary(
    connected: bool,
    local: &DirectLinkCapability,
    remote: Option<&DirectLinkCapability>,
    active: bool,
    connecting: Option<&str>,
    active_endpoint: Option<&str>,
) -> String {
    if active {
        if let Some(ep) = active_endpoint.filter(|s| !s.is_empty()) {
            return format!("Linked to {ep}. Your own network stays connected.");
        }
        return "Linked. Your own network stays connected.".into();
    }
    if let Some(progress) = connecting {
        return if progress.is_empty() {
            "Getting the Wi-Fi of both PCs ready...".into()
        } else {
            progress.into()
        };
    }
    if !local.supported {
        return format!("Unavailable on This PC ({})", local.reason);
    }
    if !connected {
        return format!(
            "Ready on this PC ({}). Connect over LAN first to check the other PC.",
            local.adapter_name
        );
    }
    match remote {
        None => "Checking if the other PC supports Wi-Fi Direct...".into(),
        Some(r) if !r.supported => format!("Unsupported on peer ({})", r.reason),
        Some(r) => format!(
            "Ready ({} <-> {})",
            if local.adapter_name.is_empty() {
                "Wi-Fi Direct"
            } else {
                &local.adapter_name
            },
            if r.adapter_name.is_empty() {
                "Peer Wi-Fi Direct"
            } else {
                &r.adapter_name
            }
        ),
    }
}

/// Probes whether this PC has a working Wi-Fi adapter, `VWIFIMP_WFD` driver, and WinRT P2P stack.
pub fn probe_local_p2p_capability(fallback_name: &str) -> DirectLinkCapability {
    #[cfg(target_os = "windows")]
    {
        probe_windows_p2p_capability(fallback_name)
    }
    #[cfg(not(target_os = "windows"))]
    {
        DirectLinkCapability {
            supported: false,
            adapter_name: String::new(),
            device_name: fallback_name.to_string(),
            reason: "Wi-Fi Direct P2P requires Windows 10/11".into(),
        }
    }
}

#[cfg(target_os = "windows")]
fn probe_windows_p2p_capability(fallback_name: &str) -> DirectLinkCapability {
    let name = fallback_name.to_string();
    // Run inside a dedicated MTA worker thread so COM apartment mode on caller never fails with RPC_E_CHANGED_MODE.
    std::thread::Builder::new()
        .name("yestkvm-p2p-probe".into())
        .spawn(move || probe_windows_p2p_mta(&name))
        .ok()
        .and_then(|h| h.join().ok())
        .unwrap_or_else(|| DirectLinkCapability {
            supported: false,
            adapter_name: String::new(),
            device_name: fallback_name.to_string(),
            reason: "Wi-Fi Direct capability probe thread failed".into(),
        })
}

#[cfg(target_os = "windows")]
struct ComMtaThreadGuard(bool);

#[cfg(target_os = "windows")]
impl Drop for ComMtaThreadGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Paired with a successful `CoInitializeEx` call on this exact thread.
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

/// Ensures the current worker thread is in COM MTA while pinning the process MTA via
/// `CoIncrementMTAUsage` so static WinRT `FactoryCache` pointers never dangle across threads.
#[cfg(target_os = "windows")]
fn enter_thread_mta() -> ComMtaThreadGuard {
    use std::sync::Once;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    static PIN_MTA: Once = Once::new();
    PIN_MTA.call_once(|| {
        let _ = windows::core::init_mta();
    });
    // SAFETY: Enters MTA COM on this dedicated worker thread; balanced by `ComMtaThreadGuard`.
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    ComMtaThreadGuard(hr.is_ok())
}

#[cfg(target_os = "windows")]
fn probe_windows_p2p_mta(fallback_name: &str) -> DirectLinkCapability {
    use windows::Devices::WiFiDirect::{
        WiFiDirectAdvertisementPublisher, WiFiDirectDevice, WiFiDirectDeviceSelectorType,
    };
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::NetworkManagement::WiFi::{
        WFD_API_VERSION, WFDCloseHandle, WFDOpenHandle, WLAN_INTERFACE_INFO_LIST, WlanCloseHandle,
        WlanEnumInterfaces, WlanFreeMemory, WlanOpenHandle,
    };

    let device_name = std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_name.to_string());

    let _mta = enter_thread_mta();

    // 1. Verify WLAN AutoConfig service & at least one Wi-Fi NIC exist.
    let mut wlan_handle = HANDLE::default();
    let mut negotiated = 0u32;
    let wlan_err = unsafe { WlanOpenHandle(2, None, &raw mut negotiated, &raw mut wlan_handle) };
    if wlan_err != 0 || wlan_handle.is_invalid() {
        return DirectLinkCapability {
            supported: false,
            adapter_name: String::new(),
            device_name,
            reason: "WLAN AutoConfig service unavailable".into(),
        };
    }

    let mut adapter_name = String::new();
    let mut iface_count = 0usize;
    let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
    let enum_err = unsafe { WlanEnumInterfaces(wlan_handle, None, &raw mut list_ptr) };
    if enum_err == 0 && !list_ptr.is_null() {
        // SAFETY: `list_ptr` is initialized by `WlanEnumInterfaces`.
        unsafe {
            iface_count = (*list_ptr).dwNumberOfItems as usize;
            if iface_count > 0 {
                let first = &*(*list_ptr).InterfaceInfo.as_ptr();
                let end = first
                    .strInterfaceDescription
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(first.strInterfaceDescription.len());
                adapter_name = String::from_utf16_lossy(&first.strInterfaceDescription[..end]);
            }
            WlanFreeMemory(list_ptr.cast());
        }
    }
    unsafe {
        let _ = WlanCloseHandle(wlan_handle, None);
    }
    if iface_count == 0 {
        return DirectLinkCapability {
            supported: false,
            adapter_name,
            device_name,
            reason: "No Wi-Fi adapter detected".into(),
        };
    }

    // 2. Verify native Win32 Wi-Fi Direct kernel interface (`VWIFIMP_WFD`) opens cleanly.
    let mut wfd_handle = HANDLE::default();
    let mut wfd_ver = 0u32;
    let wfd_err = unsafe { WFDOpenHandle(WFD_API_VERSION, &raw mut wfd_ver, &raw mut wfd_handle) };
    if wfd_err != 0 || wfd_handle.is_invalid() {
        return DirectLinkCapability {
            supported: false,
            adapter_name,
            device_name,
            reason: "Wi-Fi Direct driver unavailable".into(),
        };
    }
    unsafe {
        let _ = WFDCloseHandle(wfd_handle);
    }

    // 3. Verify WinRT WiFiDirect selector + publisher can instantiate without starting radio.
    if WiFiDirectDevice::GetDeviceSelector2(WiFiDirectDeviceSelectorType::AssociationEndpoint)
        .is_err()
        || WiFiDirectAdvertisementPublisher::new().is_err()
    {
        return DirectLinkCapability {
            supported: false,
            adapter_name,
            device_name,
            reason: "WinRT Wi-Fi Direct unavailable".into(),
        };
    }

    DirectLinkCapability {
        supported: true,
        adapter_name,
        device_name,
        reason: "Wi-Fi Direct P2P ready".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn classifies_windows_wifi_direct_subnet() {
        assert!(is_p2p_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 137, 1))));
        assert!(is_p2p_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 137, 42))));
        assert!(!is_p2p_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 0, 64))));
    }

    #[test]
    fn status_summary_handles_capability_and_active_states() {
        let supported = DirectLinkCapability {
            supported: true,
            adapter_name: "Realtek 8852CE".into(),
            device_name: "BIL-TUF".into(),
            reason: "Ready".into(),
        };
        let unsupported = DirectLinkCapability {
            supported: false,
            adapter_name: String::new(),
            device_name: "USER-PC".into(),
            reason: "No Wi-Fi adapter detected".into(),
        };

        assert!(
            format_p2p_status_summary(true, &unsupported, Some(&supported), false, None, None)
                .contains("Unavailable on This PC")
        );
        assert!(
            format_p2p_status_summary(true, &supported, Some(&unsupported), false, None, None)
                .contains("Unsupported on peer")
        );
        assert!(
            format_p2p_status_summary(true, &supported, Some(&supported), false, None, None)
                .contains("Ready")
        );
        assert!(
            format_p2p_status_summary(
                true,
                &supported,
                Some(&supported),
                true,
                None,
                Some("192.168.137.1")
            )
            .contains("192.168.137.1")
        );
    }
}
