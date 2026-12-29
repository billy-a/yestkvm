//! Display scale (100%, 125%, ...) of one monitor. Settings and other tools use the same two
//! requests to `DisplayConfig*DeviceInfo`, which Microsoft does not document, so everything that
//! depends on them has to work without them.

use crate::vdd_display::{active_config, source_name};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE, DisplayConfigGetDeviceInfo,
    DisplayConfigSetDeviceInfo,
};

/// What Windows offers, in this order.
const STEPS: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

const GET_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(-3);
const SET_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(-4);

/// All three count in [`STEPS`] from the scale Windows recommends for the monitor.
#[repr(C)]
#[derive(Default)]
struct GetScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min: i32,
    current: i32,
    max: i32,
}

#[repr(C)]
#[derive(Default)]
struct SetScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale: i32,
}

/// The scale to ask for, counted from the recommended one, and what it is in percent. The closest
/// one Windows offers for this monitor.
fn closest_step(min: i32, max: i32, percent: u32) -> Option<(i32, u32)> {
    (min..=max)
        .filter_map(|rel| {
            let step = usize::try_from(rel - min).ok()?;
            STEPS.get(step).map(|p| (rel, *p))
        })
        .min_by_key(|(_, p)| p.abs_diff(percent))
}

fn read(gdi: &str) -> Option<GetScale> {
    let path = active_config()
        .into_iter()
        .find(|p| source_name(p).eq_ignore_ascii_case(gdi))?;
    let mut req = GetScale {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: GET_SCALE,
            size: std::mem::size_of::<GetScale>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: `header.size` matches the enclosing request struct. Windows refuses types and sizes
    // it doesn't know.
    let ok = unsafe { DisplayConfigGetDeviceInfo(&raw mut req.header) } == 0;
    (ok && req.min <= 0 && req.max >= 0).then_some(req)
}

/// Gives the monitor the closest scale to `percent` that Windows offers for it, and returns that.
pub fn set_monitor_scale(gdi: &str, percent: u32) -> Result<u32, String> {
    let now = read(gdi).ok_or("Windows did not tell the scale of the virtual monitor")?;
    let (scale, percent) =
        closest_step(now.min, now.max, percent).ok_or("Windows offers no other scale")?;
    if scale == now.current {
        return Ok(percent);
    }
    let req = SetScale {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: SET_SCALE,
            size: std::mem::size_of::<SetScale>() as u32,
            ..now.header
        },
        scale,
    };
    // SAFETY: `header.size` matches the enclosing request struct.
    match unsafe { DisplayConfigSetDeviceInfo(&raw const req.header) } {
        0 => Ok(percent),
        code => Err(format!(
            "Windows did not change the scale of the virtual monitor (code {code})"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor_scale(gdi: &str) -> Option<u32> {
        let now = read(gdi)?;
        STEPS
            .get(usize::try_from(now.current - now.min).ok()?)
            .copied()
    }

    #[test]
    fn picks_the_closest_scale_the_monitor_allows() {
        // 150% is recommended and 100% to 225% are offered.
        let pick = |percent| closest_step(-2, 3, percent);
        assert_eq!(pick(150), Some((0, 150)));
        assert_eq!(pick(100), Some((-2, 100)));
        assert_eq!(pick(200), Some((2, 200)));
        assert_eq!(pick(500), Some((3, 225)));
        assert_eq!(pick(80), Some((-2, 100)));
        assert_eq!(closest_step(0, 0, 200), Some((0, 100)));
        assert_eq!(closest_step(0, 30, 500), Some((11, 500)));
    }

    #[test]
    #[ignore = "changes the scale of the virtual monitor and back; it has to be on and empty"]
    fn changes_the_scale_of_the_virtual_monitor() {
        let output = crate::probe_display_outputs()
            .into_iter()
            .find(|o| o.is_virtual)
            .expect("the virtual monitor is on");
        let before = monitor_scale(&output.monitor_id).unwrap();
        let other = if before == 125 { 100 } else { 125 };
        for wanted in [other, before] {
            assert_eq!(crate::scale_virtual_display(wanted), Ok(wanted));
            std::thread::sleep(std::time::Duration::from_millis(700));
            assert_eq!(monitor_scale(&output.monitor_id), Some(wanted));
            let now = crate::probe_display_outputs()
                .into_iter()
                .find(|o| o.is_virtual)
                .unwrap();
            assert_eq!(now.dpi_scale, wanted, "as apps see it");
            assert_eq!((now.x, now.y), (output.x, output.y));
        }
    }

    /// `cargo test -p kvm-stream -- --ignored --nocapture reads_the_scale`
    #[test]
    #[ignore = "reads the monitors of this PC"]
    fn reads_the_scale_of_every_monitor() {
        for output in crate::probe_display_outputs() {
            let raw = read(&output.monitor_id).map(|r| (r.min, r.current, r.max));
            println!(
                "{} {}x{} virtual={} {raw:?} {:?}%",
                output.monitor_id,
                output.width,
                output.height,
                output.is_virtual,
                monitor_scale(&output.monitor_id)
            );
        }
    }
}
