//! Keeps the default speakers and microphone when a virtual cable gets installed. Windows makes
//! new sound devices the default ones, and then nothing is heard any more.

use crate::windows::{Com, device_id, device_name, is_cable};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{GUID, HRESULT, IUnknown, PCWSTR, Result, interface};

const POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// What the sound settings of Windows use to change the default device. Microsoft doesn't document
/// it, but it has been the same since Windows 7 and there is no other way.
#[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: IUnknown {
    fn get_mix_format(&self) -> HRESULT;
    fn get_device_format(&self) -> HRESULT;
    fn reset_device_format(&self) -> HRESULT;
    fn set_device_format(&self) -> HRESULT;
    fn get_processing_period(&self) -> HRESULT;
    fn set_processing_period(&self) -> HRESULT;
    fn get_share_mode(&self) -> HRESULT;
    fn set_share_mode(&self) -> HRESULT;
    fn get_property_value(&self) -> HRESULT;
    fn set_property_value(&self) -> HRESULT;
    fn set_default_endpoint(&self, device: PCWSTR, role: ERole) -> HRESULT;
}

const PLACES: [(EDataFlow, ERole); 6] = [
    (eRender, eConsole),
    (eRender, eMultimedia),
    (eRender, eCommunications),
    (eCapture, eConsole),
    (eCapture, eMultimedia),
    (eCapture, eCommunications),
];

/// Ids of the default devices, one for each of `PLACES`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefaultDevices([Option<String>; PLACES.len()]);

fn devices() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn set_default(device: &str, role: ERole) -> Result<()> {
    let device: Vec<u16> = device.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let config: IPolicyConfig = CoCreateInstance(&POLICY_CONFIG, None, CLSCTX_ALL)?;
        config
            .set_default_endpoint(PCWSTR(device.as_ptr()), role)
            .ok()
    }
}

impl DefaultDevices {
    pub fn read() -> Self {
        let _com = Com::new();
        let devices = devices();
        Self(PLACES.map(|(flow, role)| {
            let devices = devices.as_ref().ok()?;
            let device = unsafe { devices.GetDefaultAudioEndpoint(flow, role) }.ok()?;
            device_id(&device).ok()
        }))
    }

    /// Makes them the default ones again wherever a virtual cable took their place.
    pub fn put_back(&self) {
        let _com = Com::new();
        let Ok(devices) = devices() else { return };
        for (before, (flow, role)) in self.0.iter().zip(PLACES) {
            let taken_by = unsafe { devices.GetDefaultAudioEndpoint(flow, role) }.ok();
            if let Some(before) = before
                && let Some(now) = taken_by
                && device_name(&now).is_ok_and(|name| is_cable(&name))
                && device_id(&now).is_ok_and(|now| now != *before)
                && let Err(e) = set_default(before, role)
            {
                tracing::warn!("could not restore the default sound device: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sets the default speakers to the ones that are the default already.
    #[test]
    #[ignore = "needs speakers"]
    fn windows_accepts_a_default_device() {
        let before = DefaultDevices::read();
        let _com = Com::new();
        for role in [0, 2] {
            let speakers = before.0[role].as_ref().expect("speakers");
            set_default(speakers, PLACES[role].1).unwrap();
        }
        before.put_back();
        assert_eq!(DefaultDevices::read(), before);
        assert!(set_default("no such device", eConsole).is_err());
    }
}
