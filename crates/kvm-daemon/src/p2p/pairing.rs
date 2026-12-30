//! Pairs two PCs with a Wi-Fi Direct search. Needed when both are on Wi-Fi, because neither card
//! is free to join a network then.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Devices::Enumeration::{
    DeviceInformation, DeviceInformationCustomPairing, DeviceInformationPairing,
    DevicePairingKinds, DevicePairingProtectionLevel, DevicePairingRequestedEventArgs,
    DevicePairingResultStatus, DeviceWatcher, IDevicePairingSettings,
};
use windows::Devices::WiFiDirect::{
    WiFiDirectConfigurationMethod, WiFiDirectConnectionParameters, WiFiDirectDevice,
    WiFiDirectDeviceSelectorType,
};
use windows::Foundation::TypedEventHandler;
use windows::Win32::Foundation::{ERROR_CANCELLED, ERROR_NOT_FOUND};
use windows::core::{Error, HSTRING, Interface, Ref, Result as WinResult};

/// The other PC changes how it can be found every 12 seconds, so this covers each way.
const SEARCH_FOR: Duration = Duration::from_secs(26);
/// One look takes Windows about 10 seconds.
const ONE_LOOK: Duration = Duration::from_secs(12);

/// Finds the PC with `name` and connects to it. Returns the connection, the address here and the
/// one there.
pub fn find(
    name: &str,
    pin: &str,
    ended: &AtomicBool,
) -> Result<(WiFiDirectDevice, Ipv4Addr, Ipv4Addr), String> {
    let start = Instant::now();
    let mut why = "it did not find the other PC with a Wi-Fi Direct search.".to_string();
    while start.elapsed() < SEARCH_FOR {
        let found = look(name, ended).map_err(|e| format!("Wi-Fi Direct search: {e}"))?;
        if ended.load(Ordering::Acquire) {
            return Err("Stopped.".into());
        }
        let Some(found) = found else { continue };
        let connected = parameters(0, true)
            .and_then(|how| connect(&found, &how, pin, ended))
            .and_then(|device| addresses(&device, ended).map(|(own, peer)| (device, own, peer)));
        match connected {
            Ok(connected) => return Ok(connected),
            Err(err) => {
                tracing::warn!(%err, "found the other PC, but the pairing failed");
                why = format!("found the other PC, but the pairing failed ({err}).");
            }
        }
        std::thread::sleep(Duration::from_millis(800));
    }
    Err(why)
}

/// Lets in a PC that found this one.
pub fn accept(
    device: &DeviceInformation,
    pin: &str,
    ended: &AtomicBool,
) -> WinResult<WiFiDirectDevice> {
    connect(device, &parameters(15, false)?, pin, ended)
}

/// Searches once. Comes back early when the PC is found.
fn look(name: &str, ended: &AtomicBool) -> WinResult<Option<DeviceInformation>> {
    let wanted = name.trim().to_lowercase();
    let kind = WiFiDirectDeviceSelectorType::AssociationEndpoint;
    let watcher =
        DeviceInformation::CreateWatcherAqsFilter(&WiFiDirectDevice::GetDeviceSelector2(kind)?)?;
    let (tx, rx) = flume::unbounded();
    let added = watcher.Added(&TypedEventHandler::new(
        move |_: Ref<DeviceWatcher>, device: Ref<DeviceInformation>| {
            if let Some(device) = device.as_ref() {
                let _ = tx.send(device.clone());
            }
            Ok(())
        },
    ))?;
    watcher.Start()?;
    let deadline = Instant::now() + ONE_LOOK;
    let mut found = None;
    while found.is_none() && Instant::now() < deadline && !ended.load(Ordering::Acquire) {
        let Ok(device) = rx.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        let name = device.Name().unwrap_or_default().to_string_lossy();
        tracing::info!(name, "a Wi-Fi Direct device is near");
        if !wanted.is_empty() && name.to_lowercase().contains(&wanted) {
            found = Some(device);
        }
    }
    let _ = watcher.Stop();
    let _ = watcher.RemoveAdded(added);
    Ok(found)
}

fn parameters(owner_intent: i16, show_pin: bool) -> WinResult<WiFiDirectConnectionParameters> {
    let parameters = WiFiDirectConnectionParameters::new()?;
    parameters.SetGroupOwnerIntent(owner_intent)?;
    let methods = parameters.PreferenceOrderedConfigurationMethods()?;
    methods.Clear()?;
    // The push button first, because it needs no number that both PCs have to agree on.
    methods.Append(WiFiDirectConfigurationMethod::PushButton)?;
    methods.Append(WiFiDirectConfigurationMethod::ProvidePin)?;
    if show_pin {
        methods.Append(WiFiDirectConfigurationMethod::DisplayPin)?;
    }
    Ok(parameters)
}

fn connect(
    device: &DeviceInformation,
    how: &WiFiDirectConnectionParameters,
    pin: &str,
    ended: &AtomicBool,
) -> WinResult<WiFiDirectDevice> {
    let go_on = || {
        if ended.load(Ordering::Acquire) {
            return Err(Error::from_hresult(ERROR_CANCELLED.to_hresult()));
        }
        Ok(())
    };
    let open = || WiFiDirectDevice::FromIdAsync2(&device.Id()?, how)?.join();
    go_on()?;
    let pairing = device.Pairing()?;
    if pairing.IsPaired()? {
        match open() {
            Ok(device) => return Ok(device),
            Err(err) => {
                tracing::info!(%err, "the old Wi-Fi Direct pairing does not work any more");
                pairing.UnpairAsync()?.join()?;
            }
        }
    }
    go_on()?;
    pair(&pairing, how, pin)?;
    go_on()?;
    open()
}

fn pair(
    pairing: &DeviceInformationPairing,
    how: &WiFiDirectConnectionParameters,
    pin: &str,
) -> WinResult<()> {
    let custom = pairing.Custom()?;
    let pin = HSTRING::from(pin);
    let asked = custom.PairingRequested(&TypedEventHandler::new(
        move |_: Ref<DeviceInformationCustomPairing>,
              args: Ref<DevicePairingRequestedEventArgs>| {
            let Some(args) = args.as_ref() else {
                return Ok(());
            };
            if args.PairingKind()? == DevicePairingKinds::ProvidePin {
                args.AcceptWithPin(&pin)
            } else {
                args.Accept()
            }
        },
    ))?;
    let kinds = DevicePairingKinds::ConfirmOnly
        | DevicePairingKinds::ProvidePin
        | DevicePairingKinds::ConfirmPinMatch
        | DevicePairingKinds::DisplayPin;
    let settings: IDevicePairingSettings = how.cast()?;
    let level = DevicePairingProtectionLevel::Encryption;
    let paired = custom
        .PairWithProtectionLevelAndSettingsAsync(kinds, level, &settings)
        .and_then(|pairing| pairing.join())
        .and_then(|result| result.Status());
    let _ = custom.RemovePairingRequested(asked);
    match paired? {
        DevicePairingResultStatus::Paired | DevicePairingResultStatus::AlreadyPaired => Ok(()),
        status => Err(Error::new(
            ERROR_CANCELLED.to_hresult(),
            format!("pairing status {}", status.0),
        )),
    }
}

/// Waits until both ends have an address.
fn addresses(device: &WiFiDirectDevice, ended: &AtomicBool) -> WinResult<(Ipv4Addr, Ipv4Addr)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !ended.load(Ordering::Acquire) {
        for pair in device.GetConnectionEndpointPairs()? {
            let own = pair.LocalHostName()?.RawName()?.to_string_lossy().parse();
            let peer = pair.RemoteHostName()?.RawName()?.to_string_lossy().parse();
            if let (Ok(own), Ok(peer)) = (own, peer) {
                return Ok((own, peer));
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(Error::new(
        ERROR_NOT_FOUND.to_hresult(),
        "the link got no address",
    ))
}
