//! Joins the Wi-Fi network of the other PC with a card that is not in use. Windows gets the
//! password for this one time only, so nothing is saved.

use std::ffi::c_void;
use std::mem::offset_of;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::WiFi::{
    DOT11_SSID, L2_NOTIFICATION_DATA, WLAN_CONNECTION_NOTIFICATION_DATA,
    WLAN_CONNECTION_PARAMETERS, WLAN_INTERFACE_INFO_LIST, WLAN_NOTIFICATION_SOURCE_ACM,
    WLAN_RADIO_STATE, WLAN_REASON_CODE_SUCCESS, WlanCloseHandle, WlanConnect, WlanDisconnect,
    WlanEnumInterfaces, WlanFreeMemory, WlanOpenHandle, WlanQueryInterface,
    WlanRegisterNotification, WlanScan, dot11_BSS_type_infrastructure, dot11_radio_state_off,
    wlan_connection_mode_temporary_profile, wlan_interface_state_disconnected,
    wlan_intf_opcode_radio_state, wlan_notification_acm_connection_attempt_fail,
    wlan_notification_acm_connection_complete, wlan_notification_acm_scan_complete,
};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKET_ADDRESS};
use windows::core::{GUID, HSTRING, PCWSTR};

/// How long the network of the other PC may take to appear and let this one in.
const JOIN_FOR: Duration = Duration::from_secs(20);

struct Card {
    id: GUID,
    /// On, and not connected to a network.
    free: bool,
    off: bool,
}

/// What Windows reports while it connects.
enum News {
    ScanDone,
    /// With the reason when it failed.
    Connected(Result<(), String>),
}

/// The Wi-Fi service of Windows.
struct Wlan {
    handle: HANDLE,
    news: flume::Receiver<News>,
    /// Windows calls back with a pointer to this until the handle is closed.
    _tell: Box<flume::Sender<News>>,
}

impl Wlan {
    fn open() -> Result<Self, String> {
        let mut handle = HANDLE::default();
        let mut version = 0;
        // SAFETY: Fills the two variables. Closed on drop.
        let code = unsafe { WlanOpenHandle(2, None, &raw mut version, &raw mut handle) };
        if code != 0 {
            return Err("the Wi-Fi service of Windows is not running.".into());
        }
        let (tell, news) = flume::unbounded();
        let tell = Box::new(tell);
        // SAFETY: `tell` lives until `WlanCloseHandle`, which waits for a callback that runs.
        unsafe {
            WlanRegisterNotification(
                handle,
                WLAN_NOTIFICATION_SOURCE_ACM,
                false,
                Some(on_news),
                Some((&raw const *tell).cast()),
                None,
                None,
            );
        }
        Ok(Self {
            handle,
            news,
            _tell: tell,
        })
    }

    fn cards(&self) -> Vec<Card> {
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        // SAFETY: Windows allocates the list, which is read within its length and then freed.
        unsafe {
            if WlanEnumInterfaces(self.handle, None, &raw mut list) != 0 || list.is_null() {
                return Vec::new();
            }
            let first = (&raw const (*list).InterfaceInfo).cast();
            let infos: &[windows::Win32::NetworkManagement::WiFi::WLAN_INTERFACE_INFO] =
                std::slice::from_raw_parts(first, (*list).dwNumberOfItems as usize);
            let cards = infos.iter().map(|info| {
                let off = self.is_off(&info.InterfaceGuid);
                Card {
                    id: info.InterfaceGuid,
                    free: !off && info.isState == wlan_interface_state_disconnected,
                    off,
                }
            });
            let cards = cards.collect();
            WlanFreeMemory(list.cast());
            cards
        }
    }

    /// Whether Wi-Fi is turned off, in Windows or with a switch on the PC.
    fn is_off(&self, card: &GUID) -> bool {
        let mut size = 0;
        let mut data: *mut c_void = std::ptr::null_mut();
        // SAFETY: On success Windows returns a `WLAN_RADIO_STATE`, which is freed after reading.
        unsafe {
            let code = WlanQueryInterface(
                self.handle,
                card,
                wlan_intf_opcode_radio_state,
                None,
                &raw mut size,
                &raw mut data,
                None,
            );
            if code != 0 || data.is_null() {
                return false;
            }
            let state = &*data.cast::<WLAN_RADIO_STATE>();
            let count = (state.dwNumberOfPhys as usize).min(state.PhyRadioState.len());
            let off = count > 0
                && state.PhyRadioState[..count].iter().all(|phy| {
                    phy.dot11SoftwareRadioState == dot11_radio_state_off
                        || phy.dot11HardwareRadioState == dot11_radio_state_off
                });
            WlanFreeMemory(data);
            off
        }
    }

    /// Looks for the network, so that Windows knows it when it connects.
    fn scan(&self, card: &GUID, network: &DOT11_SSID, ended: &AtomicBool) {
        self.news.drain();
        // SAFETY: All pointers are valid for the call.
        let code = unsafe { WlanScan(self.handle, card, Some(network), None, None) };
        if code != 0 {
            tracing::info!(code, "no Wi-Fi scan before joining");
            return;
        }
        let _ = self.wait(Duration::from_secs(4), ended, |news| {
            matches!(news, News::ScanDone).then_some(())
        });
    }

    fn connect(
        &self,
        card: &GUID,
        network: &DOT11_SSID,
        password: &str,
        hidden: bool,
        ended: &AtomicBool,
    ) -> Result<(), String> {
        self.news.drain();
        let profile = HSTRING::from(profile(&ssid_text(network), password, hidden));
        let mut network = *network;
        let how = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_temporary_profile,
            strProfile: PCWSTR(profile.as_ptr()),
            pDot11Ssid: &raw mut network,
            dot11BssType: dot11_BSS_type_infrastructure,
            ..Default::default()
        };
        // SAFETY: `how` and what it points to outlive the call.
        let code = unsafe { WlanConnect(self.handle, card, &raw const how, None) };
        if code != 0 {
            let err = std::io::Error::from_raw_os_error(code as i32);
            return Err(format!("Windows did not connect ({err})."));
        }
        self.wait(Duration::from_secs(10), ended, |news| match news {
            News::Connected(end) => Some(end),
            News::ScanDone => None,
        })
        .unwrap_or_else(|| Err("the network of the other PC did not answer.".into()))
    }

    /// Waits for news that `pick` takes.
    fn wait<T>(
        &self,
        limit: Duration,
        ended: &AtomicBool,
        pick: impl Fn(News) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline && !ended.load(Ordering::Acquire) {
            if let Ok(news) = self.news.recv_timeout(Duration::from_millis(100))
                && let Some(picked) = pick(news)
            {
                return Some(picked);
            }
        }
        None
    }
}

impl Drop for Wlan {
    fn drop(&mut self) {
        // SAFETY: Opened in `open`. Waits for a callback that is still running.
        unsafe { WlanCloseHandle(self.handle, None) };
    }
}

/// # Safety
/// Called by Windows with the pointer given to `WlanRegisterNotification`.
unsafe extern "system" fn on_news(data: *mut L2_NOTIFICATION_DATA, tell: *mut c_void) {
    // SAFETY: Both pointers are valid during the call, and the data has the size it says.
    let (tell, code, end) = unsafe {
        let Some(data) = data.as_ref() else { return };
        let Some(tell) = tell.cast::<flume::Sender<News>>().as_ref() else {
            return;
        };
        let end = data.pData.cast::<WLAN_CONNECTION_NOTIFICATION_DATA>();
        let reason_end = offset_of!(WLAN_CONNECTION_NOTIFICATION_DATA, wlanReasonCode) + 4;
        let whole = data.dwDataSize as usize >= reason_end;
        let reason =
            (whole && !end.is_null()).then(|| (&raw const (*end).wlanReasonCode).read_unaligned());
        (tell, data.NotificationCode as i32, reason)
    };
    let news = if code == wlan_notification_acm_scan_complete.0 {
        News::ScanDone
    } else if code == wlan_notification_acm_connection_complete.0
        || code == wlan_notification_acm_connection_attempt_fail.0
    {
        News::Connected(match end {
            Some(WLAN_REASON_CODE_SUCCESS) => Ok(()),
            Some(reason) => Err(reason_text(reason)),
            None => Err("Windows did not say why it could not connect.".into()),
        })
    } else {
        return;
    };
    let _ = tell.send(news);
}

fn reason_text(reason: u32) -> String {
    // The `windows` crate takes a shared slice here, although Windows writes to it.
    windows_core::link!("wlanapi.dll" "system" fn WlanReasonCodeToString(reason: u32, len: u32, text: *mut u16, reserved: *const c_void) -> u32);
    let mut text = [0u16; 512];
    // SAFETY: Windows writes at most `len` letters.
    unsafe {
        WlanReasonCodeToString(
            reason,
            text.len() as u32,
            text.as_mut_ptr(),
            std::ptr::null(),
        );
    }
    let len = text.iter().position(|c| *c == 0).unwrap_or(0);
    let text = String::from_utf16_lossy(&text[..len]);
    if text.is_empty() {
        format!("Wi-Fi reason {reason:#x}.")
    } else {
        text
    }
}

fn ssid(name: &str) -> DOT11_SSID {
    let mut ssid = DOT11_SSID::default();
    let len = name.len().min(ssid.ucSSID.len());
    ssid.ucSSID[..len].copy_from_slice(&name.as_bytes()[..len]);
    ssid.uSSIDLength = len as u32;
    ssid
}

fn ssid_text(ssid: &DOT11_SSID) -> String {
    String::from_utf8_lossy(&ssid.ucSSID[..ssid.uSSIDLength as usize]).into_owned()
}

/// What Windows needs to know to join. Name and password come from the other PC.
fn profile(name: &str, password: &str, hidden: bool) -> String {
    let safe = |text: &str| {
        text.chars()
            .map(|c| match c {
                '&' => "&amp;".into(),
                '<' => "&lt;".into(),
                '>' => "&gt;".into(),
                c => c.to_string(),
            })
            .collect::<String>()
    };
    let (name, password) = (safe(name), safe(password));
    format!(
        "<?xml version=\"1.0\"?>\
         <WLANProfile xmlns=\"http://www.microsoft.com/networking/WLAN/profile/v1\">\
         <name>{name}</name>\
         <SSIDConfig><SSID><name>{name}</name></SSID>\
         <nonBroadcast>{hidden}</nonBroadcast></SSIDConfig>\
         <connectionType>ESS</connectionType><connectionMode>manual</connectionMode>\
         <MSM><security>\
         <authEncryption><authentication>WPA2PSK</authentication><encryption>AES</encryption>\
         <useOneX>false</useOneX></authEncryption>\
         <sharedKey><keyType>passPhrase</keyType><protected>false</protected>\
         <keyMaterial>{password}</keyMaterial></sharedKey>\
         </security></MSM></WLANProfile>"
    )
}

/// Whether a Wi-Fi card here could join another network without leaving one.
pub fn has_free_card() -> Result<bool, String> {
    let cards = Wlan::open()?.cards();
    if cards.is_empty() {
        return Err("it has no Wi-Fi card.".into());
    }
    if cards.iter().all(|card| card.off) {
        return Err("its Wi-Fi is turned off.".into());
    }
    Ok(cards.iter().any(|card| card.free))
}

/// A network this PC joined for a direct link.
pub struct Joined {
    pub own: Ipv4Addr,
    pub host: Ipv4Addr,
    card: GUID,
}

impl Joined {
    /// Disconnects, unless the user has gone to another network with this card since.
    pub fn leave(self) {
        if addresses_of(&self.card).is_some_and(|(own, _)| own != self.own) {
            return;
        }
        if let Ok(wlan) = Wlan::open() {
            // SAFETY: The handle is open and the pointer valid.
            unsafe { WlanDisconnect(wlan.handle, &raw const self.card, None) };
        }
    }
}

/// Joins the network `name` with a card that is not in use.
pub fn join(name: &str, password: &str, ended: &AtomicBool) -> Result<Joined, String> {
    let wlan = Wlan::open()?;
    let card = wlan
        .cards()
        .into_iter()
        .find(|card| card.free)
        .ok_or("its Wi-Fi is in use.")?
        .id;
    let network = ssid(name);
    let start = Instant::now();
    let mut hidden = false;
    loop {
        wlan.scan(&card, &network, ended);
        let end = wlan.connect(&card, &network, password, hidden, ended);
        if ended.load(Ordering::Acquire) {
            // SAFETY: The handle is open and the pointer valid.
            unsafe { WlanDisconnect(wlan.handle, &raw const card, None) };
            return Err("Stopped.".into());
        }
        match end {
            Ok(()) => break,
            Err(why) if start.elapsed() > JOIN_FOR => {
                return Err(format!("could not join the network of the other PC. {why}"));
            }
            Err(why) => tracing::info!(why, hidden, "joining the direct network again"),
        }
        // Asks for the network by name, for when the scan does not show it.
        hidden = !hidden;
    }
    tracing::info!(took = ?start.elapsed(), "joined the network of the other PC");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !ended.load(Ordering::Acquire) {
        if let Some((own, host)) = addresses_of(&card) {
            return Ok(Joined { own, host, card });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // SAFETY: The handle is open and the pointer valid.
    unsafe { WlanDisconnect(wlan.handle, &raw const card, None) };
    Err("joined the network of the other PC, but got no address there.".into())
}

/// The address of a card and the one of the PC that gave it out.
fn addresses_of(card: &GUID) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let name = format!("{{{card:?}}}");
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 32 * 1024u32;
    let mut buffer = vec![0u64; size as usize / 8];
    // SAFETY: The buffer is as large as `size` says and aligned for the list, which is only read
    // while the buffer lives.
    unsafe {
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let family = u32::from(AF_INET.0);
        let mut code = GetAdaptersAddresses(family, flags, None, Some(first), &raw mut size);
        let mut next = first;
        if code != 0 && size as usize > buffer.len() * 8 {
            buffer = vec![0u64; size as usize / 8 + 1];
            next = buffer.as_mut_ptr().cast();
            code = GetAdaptersAddresses(family, flags, None, Some(next), &raw mut size);
        }
        if code != 0 {
            return None;
        }
        while let Some(adapter) = next.as_ref() {
            next = adapter.Next;
            if !adapter
                .AdapterName
                .to_string()
                .is_ok_and(|n| n.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            let host = ipv4(&adapter.Dhcpv4Server)?;
            let mut unicast = adapter.FirstUnicastAddress;
            while let Some(address) = unicast.as_ref() {
                unicast = address.Next;
                if let Some(own) = ipv4(&address.Address)
                    && !own.is_link_local()
                {
                    return Some((own, host));
                }
            }
        }
    }
    None
}

/// # Safety
/// `address` must come from Windows and still be valid.
unsafe fn ipv4(address: &SOCKET_ADDRESS) -> Option<Ipv4Addr> {
    // SAFETY: The family says what the rest is.
    unsafe {
        let socket = address.lpSockaddr.as_ref()?;
        if socket.sa_family != AF_INET
            || (address.iSockaddrLength as usize) < size_of::<SOCKADDR_IN>()
        {
            return None;
        }
        let socket = address.lpSockaddr.cast::<SOCKADDR_IN>().read_unaligned();
        Some(Ipv4Addr::from(u32::from_be(socket.sin_addr.S_un.S_addr)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_and_password_can_not_change_the_profile() {
        let xml = profile("a<b>&c", "p</keyMaterial>", false);
        assert!(xml.contains("<name>a&lt;b&gt;&amp;c</name>"));
        assert!(xml.contains("<keyMaterial>p&lt;/keyMaterial&gt;</keyMaterial>"));
        assert_eq!(xml.matches("</keyMaterial>").count(), 1);
        assert!(profile("a", "b", true).contains("<nonBroadcast>true<"));
        assert_eq!(ssid_text(&ssid("DIRECT-ab-YestKVM")), "DIRECT-ab-YestKVM");
        assert_eq!(ssid(&"x".repeat(40)).uSSIDLength, 32);
    }

    /// `cargo test -p kvm-daemon --lib -- --ignored --nocapture the_wifi_of_this_pc`
    #[test]
    #[ignore = "reads the Wi-Fi cards of this PC"]
    fn the_wifi_of_this_pc() {
        println!("has a free card: {:?}", has_free_card());
        for card in Wlan::open().unwrap().cards() {
            println!(
                "free {} off {} addresses {:?}",
                card.free,
                card.off,
                addresses_of(&card.id)
            );
        }
        println!("reason 0x28002: {}", reason_text(0x28002));
        let ended = AtomicBool::new(false);
        let refused = join("DIRECT-none-YestKVM", "no-such-network", &ended);
        println!("joining: {:?}", refused.map(|j| j.own));
    }
}
