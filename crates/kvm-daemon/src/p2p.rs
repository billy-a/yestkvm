//! Concurrent Windows Wi-Fi Direct P2P ("net-merge") transport manager.
//!
//! Creates an isolated peer-to-peer virtual interface (`Local Area Connection* ...` /
//! `192.168.137.x`) without tearing down either PC's existing Wi-Fi or Ethernet internet
//! connection. Includes upfront hardware capability probing so UI/tray toggles stay disabled
//! whenever either source or target PC lacks Wi-Fi Direct support.

use std::net::{IpAddr, Ipv4Addr};

#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[cfg(target_os = "windows")]
use std::sync::{Arc, Mutex};
#[cfg(target_os = "windows")]
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use tokio::sync::oneshot;

/// Hardware capability probe report for a single PC.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DirectLinkCapability {
    pub supported: bool,
    pub adapter_name: String,
    pub device_name: String,
    pub reason: String,
}

/// Active IPv4 endpoints over the Wi-Fi Direct P2P virtual network adapter.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DirectP2pEndpoints {
    pub local_ip: Ipv4Addr,
    pub remote_ip: Ipv4Addr,
}

/// Returns `true` when `ip` belongs to Windows's standard Wi-Fi Direct subnet (`192.168.137.0/24`).
pub fn is_p2p_ip(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.octets()[0] == 192 && v4.octets()[1] == 168 && v4.octets()[2] == 137)
}

/// Generates an ephemeral 8-digit PIN for silent WinRT `DeviceInformationCustomPairing`.
pub fn generate_p2p_pin() -> String {
    let mut raw = [0u8; 8];
    let _ = getrandom::fill(&mut raw);
    let val = u64::from_le_bytes(raw) % 100_000_000;
    format!("{val:08}")
}

/// Builds a concise, accurate human status label for Settings UI & CLI `diag`.
pub fn format_p2p_status_summary(
    connected: bool,
    local: &DirectLinkCapability,
    remote: Option<&DirectLinkCapability>,
    active: bool,
    connecting: bool,
    active_endpoint: Option<&str>,
) -> String {
    if active {
        if let Some(ep) = active_endpoint.filter(|s| !s.is_empty()) {
            return format!("Active P2P ({ep}), internet Wi-Fi stays connected");
        }
        return "Active P2P link, internet Wi-Fi stays connected".into();
    }
    if connecting {
        return "Connecting Wi-Fi Direct link...".into();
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

#[cfg(target_os = "windows")]
enum WorkerCmd {
    StartHost {
        pin: String,
        reply:
            oneshot::Sender<Result<oneshot::Receiver<Result<DirectP2pEndpoints, String>>, String>>,
    },
    ConnectClient {
        host_device_name: String,
        pin: String,
        reply: oneshot::Sender<Result<DirectP2pEndpoints, String>>,
    },
    Stop {
        reply: oneshot::Sender<()>,
    },
}

/// Manages concurrent Wi-Fi Direct P2P hosting/client sessions on a dedicated COM MTA worker.
pub struct DirectP2pManager {
    #[cfg(target_os = "windows")]
    tx: flume::Sender<WorkerCmd>,
    #[cfg(target_os = "windows")]
    worker: Option<std::thread::JoinHandle<()>>,
    #[cfg(not(target_os = "windows"))]
    _marker: (),
}

impl DirectP2pManager {
    pub fn new() -> Self {
        #[cfg(target_os = "windows")]
        {
            let (tx, rx) = flume::unbounded::<WorkerCmd>();
            let worker = std::thread::Builder::new()
                .name("yestkvm-p2p-worker".into())
                .spawn(move || run_p2p_worker(rx))
                .expect("spawn Wi-Fi Direct worker");
            Self {
                tx,
                worker: Some(worker),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self { _marker: () }
        }
    }

    /// Starts Wi-Fi Direct autonomous Group Owner advertisement & listener, resolving when
    /// the peer connects and IPv4 P2P endpoints become ready.
    pub async fn start_host(
        &self,
        pin: String,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<DirectP2pEndpoints, String>>, String> {
        #[cfg(target_os = "windows")]
        {
            let (reply_tx, reply_rx) = oneshot::channel();
            self.tx
                .send(WorkerCmd::StartHost {
                    pin,
                    reply: reply_tx,
                })
                .map_err(|_| "P2P worker stopped".to_string())?;
            reply_rx
                .await
                .map_err(|_| "P2P host startup aborted".to_string())?
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = pin;
            Err("Wi-Fi Direct P2P is only supported on Windows".into())
        }
    }

    /// Discovers `host_device_name`, pairs silently with `pin`, and resolves P2P IPv4 endpoints.
    pub async fn connect_client(
        &self,
        host_device_name: String,
        pin: String,
    ) -> Result<DirectP2pEndpoints, String> {
        #[cfg(target_os = "windows")]
        {
            let (reply_tx, reply_rx) = oneshot::channel();
            self.tx
                .send(WorkerCmd::ConnectClient {
                    host_device_name,
                    pin,
                    reply: reply_tx,
                })
                .map_err(|_| "P2P worker stopped".to_string())?;
            reply_rx
                .await
                .map_err(|_| "P2P client connect aborted".to_string())?
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (host_device_name, pin);
            Err("Wi-Fi Direct P2P is only supported on Windows".into())
        }
    }

    /// Stops any active Wi-Fi Direct advertisement, listener, or P2P device connection.
    pub async fn stop(&self) {
        #[cfg(target_os = "windows")]
        {
            let (reply_tx, reply_rx) = oneshot::channel();
            if self.tx.send(WorkerCmd::Stop { reply: reply_tx }).is_ok() {
                let _ = reply_rx.await;
            }
        }
    }
}

impl Default for DirectP2pManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DirectP2pManager {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            let (reply_tx, _reply_rx) = oneshot::channel();
            let _ = self.tx.send(WorkerCmd::Stop { reply: reply_tx });
            drop(self.tx.clone());
            if let Some(worker) = self.worker.take() {
                drop(worker);
            }
        }
    }
}

#[cfg(target_os = "windows")]
struct WorkerState {
    publisher: Option<windows::Devices::WiFiDirect::WiFiDirectAdvertisementPublisher>,
    listener: Option<windows::Devices::WiFiDirect::WiFiDirectConnectionListener>,
    listener_token: i64,
    devices: Arc<Mutex<Vec<windows::Devices::WiFiDirect::WiFiDirectDevice>>>,
    cancel_flag: Arc<AtomicBool>,
}

#[cfg(target_os = "windows")]
impl WorkerState {
    fn new() -> Self {
        Self {
            publisher: None,
            listener: None,
            listener_token: 0,
            devices: Arc::new(Mutex::new(Vec::new())),
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn reset(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        if let Some(listener) = self.listener.take() {
            if self.listener_token != 0 {
                let _ = listener.RemoveConnectionRequested(self.listener_token);
                self.listener_token = 0;
            }
            drop(listener);
        }
        if let Some(publisher) = self.publisher.take() {
            let _ = publisher.Stop();
            drop(publisher);
        }
        if let Ok(mut devs) = self.devices.lock() {
            for dev in devs.drain(..) {
                let _ = dev.Close();
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn run_p2p_worker(rx: flume::Receiver<WorkerCmd>) {
    let _mta = enter_thread_mta();

    let mut state = WorkerState::new();
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCmd::StartHost { pin, reply } => {
                state.reset();
                let res = start_p2p_host_on_worker(&mut state, pin);
                let _ = reply.send(res);
            }
            WorkerCmd::ConnectClient {
                host_device_name,
                pin,
                reply,
            } => {
                state.reset();
                let devices_ref = Arc::clone(&state.devices);
                let cancel_ref = Arc::clone(&state.cancel_flag);
                std::thread::Builder::new()
                    .name("yestkvm-p2p-client".into())
                    .spawn(move || {
                        let _client_mta = enter_thread_mta();
                        let res = connect_p2p_client_blocking(
                            &host_device_name,
                            &pin,
                            &devices_ref,
                            &cancel_ref,
                        );
                        let _ = reply.send(res);
                    })
                    .ok();
            }
            WorkerCmd::Stop { reply } => {
                state.reset();
                let _ = reply.send(());
            }
        }
    }
    state.reset();
}

#[cfg(target_os = "windows")]
fn build_wfd_connection_params(
    group_owner_intent: i16,
    include_display_pin: bool,
) -> Result<windows::Devices::WiFiDirect::WiFiDirectConnectionParameters, String> {
    use windows::Devices::WiFiDirect::{
        WiFiDirectConfigurationMethod, WiFiDirectConnectionParameters,
    };

    let params =
        WiFiDirectConnectionParameters::new().map_err(|e| format!("ConnectionParameters: {e}"))?;
    let _ = params.SetGroupOwnerIntent(group_owner_intent);
    if let Ok(methods) = params.PreferenceOrderedConfigurationMethods() {
        let _ = methods.Clear();
        // Prefer PushButton (silent ConfirmOnly over WPA2) first so Windows WPS never generates a
        // mismatched OS PIN via DisplayPin, keeping ProvidePin/DisplayPin only as fallbacks.
        let _ = methods.Append(WiFiDirectConfigurationMethod::PushButton);
        let _ = methods.Append(WiFiDirectConfigurationMethod::ProvidePin);
        if include_display_pin {
            let _ = methods.Append(WiFiDirectConfigurationMethod::DisplayPin);
        }
    }
    Ok(params)
}

#[cfg(target_os = "windows")]
fn run_custom_wfd_pairing(
    pairing: &windows::Devices::Enumeration::DeviceInformationPairing,
    params: &windows::Devices::WiFiDirect::WiFiDirectConnectionParameters,
    pin: &str,
) -> Result<(), String> {
    use windows::Devices::Enumeration::{
        DeviceInformationCustomPairing, DevicePairingKinds, DevicePairingProtectionLevel,
        DevicePairingRequestedEventArgs, DevicePairingResultStatus, IDevicePairingSettings,
    };
    use windows::Foundation::TypedEventHandler;
    use windows::core::{HSTRING, Interface, Ref};

    let custom = pairing
        .Custom()
        .map_err(|e| format!("Custom pairing: {e}"))?;
    let pin_h = HSTRING::from(pin);
    let pair_handler = TypedEventHandler::<
        DeviceInformationCustomPairing,
        DevicePairingRequestedEventArgs,
    >::new(move |_, pargs: Ref<DevicePairingRequestedEventArgs>| {
        if let Some(ev) = pargs.as_ref() {
            match ev.PairingKind() {
                Ok(DevicePairingKinds::ProvidePin) => {
                    let _ = ev.AcceptWithPin(&pin_h);
                }
                Ok(_) => {
                    let _ = ev.Accept();
                }
                Err(_) => {}
            }
        }
        Ok(())
    });
    let ptoken = custom
        .PairingRequested(&pair_handler)
        .map_err(|e| format!("PairingRequested: {e}"))?;
    let kinds = DevicePairingKinds(
        DevicePairingKinds::ConfirmOnly.0
            | DevicePairingKinds::ProvidePin.0
            | DevicePairingKinds::ConfirmPinMatch.0
            | DevicePairingKinds::DisplayPin.0,
    );
    let settings: IDevicePairingSettings =
        params.cast().map_err(|e| format!("cast settings: {e}"))?;
    let pair_res = custom
        .PairWithProtectionLevelAndSettingsAsync(
            kinds,
            DevicePairingProtectionLevel::Encryption,
            &settings,
        )
        .map_err(|e| format!("PairAsync start: {e}"))?
        .join()
        .map_err(|e| format!("PairAsync join: {e}"))?;
    let _ = custom.RemovePairingRequested(ptoken);
    let status = pair_res.Status().map_err(|e| format!("Pair status: {e}"))?;
    if status != DevicePairingResultStatus::Paired
        && status != DevicePairingResultStatus::AlreadyPaired
    {
        return Err(format!("Wi-Fi Direct pairing failed: {status:?}"));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn pair_and_connect_wfd(
    dev_info: &windows::Devices::Enumeration::DeviceInformation,
    params: &windows::Devices::WiFiDirect::WiFiDirectConnectionParameters,
    pin: &str,
    devices: &Arc<Mutex<Vec<windows::Devices::WiFiDirect::WiFiDirectDevice>>>,
    cancelled: &AtomicBool,
) -> Result<DirectP2pEndpoints, String> {
    use windows::Devices::WiFiDirect::WiFiDirectDevice;

    if cancelled.load(Ordering::Acquire) {
        return Err("Wi-Fi Direct connect cancelled".into());
    }
    let pairing = dev_info.Pairing().map_err(|e| format!("Pairing: {e}"))?;
    let was_already_paired = pairing.IsPaired().unwrap_or(false);
    if !was_already_paired {
        run_custom_wfd_pairing(&pairing, params, pin)?;
    }

    if cancelled.load(Ordering::Acquire) {
        return Err("Wi-Fi Direct connect cancelled".into());
    }
    let dev_id = dev_info
        .Id()
        .map_err(|e| format!("DeviceInformation::Id: {e}"))?;
    let wfd_dev = match WiFiDirectDevice::FromIdAsync2(&dev_id, params)
        .map_err(|e| format!("FromIdAsync2 start: {e}"))?
        .join()
    {
        Ok(dev) => dev,
        Err(first_err) if was_already_paired && !cancelled.load(Ordering::Acquire) => {
            tracing::warn!(
                %first_err,
                "WiFiDirectDevice::FromIdAsync2 failed on previously paired peer; unpairing and retrying"
            );
            if let Ok(op) = pairing.UnpairAsync() {
                let _ = op.join();
            }
            run_custom_wfd_pairing(&pairing, params, pin)?;
            if cancelled.load(Ordering::Acquire) {
                return Err("Wi-Fi Direct connect cancelled".into());
            }
            WiFiDirectDevice::FromIdAsync2(&dev_id, params)
                .map_err(|e| format!("FromIdAsync2 retry start: {e}"))?
                .join()
                .map_err(|e| format!("FromIdAsync2 retry join: {e}"))?
        }
        Err(err) => return Err(format!("FromIdAsync2 join: {err}")),
    };

    let endpoints = wait_for_ipv4_endpoints(&wfd_dev, cancelled)?;
    tracing::info!(
        local_ip = %endpoints.local_ip,
        remote_ip = %endpoints.remote_ip,
        "Wi-Fi Direct IPv4 endpoints ready"
    );
    if let Ok(mut guard) = devices.lock() {
        guard.push(wfd_dev);
    }
    Ok(endpoints)
}

#[cfg(target_os = "windows")]
fn start_p2p_publisher_with_retry(
    cancel_ref: &AtomicBool,
) -> Result<windows::Devices::WiFiDirect::WiFiDirectAdvertisementPublisher, String> {
    use windows::Devices::WiFiDirect::{
        WiFiDirectAdvertisementListenStateDiscoverability, WiFiDirectAdvertisementPublisher,
        WiFiDirectAdvertisementPublisherStatus, WiFiDirectConfigurationMethod,
    };

    for attempt in 0..2 {
        let publisher = WiFiDirectAdvertisementPublisher::new()
            .map_err(|e| format!("WiFiDirectAdvertisementPublisher::new: {e}"))?;
        let adv = publisher
            .Advertisement()
            .map_err(|e| format!("Advertisement: {e}"))?;
        // Pure concurrent Wi-Fi Direct GO without legacy SoftAP keeps internet STA intact.
        adv.SetIsAutonomousGroupOwnerEnabled(true)
            .map_err(|e| format!("SetIsAutonomousGroupOwnerEnabled: {e}"))?;
        adv.SetListenStateDiscoverability(
            WiFiDirectAdvertisementListenStateDiscoverability::Intensive,
        )
        .map_err(|e| format!("SetListenStateDiscoverability: {e}"))?;
        if let Ok(legacy) = adv.LegacySettings() {
            let _ = legacy.SetIsEnabled(false);
        }
        if let Ok(methods) = adv.SupportedConfigurationMethods() {
            let _ = methods.Clear();
            let _ = methods.Append(WiFiDirectConfigurationMethod::PushButton);
            let _ = methods.Append(WiFiDirectConfigurationMethod::ProvidePin);
            let _ = methods.Append(WiFiDirectConfigurationMethod::DisplayPin);
        }

        publisher
            .Start()
            .map_err(|e| format!("WiFiDirectAdvertisementPublisher::Start: {e}"))?;

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut aborted = false;
        while !cancel_ref.load(Ordering::Acquire) {
            match publisher.Status() {
                Ok(WiFiDirectAdvertisementPublisherStatus::Started) => return Ok(publisher),
                Ok(WiFiDirectAdvertisementPublisherStatus::Aborted) => {
                    let _ = publisher.Stop();
                    aborted = true;
                    break;
                }
                _ if Instant::now() >= deadline => {
                    let _ = publisher.Stop();
                    return Err("Timed out waiting for Wi-Fi Direct advertisement start".into());
                }
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        if cancel_ref.load(Ordering::Acquire) {
            let _ = publisher.Stop();
            return Err("Wi-Fi Direct host start cancelled".into());
        }
        if aborted {
            if attempt == 0 {
                tracing::warn!(
                    "Wi-Fi Direct publisher aborted on first attempt; retrying after 700ms"
                );
                std::thread::sleep(Duration::from_millis(700));
                continue;
            }
            return Err(
                "Wi-Fi Direct publisher aborted (turn off Windows Mobile Hotspot if active)".into(),
            );
        }
    }

    Err("Wi-Fi Direct publisher failed to start".into())
}

#[cfg(target_os = "windows")]
fn start_p2p_host_on_worker(
    state: &mut WorkerState,
    pin: String,
) -> Result<oneshot::Receiver<Result<DirectP2pEndpoints, String>>, String> {
    use windows::Devices::WiFiDirect::{
        WiFiDirectConnectionListener, WiFiDirectConnectionRequestedEventArgs,
    };
    use windows::Foundation::TypedEventHandler;
    use windows::core::Ref;

    let (conn_tx, conn_rx) = oneshot::channel::<Result<DirectP2pEndpoints, String>>();
    let conn_tx = Arc::new(Mutex::new(Some(conn_tx)));
    let devices_ref = Arc::clone(&state.devices);
    let cancel_ref = Arc::clone(&state.cancel_flag);
    let accept_failures = Arc::new(AtomicU8::new(0));

    let listener = WiFiDirectConnectionListener::new()
        .map_err(|e| format!("WiFiDirectConnectionListener::new: {e}"))?;
    let handler = TypedEventHandler::<
        WiFiDirectConnectionListener,
        WiFiDirectConnectionRequestedEventArgs,
    >::new(
        move |_sender: Ref<WiFiDirectConnectionListener>,
              args: Ref<WiFiDirectConnectionRequestedEventArgs>| {
            let Some(args) = args.as_ref() else {
                return Ok(());
            };
            let req = match args.GetConnectionRequest() {
                Ok(r) => r,
                Err(_) => return Ok(()),
            };
            let pin_clone = pin.clone();
            let tx_ref = Arc::clone(&conn_tx);
            let devs = Arc::clone(&devices_ref);
            let cancelled = Arc::clone(&cancel_ref);
            let fail_ref = Arc::clone(&accept_failures);
            std::thread::Builder::new()
                .name("yestkvm-p2p-accept".into())
                .spawn(move || {
                    let _accept_mta = enter_thread_mta();
                    let result = (|| -> Result<DirectP2pEndpoints, String> {
                        if cancelled.load(Ordering::Acquire) {
                            return Err("P2P host cancelled".into());
                        }
                        let dev_info = req
                            .DeviceInformation()
                            .map_err(|e| format!("DeviceInformation: {e}"))?;
                        if let Ok(peer_name) = dev_info.Name() {
                            tracing::info!(
                                peer = %peer_name.to_string_lossy(),
                                "Incoming Wi-Fi Direct connection request"
                            );
                        }
                        let params = build_wfd_connection_params(15, false)?;
                        let endpoints = pair_and_connect_wfd(
                            &dev_info, &params, &pin_clone, &devs, &cancelled,
                        )?;
                        drop(req);
                        Ok(endpoints)
                    })();
                    match result {
                        Ok(endpoints) => {
                            if let Some(tx) = tx_ref.lock().expect("p2p tx").take() {
                                let _ = tx.send(Ok(endpoints));
                            }
                        }
                        Err(err) => {
                            let prev = fail_ref.fetch_add(1, Ordering::AcqRel);
                            if prev == 0 && !cancelled.load(Ordering::Acquire) {
                                tracing::warn!(
                                    %err,
                                    "Wi-Fi Direct accept attempt 1 failed; keeping listener open for retry"
                                );
                            } else if let Some(tx) = tx_ref.lock().expect("p2p tx").take() {
                                let _ = tx.send(Err(err));
                            }
                        }
                    }
                })
                .ok();
            Ok(())
        },
    );
    let token = listener
        .ConnectionRequested(&handler)
        .map_err(|e| format!("ConnectionRequested subscribe: {e}"))?;

    let publisher = match start_p2p_publisher_with_retry(&state.cancel_flag) {
        Ok(pub_ok) => pub_ok,
        Err(err) => {
            let _ = listener.RemoveConnectionRequested(token);
            return Err(err);
        }
    };

    state.publisher = Some(publisher);
    state.listener = Some(listener);
    state.listener_token = token;
    Ok(conn_rx)
}

#[cfg(target_os = "windows")]
fn connect_p2p_client_blocking(
    host_device_name: &str,
    pin: &str,
    devices: &Arc<Mutex<Vec<windows::Devices::WiFiDirect::WiFiDirectDevice>>>,
    cancelled: &AtomicBool,
) -> Result<DirectP2pEndpoints, String> {
    use windows::Devices::Enumeration::{DeviceInformation, DeviceWatcher};
    use windows::Devices::WiFiDirect::{WiFiDirectDevice, WiFiDirectDeviceSelectorType};
    use windows::Foundation::TypedEventHandler;
    use windows::core::Ref;

    let selector =
        WiFiDirectDevice::GetDeviceSelector2(WiFiDirectDeviceSelectorType::AssociationEndpoint)
            .map_err(|e| format!("GetDeviceSelector2: {e}"))?;

    let target_lower = host_device_name.trim().to_ascii_lowercase();
    let mut found_dev: Option<DeviceInformation> = None;

    // Windows AEP discovery actively probes for ~5s per watcher session; run up to 3 waves of 6s.
    for wave in 0..3 {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        let (found_tx, found_rx) = flume::bounded::<DeviceInformation>(1);
        let watcher = DeviceInformation::CreateWatcherAqsFilter(&selector)
            .map_err(|e| format!("CreateWatcherAqsFilter: {e}"))?;

        let target_for_handler = target_lower.clone();
        let tx_for_handler = found_tx.clone();
        let added_handler = TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(
            move |_sender: Ref<DeviceWatcher>, info: Ref<DeviceInformation>| {
                if let Some(dev) = info.as_ref()
                    && let Ok(name) = dev.Name()
                {
                    let name_str = name.to_string_lossy().trim().to_string();
                    let n_lower = name_str.to_ascii_lowercase();
                    tracing::info!(
                        wave = wave + 1,
                        peer = %name_str,
                        "Wi-Fi Direct DeviceWatcher discovered peer"
                    );
                    if !target_for_handler.is_empty()
                        && (n_lower == target_for_handler || n_lower.contains(&target_for_handler))
                    {
                        let _ = tx_for_handler.try_send(dev.clone());
                    }
                }
                Ok(())
            },
        );
        let added_token = watcher
            .Added(&added_handler)
            .map_err(|e| format!("DeviceWatcher::Added: {e}"))?;
        if let Err(e) = watcher.Start() {
            let _ = watcher.RemoveAdded(added_token);
            return Err(format!("DeviceWatcher::Start: {e}"));
        }

        let wave_deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < wave_deadline && !cancelled.load(Ordering::Acquire) {
            if let Ok(info) = found_rx.recv_timeout(Duration::from_millis(100)) {
                found_dev = Some(info);
                break;
            }
        }

        let _ = watcher.Stop();
        let _ = watcher.RemoveAdded(added_token);
        if found_dev.is_some() {
            break;
        }
        tracing::info!(
            wave = wave + 1,
            target = %host_device_name,
            "Wi-Fi Direct watcher wave completed without match"
        );
    }

    if cancelled.load(Ordering::Acquire) {
        return Err("Wi-Fi Direct client connect cancelled".into());
    }
    let dev_info = found_dev.ok_or_else(|| {
        format!("Peer '{host_device_name}' was not found via Wi-Fi Direct discovery")
    })?;

    let params = build_wfd_connection_params(0, true)?;
    let endpoints = match pair_and_connect_wfd(&dev_info, &params, pin, devices, cancelled) {
        Ok(ep) => ep,
        Err(first_err) if !cancelled.load(Ordering::Acquire) => {
            tracing::warn!(
                %first_err,
                "Wi-Fi Direct client pairing/connect attempt 1 failed; unpairing if needed and retrying"
            );
            std::thread::sleep(Duration::from_millis(800));
            if cancelled.load(Ordering::Acquire) {
                return Err("Wi-Fi Direct client connect cancelled".into());
            }
            if let Ok(pairing) = dev_info.Pairing()
                && pairing.IsPaired().unwrap_or(false)
                && let Ok(op) = pairing.UnpairAsync()
            {
                let _ = op.join();
            }
            pair_and_connect_wfd(&dev_info, &params, pin, devices, cancelled)?
        }
        Err(err) => return Err(err),
    };
    // Brief settle for NDIS virtual miniport IPv4 route binding.
    std::thread::sleep(Duration::from_millis(250));
    Ok(endpoints)
}

#[cfg(target_os = "windows")]
fn parse_host_ipv4(raw: &str) -> Option<Ipv4Addr> {
    let without_zone = raw.split('%').next().unwrap_or(raw).trim();
    without_zone.parse::<Ipv4Addr>().ok()
}

#[cfg(target_os = "windows")]
fn wait_for_ipv4_endpoints(
    wfd_dev: &windows::Devices::WiFiDirect::WiFiDirectDevice,
    cancelled: &AtomicBool,
) -> Result<DirectP2pEndpoints, String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !cancelled.load(Ordering::Acquire) {
        if let Ok(pairs) = wfd_dev.GetConnectionEndpointPairs() {
            let count = pairs.Size().unwrap_or(0);
            for i in 0..count {
                if let Ok(pair) = pairs.GetAt(i)
                    && let (Ok(local_h), Ok(remote_h)) =
                        (pair.LocalHostName(), pair.RemoteHostName())
                    && let (Ok(local_s), Ok(remote_s)) = (local_h.RawName(), remote_h.RawName())
                    && let (Some(local_ip), Some(remote_ip)) = (
                        parse_host_ipv4(&local_s.to_string_lossy()),
                        parse_host_ipv4(&remote_s.to_string_lossy()),
                    )
                {
                    return Ok(DirectP2pEndpoints {
                        local_ip,
                        remote_ip,
                    });
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("Timed out waiting for Wi-Fi Direct IPv4 endpoint pair".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_eight_digit_numeric_pin() {
        for _ in 0..8 {
            let pin = generate_p2p_pin();
            assert_eq!(pin.len(), 8);
            assert!(pin.chars().all(|c| c.is_ascii_digit()));
        }
    }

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
            format_p2p_status_summary(true, &unsupported, Some(&supported), false, false, None)
                .contains("Unavailable on This PC")
        );
        assert!(
            format_p2p_status_summary(true, &supported, Some(&unsupported), false, false, None)
                .contains("Unsupported on peer")
        );
        assert!(
            format_p2p_status_summary(true, &supported, Some(&supported), false, false, None)
                .contains("Ready")
        );
        assert!(
            format_p2p_status_summary(
                true,
                &supported,
                Some(&supported),
                true,
                false,
                Some("192.168.137.1")
            )
            .contains("192.168.137.1")
        );
    }
}
