//! Windows display topology for the virtual monitor: CCD detection, Extend / Detach without
//! elevation, evacuating windows before a detach, and `WM_DISPLAYCHANGE` notifications.

use crate::ViewingScreen;
use crate::monitor_scale::set_monitor_scale;
use kvm_core::{DisplayOutputInfo, DpiScale, VddState};
use std::time::{Duration, Instant};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS,
    QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_SAVE_TO_DATABASE, SDC_TOPOLOGY_EXTEND,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, GetLastError, HMODULE, HWND, LPARAM, LRESULT, POINT, POINTL, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{
    CDS_NORESET, CDS_TEST, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DEVMODEW,
    DISP_CHANGE_SUCCESSFUL, DISPLAYCONFIG_PATH_ACTIVE, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT,
    DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE,
    EnumDisplaySettingsExW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
    MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
    MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, EnumWindows, GA_ROOT, GWL_EXSTYLE,
    GWL_STYLE, GWLP_USERDATA, GetAncestor, GetClassNameW, GetCursorPos, GetMessageW,
    GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, IsHungAppWindow, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, MSG, RegisterClassW, SMTO_ABORTIFHUNG, SW_MAXIMIZE, SW_MINIMIZE,
    SW_SHOWMAXIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_NOZORDER, SendMessageTimeoutW, SetWindowLongPtrW, SetWindowPlacement, SetWindowPos,
    ShowWindow, ShowWindowAsync, TranslateMessage, WINDOW_EX_STYLE, WINDOWPLACEMENT,
    WM_DISPLAYCHANGE, WM_NULL, WNDCLASSW, WPF_ASYNCWINDOWPLACEMENT, WS_EX_TOOLWINDOW,
    WS_OVERLAPPED, WS_THICKFRAME, WindowFromPoint,
};
use windows::core::{BOOL, PCWSTR, w};

const TECH_INDIRECT_VIRTUAL: i32 = 17;
const PATH_MODE_IDX_INVALID: u32 = 0xFFFF_FFFF;

/// Extend and Detach can be requested at once (button, stream end, session end).
static TOPOLOGY: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Makes monitor and window coordinates physical pixels on this thread, whatever the DPI
/// awareness of the host process (the CLI has none).
pub(crate) struct DpiAware(DPI_AWARENESS_CONTEXT);

impl DpiAware {
    pub(crate) fn enter() -> Self {
        // SAFETY: Only changes the calling thread; the previous context is restored on drop.
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for DpiAware {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Restores the context returned by the matching call.
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

/// One CCD source-to-target path, reduced to what classification needs.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TargetPath {
    pub source_gdi: String,
    pub friendly: String,
    pub device_path: String,
    pub technology: i32,
    pub refresh_hz: u32,
    pub active: bool,
}

/// What one GDI source (`\\.\DISPLAYn`) is showing.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SourceInfo {
    /// Every active target on this source is virtual: a real separate virtual monitor.
    pub virtual_only: bool,
    /// A virtual target mirrors a physical one (Duplicate mode).
    pub mirrors_virtual: bool,
    pub friendly: String,
    pub device_path: String,
    pub refresh_hz: u32,
}

/// Matches Virtual Display Driver (`MTT1337`) and other `IddCx` virtual monitors. `INDIRECT_WIRED`
/// is deliberately not enough on its own because USB docks with real panels report it too.
pub fn is_virtual_target(friendly: &str, device_path: &str, technology: i32) -> bool {
    let friendly = friendly.to_ascii_lowercase();
    let path = device_path.to_ascii_lowercase();
    technology == TECH_INDIRECT_VIRTUAL
        || path.contains("#mtt1337")
        || [
            "vdd by mtt",
            "virtual display",
            "virtual monitor",
            "iddsample",
            "sudomaker",
            "parsec",
            "spacedesk",
        ]
        .iter()
        .any(|kw| friendly.contains(kw))
}

fn path_is_virtual(p: &TargetPath) -> bool {
    is_virtual_target(&p.friendly, &p.device_path, p.technology)
}

/// Classifies a GDI source from the active paths that feed it.
pub fn classify_source(paths: &[TargetPath], gdi: &str) -> Option<SourceInfo> {
    let on_source: Vec<&TargetPath> = paths
        .iter()
        .filter(|p| p.active && p.source_gdi.eq_ignore_ascii_case(gdi))
        .collect();
    let physical = on_source.iter().find(|p| !path_is_virtual(p));
    let has_virtual = on_source.iter().any(|p| path_is_virtual(p));
    let shown = physical.or_else(|| on_source.first())?;
    Some(SourceInfo {
        virtual_only: physical.is_none() && has_virtual,
        mirrors_virtual: physical.is_some() && has_virtual,
        friendly: shown.friendly.clone(),
        device_path: shown.device_path.clone(),
        refresh_hz: shown.refresh_hz,
    })
}

/// Driver presence as reported by Plug and Play.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DriverPresence {
    Started,
    Problem(u32),
    Missing { package_downloaded: bool },
}

/// Combines the live display paths with driver presence into one user-facing state.
pub fn vdd_state_from(paths: &[TargetPath], driver: DriverPresence) -> VddState {
    let active: Vec<&TargetPath> = paths.iter().filter(|p| p.active).collect();
    let mut mirrored = false;
    for p in active.iter().filter(|p| path_is_virtual(p)) {
        match classify_source(paths, &p.source_gdi) {
            Some(info) if info.virtual_only => return VddState::ExtendedActive,
            Some(info) if info.mirrors_virtual => mirrored = true,
            _ => {}
        }
    }
    if mirrored {
        return VddState::DuplicatedOnPrimary;
    }
    match driver {
        DriverPresence::Started => VddState::Detached,
        DriverPresence::Problem(_) => VddState::DriverDisabledOrError,
        DriverPresence::Missing {
            package_downloaded: true,
        } => VddState::PackageDownloaded,
        DriverPresence::Missing { .. } => VddState::NotInstalled,
    }
}

/// Top-left corner for the virtual monitor: it only touches the outer corner of the rightmost
/// physical one, so the local cursor and dragged windows still stop at the real screen edges.
/// Rectangles are `(left, top, right, bottom)`.
pub fn parking_position(physical: &[(i32, i32, i32, i32)]) -> Option<(i32, i32)> {
    physical.iter().map(|r| (r.2, r.3)).max()
}

fn utf16(buf: &[u16]) -> String {
    let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..nul])
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn query_config(
    flags: QUERY_DISPLAY_CONFIG_FLAGS,
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), String> {
    // The topology can change between the size query and the read, so retry a few times.
    for _ in 0..3 {
        let (mut np, mut nm) = (0u32, 0u32);
        // SAFETY: Out-pointers to locals.
        unsafe { GetDisplayConfigBufferSizes(flags, &raw mut np, &raw mut nm) }
            .ok()
            .map_err(|e| format!("GetDisplayConfigBufferSizes: {e}"))?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        // SAFETY: Buffers are sized to `np` / `nm` elements.
        let res = unsafe {
            QueryDisplayConfig(
                flags,
                &raw mut np,
                paths.as_mut_ptr(),
                &raw mut nm,
                modes.as_mut_ptr(),
                None,
            )
        };
        if res.is_ok() {
            paths.truncate(np as usize);
            modes.truncate(nm as usize);
            return Ok((paths, modes));
        }
    }
    Err("QueryDisplayConfig kept failing while the display layout was changing".into())
}

pub(crate) fn source_name(path: &DISPLAYCONFIG_PATH_INFO) -> String {
    let mut req = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: `header.size` matches the enclosing request struct.
    if unsafe { DisplayConfigGetDeviceInfo(&raw mut req.header) } == 0 {
        utf16(&req.viewGdiDeviceName)
    } else {
        String::new()
    }
}

fn to_target_path(path: &DISPLAYCONFIG_PATH_INFO) -> TargetPath {
    let mut req = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: `header.size` matches the enclosing request struct.
    let named = unsafe { DisplayConfigGetDeviceInfo(&raw mut req.header) } == 0;
    let rate = path.targetInfo.refreshRate;
    TargetPath {
        source_gdi: source_name(path),
        friendly: if named {
            utf16(&req.monitorFriendlyDeviceName)
        } else {
            String::new()
        },
        device_path: if named {
            utf16(&req.monitorDevicePath)
        } else {
            String::new()
        },
        technology: path.targetInfo.outputTechnology.0,
        refresh_hz: (rate.Numerator + rate.Denominator / 2)
            .checked_div(rate.Denominator)
            .unwrap_or(0),
        active: path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0,
    }
}

pub(crate) fn active_config() -> Vec<DISPLAYCONFIG_PATH_INFO> {
    query_config(QDC_ONLY_ACTIVE_PATHS)
        .map(|(paths, _)| paths)
        .unwrap_or_default()
}

/// Snapshot of the currently active display paths.
pub fn active_paths() -> Vec<TargetPath> {
    active_config().iter().map(to_target_path).collect()
}

fn has_extended_virtual(paths: &[TargetPath]) -> bool {
    vdd_state_from(
        paths,
        DriverPresence::Missing {
            package_downloaded: false,
        },
    ) == VddState::ExtendedActive
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Wakes the graphics cards and keeps them awake until the result is dropped. A layout change asks
/// every card, and while Windows waits for one that sleeps (the second card of a laptop) no program
/// can read or move the cursor. Waking it with a device first doesn't hold up anyone.
#[must_use]
fn wake_graphics_cards() -> Vec<ID3D11Device> {
    // SAFETY: Lists the adapters and creates plain devices on them; all results are checked.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return Vec::new();
        };
        (0..)
            .map_while(|i| factory.EnumAdapters1(i).ok())
            .filter(|card| {
                card.GetDesc1()
                    .is_ok_and(|d| d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0)
            })
            .filter_map(|card| {
                let mut device = None;
                D3D11CreateDevice(
                    &card,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_FLAG(0),
                    None,
                    D3D11_SDK_VERSION,
                    Some(&raw mut device),
                    None,
                    None,
                )
                .ok()?;
                device
            })
            .collect()
    }
}

/// Switches Windows to Extend when the virtual monitor is not already a separate desktop.
fn ensure_extended() -> Result<(), String> {
    if has_extended_virtual(&active_paths()) {
        return Ok(());
    }
    // SAFETY: Topology-only call; no arrays are supplied.
    let rc = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
    if rc == 0
        && wait_until(Duration::from_secs(4), || {
            has_extended_virtual(&active_paths())
        })
    {
        return Ok(());
    }

    // The stored extend layout may not include the virtual monitor: add its path explicitly.
    let (all, modes) = query_config(QDC_ALL_PATHS)?;
    let described: Vec<TargetPath> = all.iter().map(to_target_path).collect();
    let mut keep: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    for (path, info) in all.iter().zip(&described) {
        if info.active && !path_is_virtual(info) {
            keep.push(*path);
        }
    }
    let used_sources: Vec<String> = described
        .iter()
        .filter(|p| p.active && !path_is_virtual(p))
        .map(|p| p.source_gdi.clone())
        .collect();
    let mut virtual_path = all
        .iter()
        .zip(&described)
        .find(|(path, info)| {
            path_is_virtual(info)
                && path.targetInfo.targetAvailable.as_bool()
                && !used_sources
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(&info.source_gdi))
        })
        .map(|(path, _)| *path)
        .ok_or_else(|| {
            "No virtual monitor is available. Check that the Virtual Display Driver is enabled."
                .to_string()
        })?;
    virtual_path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    virtual_path.sourceInfo.Anonymous.modeInfoIdx = PATH_MODE_IDX_INVALID;
    virtual_path.targetInfo.Anonymous.modeInfoIdx = PATH_MODE_IDX_INVALID;
    keep.push(virtual_path);
    // SAFETY: Paths and modes come from the same `QueryDisplayConfig` snapshot.
    let rc = unsafe {
        SetDisplayConfig(
            Some(&keep),
            Some(&modes),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE,
        )
    };
    if wait_until(Duration::from_secs(4), || {
        has_extended_virtual(&active_paths())
    }) {
        Ok(())
    } else {
        Err(format!(
            "Windows did not extend onto the virtual monitor (SetDisplayConfig code {rc}). Open Display Settings and choose Extend."
        ))
    }
}

fn current_mode(gdi: &str, index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
    let name = wide(gdi);
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `name` is null terminated and `dmSize` is set.
    unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(name.as_ptr()),
            index,
            &raw mut mode,
            Default::default(),
        )
    }
    .as_bool()
    .then_some(mode)
}

/// The smallest of `modes` (width, height, Hz) that a screen of `want` pixels fits in, or the
/// largest there is. Of the same size the one closest to 60 Hz.
fn closest_mode(
    modes: impl Iterator<Item = (u32, u32, u32)>,
    want: (u32, u32),
) -> Option<(u32, u32, u32)> {
    modes.min_by_key(|(w, h, hz)| {
        let pixels = i64::from(*w) * i64::from(*h);
        let too_small = *w < want.0 || *h < want.1;
        (
            too_small,
            if too_small { -pixels } else { pixels },
            hz.abs_diff(60),
        )
    })
}

fn apply_mode(gdi: &str, mode: &DEVMODEW, flags: CDS_TYPE) -> bool {
    let name = wide(gdi);
    // SAFETY: `name` and `mode` outlive the synchronous call.
    unsafe {
        ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(mode), None, flags, None)
            == DISP_CHANGE_SUCCESSFUL
    }
}

/// Parks the virtual monitor and makes it as large as `want` (width, height), if given.
fn place_virtual(outputs: &[DisplayOutputInfo], want: Option<(u32, u32)>) -> Result<(), String> {
    let virt = outputs
        .iter()
        .find(|o| o.is_virtual)
        .ok_or_else(|| "virtual monitor disappeared after Extend".to_string())?;
    let physical: Vec<_> = outputs
        .iter()
        .filter(|o| !o.is_virtual)
        .map(|o| (o.x, o.y, o.x + o.width, o.y + o.height))
        .collect();
    let Some((x, y)) = parking_position(&physical) else {
        return Ok(());
    };

    let mut mode = current_mode(&virt.monitor_id, ENUM_CURRENT_SETTINGS)
        .ok_or_else(|| "cannot read the virtual monitor mode".to_string())?;
    let mut fields = DM_POSITION;
    // The driver starts at 800x600; give it a usable desktop when the peer size is unknown.
    let want = want.or_else(|| (mode.dmPelsWidth < 1280).then_some((1920, 1080)));
    let offered = (0u32..)
        .map_while(|i| current_mode(&virt.monitor_id, ENUM_DISPLAY_SETTINGS_MODE(i)))
        .map(|m| (m.dmPelsWidth, m.dmPelsHeight, m.dmDisplayFrequency));
    if let Some((width, height, hz)) = want.and_then(|want| closest_mode(offered, want)) {
        mode.dmPelsWidth = width;
        mode.dmPelsHeight = height;
        mode.dmDisplayFrequency = hz;
        fields |= DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
    }
    mode.dmFields = fields;
    mode.Anonymous1.Anonymous2.dmPosition = POINTL { x, y };

    if !apply_mode(&virt.monitor_id, &mode, CDS_TEST) {
        return Err("Windows rejected the virtual monitor position or resolution".into());
    }
    if !apply_mode(&virt.monitor_id, &mode, CDS_UPDATEREGISTRY | CDS_NORESET) {
        return Err("Windows could not store the virtual monitor layout".into());
    }
    // SAFETY: A null call commits the pending registry changes.
    unsafe {
        let _ = ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None);
    }
    Ok(())
}

fn virtual_monitor() -> Option<String> {
    crate::probe_display_outputs()
        .into_iter()
        .find(|o| o.is_virtual)
        .map(|o| o.monitor_id)
}

pub fn scale_virtual_display(percent: u32) -> Result<u32, String> {
    let _topology = TOPOLOGY.lock().unwrap_or_else(|e| e.into_inner());
    let gdi = virtual_monitor().ok_or("the virtual monitor is off")?;
    set_monitor_scale(&gdi, percent)
}

/// Makes the virtual monitor a separate desktop. Returns its GDI name.
/// Needs no elevation.
pub fn extend_virtual_display(screen: Option<ViewingScreen>) -> Result<String, String> {
    let _topology = TOPOLOGY.lock().unwrap_or_else(|e| e.into_inner());
    let _dpi = DpiAware::enter();
    let _awake = (!has_extended_virtual(&active_paths())).then(wake_graphics_cards);
    ensure_extended()?;
    let outputs = crate::probe_display_outputs();
    if let Err(err) = place_virtual(&outputs, screen.map(|s| (s.width, s.height))) {
        tracing::warn!(%err, "virtual monitor kept at its default position");
    }
    std::thread::sleep(Duration::from_millis(300));
    let gdi = virtual_monitor().ok_or("virtual monitor is not active after Extend")?;
    if let Some(screen) = screen
        && let Err(err) = set_monitor_scale(&gdi, screen.scale)
    {
        tracing::warn!(%err, "apps on the virtual monitor keep their own scale");
    }
    Ok(gdi)
}

struct Evacuation {
    virtual_rects: Vec<RECT>,
    work: RECT,
    moved: usize,
    stuck: usize,
}

fn center_inside(rect: RECT, areas: &[RECT]) -> bool {
    let (cx, cy) = (
        rect.left + (rect.right - rect.left) / 2,
        rect.top + (rect.bottom - rect.top) / 2,
    );
    areas
        .iter()
        .any(|a| cx >= a.left && cx < a.right && cy >= a.top && cy < a.bottom)
}

/// Fits a window of `size` inside `work`, keeping its offset from the monitor it leaves.
pub(crate) fn fit_into(work: (i32, i32, i32, i32), size: (i32, i32)) -> (i32, i32, i32, i32) {
    let (left, top, right, bottom) = work;
    let w = size.0.clamp(200, (right - left).max(200));
    let h = size.1.clamp(120, (bottom - top).max(120));
    let x = left + ((right - left - w) / 2).max(0);
    let y = top + ((bottom - top - h) / 2).max(0);
    (x, y, x + w, y + h)
}

unsafe extern "system" fn evacuate_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the `Evacuation` on the caller's stack for this synchronous enum.
    let ctx = unsafe { &mut *(lparam.0 as *mut Evacuation) };
    // SAFETY: Read-only queries on an enumerated top-level window.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut class = [0u16; 64];
        let len = GetClassNameW(hwnd, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..len]);
        if matches!(
            class.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            return BOOL(1);
        }
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &raw mut wp).is_err() {
            return BOOL(1);
        }
        let iconic = IsIconic(hwnd).as_bool();
        let mut rect = wp.rcNormalPosition;
        if !iconic && GetWindowRect(hwnd, &raw mut rect).is_err() {
            return BOOL(1);
        }
        if !center_inside(rect, &ctx.virtual_rects) {
            return BOOL(1);
        }
        let tool = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
        if tool && rect.right - rect.left < 64 {
            return BOOL(1);
        }
        let normal = wp.rcNormalPosition;
        let (l, t, r, b) = fit_into(
            (ctx.work.left, ctx.work.top, ctx.work.right, ctx.work.bottom),
            (normal.right - normal.left, normal.bottom - normal.top),
        );
        let maximized = !iconic && wp.showCmd == SW_SHOWMAXIMIZED.0 as u32;
        wp.rcNormalPosition = RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        };
        wp.showCmd = if iconic {
            SW_SHOWMINNOACTIVE.0 as u32
        } else {
            SW_SHOWNOACTIVATE.0 as u32
        };
        wp.flags |= WPF_ASYNCWINDOWPLACEMENT;
        if SetWindowPlacement(hwnd, &raw const wp).is_ok() {
            ctx.moved += 1;
            if maximized {
                let _ = ShowWindowAsync(hwnd, SW_MAXIMIZE);
            }
        } else {
            ctx.stuck += 1;
        }
    }
    BOOL(1)
}

/// Work area of the primary monitor in the workspace coordinates `SetWindowPlacement` takes:
/// relative to the work area origin.
fn primary_work_area() -> Option<ScreenRect> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Primary monitor lookup with a correctly sized `MONITORINFO`.
    unsafe {
        let primary = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        GetMonitorInfoW(primary, &raw mut info).as_bool().then(|| {
            let (dx, dy) = (
                info.rcWork.left - info.rcMonitor.left,
                info.rcWork.top - info.rcMonitor.top,
            );
            (
                info.rcWork.left - dx,
                info.rcWork.top - dy,
                info.rcWork.right - dx,
                info.rcWork.bottom - dy,
            )
        })
    }
}

/// Moves every window on a virtual monitor to the primary one. Returns `(moved, stuck)`; windows
/// owned by elevated processes cannot be moved and count as stuck.
pub fn evacuate_virtual_windows() -> (usize, usize) {
    let _dpi = DpiAware::enter();
    let virtual_rects: Vec<RECT> = crate::probe_display_outputs()
        .into_iter()
        .filter(|o| o.is_virtual)
        .map(|o| RECT {
            left: o.x,
            top: o.y,
            right: o.x + o.width,
            bottom: o.y + o.height,
        })
        .collect();
    if virtual_rects.is_empty() {
        return (0, 0);
    }
    let Some((left, top, right, bottom)) = primary_work_area() else {
        return (0, 0);
    };
    let mut ctx = Evacuation {
        virtual_rects,
        work: RECT {
            left,
            top,
            right,
            bottom,
        },
        moved: 0,
        stuck: 0,
    };
    // SAFETY: `ctx` outlives the synchronous enumeration.
    unsafe {
        let _ = EnumWindows(Some(evacuate_proc), LPARAM((&raw mut ctx) as isize));
    }
    (ctx.moved, ctx.stuck)
}

/// Rectangle as `(left, top, right, bottom)`.
pub type ScreenRect = (i32, i32, i32, i32);

/// Where a window was before it was parked.
#[derive(Clone, Copy)]
pub struct SavedPlacement(WINDOWPLACEMENT);

fn hwnd_from(window: u64) -> Result<HWND, String> {
    let hwnd = HWND(window as *mut std::ffi::c_void);
    // SAFETY: Validity checks only; a hung window would block the calls that follow.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return Err("the window was closed".into());
        }
        if IsHungAppWindow(hwnd).as_bool() {
            return Err("the app is not responding".into());
        }
    }
    Ok(hwnd)
}

/// Whether the app behind `hwnd` handles messages right now. Windows only calls it hung after five
/// seconds, and until then every call that waits for the window waits for the app.
fn answers(hwnd: HWND) -> bool {
    // SAFETY: Sends a message that does nothing and gives up after the timeout.
    unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            150,
            None,
        )
        .0 != 0
            || GetLastError() == ERROR_ACCESS_DENIED
    }
}

/// Like [`hwnd_from`], for calls that wait until the app has handled them.
fn answering(window: u64) -> Result<HWND, String> {
    let hwnd = hwnd_from(window)?;
    if answers(hwnd) {
        Ok(hwnd)
    } else {
        Err("the app is not responding".into())
    }
}

fn placement(hwnd: HWND) -> Result<WINDOWPLACEMENT, String> {
    let mut wp = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `length` is set.
    unsafe { GetWindowPlacement(hwnd, &raw mut wp) }
        .map_err(|e| format!("GetWindowPlacement: {e}"))?;
    Ok(wp)
}

/// Clamps `size` to the monitor and shifts `pos` so the whole window is on it.
/// Returns `(x, y, width, height)`.
fn fit_on_monitor(mon: ScreenRect, pos: (i32, i32), size: (i32, i32)) -> ScreenRect {
    let w = size.0.clamp(160, (mon.2 - mon.0).max(160));
    let h = size.1.clamp(120, (mon.3 - mon.1).max(120));
    (
        pos.0.min(mon.2 - w).max(mon.0),
        pos.1.min(mon.3 - h).max(mon.1),
        w,
        h,
    )
}

/// Whether the middle of `window` is inside one of `rects`. `None` when it no longer exists.
pub fn window_in_rects(window: u64, rects: &[ScreenRect]) -> Option<bool> {
    let _dpi = DpiAware::enter();
    let hwnd = HWND(window as *mut std::ffi::c_void);
    let mut rect = RECT::default();
    // SAFETY: Read-only queries; they fail for a closed window.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            rect = placement(hwnd).ok()?.rcNormalPosition;
        } else {
            GetWindowRect(hwnd, &raw mut rect).ok()?;
        }
    }
    let areas: Vec<RECT> = rects
        .iter()
        .map(|r| RECT {
            left: r.0,
            top: r.1,
            right: r.2,
            bottom: r.3,
        })
        .collect();
    Some(center_inside(rect, &areas))
}

/// Display scale in percent of the monitor that `window` is on.
pub fn window_scale(window: u64) -> Option<u32> {
    let _dpi = DpiAware::enter();
    let hwnd = hwnd_from(window).ok()?;
    let (mut x, mut y) = (0, 0);
    // SAFETY: Reads the DPI of a monitor into locals.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut x, &raw mut y).ok()?;
    }
    Some(DpiScale::from_dpi(x).0)
}

/// Shows `window` again without activating it, if it is minimized. Returns whether it was.
pub fn unminimize_window(window: u64) -> bool {
    let hwnd = HWND(window as *mut std::ffi::c_void);
    // SAFETY: Both calls fail harmlessly for a closed window.
    unsafe {
        if !IsIconic(hwnd).as_bool() {
            return false;
        }
        if answers(hwnd) {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        } else {
            let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
        }
    }
    true
}

/// Whether the cursor is on the Windows taskbar or one of its window previews.
pub fn cursor_on_taskbar() -> bool {
    let mut pos = POINT::default();
    // SAFETY: Read-only queries on whatever window is under the cursor.
    unsafe {
        if GetCursorPos(&raw mut pos).is_err() {
            return false;
        }
        let root = GetAncestor(WindowFromPoint(pos), GA_ROOT);
        let mut class = [0u16; 64];
        let len = GetClassNameW(root, &mut class).max(0) as usize;
        matches!(
            String::from_utf16_lossy(&class[..len]).as_str(),
            "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "TaskListThumbnailWnd"
                | "XamlExplorerHostIslandWindow"
        )
    }
}

pub fn is_minimized(window: u64) -> bool {
    // SAFETY: Read-only; false for a closed window.
    unsafe { IsIconic(HWND(window as *mut std::ffi::c_void)).as_bool() }
}

pub fn is_maximized(window: u64) -> bool {
    // SAFETY: Read-only; false for a closed window.
    unsafe { IsZoomed(HWND(window as *mut std::ffi::c_void)).as_bool() }
}

pub fn minimize_window(window: u64) {
    // SAFETY: Fails harmlessly for a closed window.
    unsafe {
        let _ = ShowWindowAsync(HWND(window as *mut std::ffi::c_void), SW_MINIMIZE);
    }
}

/// Moves `window` onto the virtual monitor at `rect` and returns where it was.
pub fn park_window(window: u64, rect: ScreenRect) -> Result<SavedPlacement, String> {
    let _dpi = DpiAware::enter();
    let hwnd = answering(window)?;
    let saved = placement(hwnd)?;
    let mut now = RECT::default();
    // SAFETY: Moves a live window; access is refused by Windows for elevated apps.
    unsafe {
        if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        GetWindowRect(hwnd, &raw mut now).map_err(|e| format!("GetWindowRect: {e}"))?;
        // The first move can rescale the window for the new DPI, so fit it again afterwards.
        for _ in 0..2 {
            let (x, y, w, h) = fit_on_monitor(
                rect,
                (rect.0 + 40, rect.1 + 40),
                (now.right - now.left, now.bottom - now.top),
            );
            SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE)
                .map_err(|e| format!("could not move the window: {e}"))?;
            let _ = GetWindowRect(hwnd, &raw mut now);
        }
    }
    if window_in_rects(window, &[rect]) == Some(true) {
        Ok(SavedPlacement(saved))
    } else {
        Err("the window did not move to the virtual monitor".into())
    }
}

/// Brings a parked window back to where it was, or to the middle of the primary monitor.
pub fn unpark_window(window: u64, saved: Option<SavedPlacement>) -> Result<(), String> {
    let _dpi = DpiAware::enter();
    let hwnd = hwnd_from(window)?;
    let mut target = match saved {
        Some(SavedPlacement(wp)) => wp,
        None => {
            let work = primary_work_area().ok_or("no primary monitor")?;
            let mut wp = placement(hwnd)?;
            let r = wp.rcNormalPosition;
            let (left, top, right, bottom) = fit_into(work, (r.right - r.left, r.bottom - r.top));
            wp.rcNormalPosition = RECT {
                left,
                top,
                right,
                bottom,
            };
            wp
        }
    };
    let maximized = target.showCmd == SW_SHOWMAXIMIZED.0 as u32;
    target.showCmd = SW_SHOWNOACTIVATE.0 as u32;
    if !answers(hwnd) {
        // It goes back once it answers again.
        target.flags |= WPF_ASYNCWINDOWPLACEMENT;
    }
    // SAFETY: Restores a placement Windows gave us. Twice, because crossing to a monitor with
    // another DPI rescales the window after the first call.
    unsafe {
        for _ in 0..2 {
            SetWindowPlacement(hwnd, &raw const target)
                .map_err(|e| format!("could not move the window back: {e}"))?;
        }
        if maximized {
            let _ = ShowWindowAsync(hwnd, SW_MAXIMIZE);
        }
    }
    Ok(())
}

/// `size`, made smaller in the same shape until it fits on `mon`.
fn shrink_to_fit(mon: ScreenRect, size: (i32, i32)) -> (i32, i32) {
    let (w, h) = (f64::from(size.0.max(1)), f64::from(size.1.max(1)));
    let scale = (f64::from(mon.2 - mon.0) / w)
        .min(f64::from(mon.3 - mon.1) / h)
        .min(1.0);
    ((w * scale).round() as i32, (h * scale).round() as i32)
}

/// Where a window on a real monitor was before it was resized for the peer's viewer.
#[derive(Copy, Clone)]
pub struct ResizedWindow {
    before: SavedPlacement,
    /// Its left top corner since then.
    at: (i32, i32),
}

/// Resizes `window` so its captured area is `size`, or that shape as large as its monitor allows.
/// On the virtual monitor at `rects` nobody sees that. On a real one it is undone later with
/// [`undo_resize`], which needs what this returns. `resized` is what it returned the last time.
pub fn resize_sent_window(
    window: u64,
    size: (i32, i32),
    rects: &[ScreenRect],
    resized: Option<ResizedWindow>,
) -> Option<ResizedWindow> {
    let _dpi = DpiAware::enter();
    let hwnd = hwnd_from(window).ok()?;
    let parked = rects
        .iter()
        .copied()
        .find(|r| window_in_rects(window, &[*r]) == Some(true));
    let mon = match parked {
        Some(mon) => mon,
        None => work_area_of(hwnd)?,
    };
    // SAFETY: Reads the style of a live window.
    let resizable = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32 & WS_THICKFRAME.0 != 0;
    if parked.is_none() && !resizable {
        return resized;
    }
    let before = SavedPlacement(placement(hwnd).ok()?);
    let size = shrink_to_fit(mon, size);
    let (mut outer, mut seen) = (RECT::default(), RECT::default());
    // SAFETY: Geometry queries and a resize on a live window.
    unsafe {
        if parked.is_none() && !IsIconic(hwnd).as_bool() {
            // Already right, or maximized for a viewer that is at least as large.
            let _ = DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut seen).cast(),
                std::mem::size_of::<RECT>() as u32,
            );
            let (w, h) = (seen.right - seen.left, seen.bottom - seen.top);
            let same = (w - size.0).abs() <= 2 && (h - size.1).abs() <= 2;
            let fills = IsZoomed(hwnd).as_bool() && (size.0 >= w - 2 || size.1 >= h - 2);
            if same || fills {
                return resized;
            }
        }
        if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
            if !answers(hwnd) {
                return resized;
            }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        if GetWindowRect(hwnd, &raw mut outer).is_err()
            || DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut seen).cast(),
                std::mem::size_of::<RECT>() as u32,
            )
            .is_err()
        {
            return resized;
        }
        // Windows draws an invisible resize border outside the visible frame.
        let border = (
            (outer.right - outer.left) - (seen.right - seen.left),
            (outer.bottom - outer.top) - (seen.bottom - seen.top),
        );
        let (x, y, w, h) = fit_on_monitor(mon, (seen.left, seen.top), size);
        let at = (x - (seen.left - outer.left), y - (seen.top - outer.top));
        let moved = SetWindowPos(
            hwnd,
            None,
            at.0,
            at.1,
            w + border.0,
            h + border.1,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
        if parked.is_some() || moved.is_err() {
            return resized;
        }
        Some(ResizedWindow {
            before: resized.map_or(before, |r| r.before),
            at,
        })
    }
}

/// Gives a window its size back after [`resize_sent_window`], unless someone moved it since.
pub fn undo_resize(window: u64, resized: ResizedWindow) {
    let _dpi = DpiAware::enter();
    let Ok(hwnd) = hwnd_from(window) else {
        return;
    };
    let mut now = RECT::default();
    // SAFETY: Reads the place of a live window.
    let known = unsafe { GetWindowRect(hwnd, &raw mut now) }.is_ok();
    let (x, y) = resized.at;
    if known
        && (now.left - x).abs() <= 2
        && (now.top - y).abs() <= 2
        && let Err(err) = unpark_window(window, Some(resized.before))
    {
        tracing::debug!(%err, "streamed window keeps its size");
    }
}

/// The part of `hwnd`'s monitor that the taskbar leaves free.
fn work_area_of(hwnd: HWND) -> Option<ScreenRect> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Monitor lookup with a correctly sized `MONITORINFO`.
    unsafe {
        GetMonitorInfoW(
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
            &raw mut info,
        )
        .as_bool()
        .then_some((
            info.rcWork.left,
            info.rcWork.top,
            info.rcWork.right,
            info.rcWork.bottom,
        ))
    }
}

/// Evacuates windows, then removes the virtual monitor from the desktop. Needs no elevation.
pub fn detach_virtual_display() -> Result<(usize, usize), String> {
    let _topology = TOPOLOGY.lock().unwrap_or_else(|e| e.into_inner());
    if !active_paths().iter().any(path_is_virtual) {
        return Ok((0, 0));
    }
    let _awake = wake_graphics_cards();
    let counts = evacuate_virtual_windows();
    // Window moves are posted asynchronously; give them time to land before the monitor goes.
    std::thread::sleep(Duration::from_millis(250));
    let (paths, modes) = query_config(QDC_ONLY_ACTIVE_PATHS)?;
    let keep: Vec<DISPLAYCONFIG_PATH_INFO> = paths
        .iter()
        .filter(|p| !path_is_virtual(&to_target_path(p)))
        .copied()
        .collect();
    if keep.is_empty() {
        return Err("The virtual monitor is the only display; leaving it attached.".into());
    }
    // SAFETY: Paths and modes come from the same `QueryDisplayConfig` snapshot.
    let rc = unsafe {
        SetDisplayConfig(
            Some(&keep),
            Some(&modes),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE,
        )
    };
    if wait_until(Duration::from_secs(4), || {
        !active_paths().iter().any(path_is_virtual)
    }) {
        Ok(counts)
    } else {
        Err(format!(
            "Could not detach the virtual monitor (SetDisplayConfig code {rc})."
        ))
    }
}

unsafe extern "system" fn watcher_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DISPLAYCHANGE {
        // SAFETY: User data is the leaked sender stored right after window creation.
        let tx = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const flume::Sender<()>;
        if !tx.is_null() {
            // SAFETY: The sender is leaked, so the pointer stays valid.
            let _ = unsafe { &*tx }.try_send(());
        }
    }
    // SAFETY: Default processing for everything else.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Starts a hidden top-level window that reports `WM_DISPLAYCHANGE`. The thread lives as long
/// as the process.
pub fn watch_display_changes() -> flume::Receiver<()> {
    let (tx, rx) = flume::bounded::<()>(1);
    let spawned = std::thread::Builder::new()
        .name("yestkvm-display-watch".into())
        .spawn(move || {
            let tx: &'static flume::Sender<()> = Box::leak(Box::new(tx));
            let class = w!("YestKvmDisplayWatch");
            // SAFETY: Registers a private class and pumps messages for a window on this thread.
            unsafe {
                let Ok(module) = GetModuleHandleW(None) else {
                    return;
                };
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(watcher_proc),
                    hInstance: module.into(),
                    lpszClassName: class,
                    ..Default::default()
                };
                let _ = RegisterClassW(&raw const wc);
                // Never shown. A message-only window would not receive the broadcast.
                let Ok(hwnd) = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    class,
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(module.into()),
                    None,
                ) else {
                    return;
                };
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, std::ptr::from_ref(tx) as isize);
                let mut msg = MSG::default();
                while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
            }
        });
    if let Err(err) = spawned {
        tracing::warn!(%err, "display change watcher unavailable");
    }
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Devices::Display::SDC_VALIDATE;
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

    #[test]
    #[ignore = "only says something while the second graphics card of this PC sleeps"]
    fn the_cursor_is_not_held_up_while_windows_looks_at_the_layout() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let done = AtomicBool::new(false);
        let longest = std::thread::scope(|s| {
            let watch = s.spawn(|| {
                let mut longest = Duration::ZERO;
                while !done.load(Ordering::Relaxed) {
                    let asked = Instant::now();
                    let mut at = POINT::default();
                    // SAFETY: Reads the cursor position into a local.
                    unsafe { GetCursorPos(&raw mut at) }.unwrap();
                    longest = longest.max(asked.elapsed());
                    std::thread::sleep(Duration::from_millis(2));
                }
                longest
            });
            let awake = wake_graphics_cards();
            println!("{} graphics cards", awake.len());
            // SAFETY: Only asks whether the layout is possible, nothing changes.
            unsafe { SetDisplayConfig(None, None, SDC_VALIDATE | SDC_TOPOLOGY_EXTEND) };
            done.store(true, Ordering::Relaxed);
            watch.join().unwrap()
        });
        println!("longest wait for the cursor: {longest:?}");
        assert!(longest < Duration::from_millis(200), "{longest:?}");
    }

    #[test]
    #[ignore = "opens a real window; run alone: cargo test -p kvm-stream -- --ignored minimize_and_show"]
    fn minimize_and_show_a_real_window() {
        let (window, _thread) = crate::win_viewer::spawn_self_test_source_window().unwrap();
        assert!(!is_minimized(window));
        assert!(!unminimize_window(window), "nothing to do when it is shown");
        minimize_window(window);
        std::thread::sleep(Duration::from_millis(300));
        assert!(is_minimized(window));
        assert!(unminimize_window(window));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!is_minimized(window));
        crate::win_viewer::close_hwnd(window);
    }

    #[test]
    fn the_virtual_monitor_is_large_enough_for_the_other_screen() {
        // What the driver offers, as Windows lists it.
        let modes = || {
            [
                (800, 600),
                (1366, 768),
                (1920, 1080),
                (2560, 1440),
                (3840, 2160),
            ]
            .into_iter()
            .flat_map(|(w, h)| [30, 60, 120].map(|hz| (w, h, hz)))
        };
        let pick = |w, h| closest_mode(modes(), (w, h));
        assert_eq!(pick(1920, 1080), Some((1920, 1080, 60)));
        assert_eq!(pick(2560, 1600), Some((3840, 2160, 60)), "a 16:10 laptop");
        assert_eq!(pick(1366, 768), Some((1366, 768, 60)));
        assert_eq!(
            pick(1080, 1920),
            Some((3840, 2160, 60)),
            "turned on its side"
        );
        assert_eq!(
            pick(5120, 2880),
            Some((3840, 2160, 60)),
            "nothing is as large"
        );
        assert_eq!(closest_mode(std::iter::empty(), (1920, 1080)), None);
    }

    #[test]
    fn a_viewer_larger_than_the_monitor_keeps_its_shape() {
        let full_hd = (0, 0, 1920, 1080);
        assert_eq!(shrink_to_fit(full_hd, (1200, 800)), (1200, 800));
        assert_eq!(shrink_to_fit(full_hd, (2560, 1528)), (1809, 1080));
        assert_eq!(
            shrink_to_fit((100, 0, 1100, 1080), (2000, 500)),
            (1000, 250)
        );
    }

    #[test]
    #[ignore = "opens a real window; run alone: cargo test -p kvm-stream -- --ignored app_on_a_real_monitor"]
    fn app_on_a_real_monitor_follows_the_viewer_and_goes_back() {
        let (window, _thread) = crate::win_viewer::spawn_self_test_source_window().unwrap();
        let _dpi = DpiAware::enter();
        let hwnd = HWND(window as *mut std::ffi::c_void);
        let outer = || {
            std::thread::sleep(Duration::from_millis(400));
            let mut r = RECT::default();
            // SAFETY: Reads the frame of the test's own window.
            unsafe { GetWindowRect(hwnd, &raw mut r) }.unwrap();
            r
        };
        let seen = || {
            std::thread::sleep(Duration::from_millis(400));
            let mut r = RECT::default();
            // SAFETY: Reads the visible frame of the test's own window.
            unsafe {
                DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    (&raw mut r).cast(),
                    std::mem::size_of::<RECT>() as u32,
                )
            }
            .unwrap();
            (r.right - r.left, r.bottom - r.top)
        };
        let close = |a: (i32, i32), b: (i32, i32)| {
            assert!(
                a.0.abs_diff(b.0) <= 2 && a.1.abs_diff(b.1) <= 2,
                "{a:?} {b:?}"
            );
        };
        let work = work_area_of(hwnd).unwrap();
        let before = outer();

        let own_size = seen();
        assert!(resize_sent_window(window, own_size, &[], None).is_none());

        let once = resize_sent_window(window, (1000, 700), &[], None);
        close(seen(), (1000, 700));
        // A viewer on a larger monitor.
        let huge = ((work.2 - work.0) * 2, (work.3 - work.1) * 2);
        let twice = resize_sent_window(window, huge, &[], once).unwrap();
        close(seen(), (work.2 - work.0, work.3 - work.1));
        undo_resize(window, twice);
        let after = outer();

        // Moved by someone at this PC: stays where they put it.
        let moved = resize_sent_window(window, (1000, 700), &[], None).unwrap();
        seen();
        // SAFETY: Moves the test's own window.
        unsafe { SetWindowPos(hwnd, None, 60, 50, 800, 600, SWP_NOZORDER | SWP_NOACTIVATE) }
            .unwrap();
        undo_resize(window, moved);
        let put = outer();

        // SAFETY: Maximizes the test's own window.
        unsafe {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
        outer();
        assert!(resize_sent_window(window, huge, &[], None).is_none());
        let still_maximized = is_maximized(window);
        crate::win_viewer::close_hwnd(window);
        assert_eq!(after, before);
        assert_eq!((put.left, put.top), (60, 50));
        assert!(still_maximized);
    }

    /// The main screen stands in for the virtual monitor here.
    #[test]
    #[ignore = "opens a real window; run alone: cargo test -p kvm-stream -- --ignored maximized_app"]
    fn maximized_app_goes_back_to_the_viewer_size() {
        let seen = |window: u64| {
            let mut r = RECT::default();
            // SAFETY: Reads the frame of the test's own window.
            unsafe {
                DwmGetWindowAttribute(
                    HWND(window as *mut std::ffi::c_void),
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    (&raw mut r).cast(),
                    std::mem::size_of::<RECT>() as u32,
                )
            }
            .unwrap();
            (r.right - r.left, r.bottom - r.top)
        };
        let (window, _thread) = crate::win_viewer::spawn_self_test_source_window().unwrap();
        let _dpi = DpiAware::enter();
        let screen = [(0, 0, 1600, 1000)];
        let _ = resize_sent_window(window, (900, 600), &screen, None);
        std::thread::sleep(Duration::from_millis(300));
        let before = seen(window);
        // SAFETY: Maximizes the test's own window.
        unsafe {
            let _ = ShowWindow(HWND(window as *mut std::ffi::c_void), SW_MAXIMIZE);
        }
        assert!(is_maximized(window));
        let _ = resize_sent_window(window, (900, 600), &[(0, 0, 4000, 3000)], None);
        std::thread::sleep(Duration::from_millis(500));
        let (zoomed, after) = (is_maximized(window), seen(window));
        crate::win_viewer::close_hwnd(window);
        // The reported frame can be a pixel off on a scaled screen.
        assert!(before.0.abs_diff(900) <= 1 && before.1.abs_diff(600) <= 1);
        assert!(!zoomed);
        assert_eq!(after, before);
    }

    /// Runs `action` while the thread of a window does not answer, and says how long it took.
    fn while_hung<T>(window: u64, action: impl FnOnce() -> T) -> Duration {
        // SAFETY: Asks the test's own window to sleep.
        unsafe {
            PostMessageW(
                Some(HWND(window as *mut std::ffi::c_void)),
                WM_APP + 77,
                WPARAM(2_000),
                LPARAM(0),
            )
        }
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let start = std::time::Instant::now();
        let _ = action();
        let took = start.elapsed();
        std::thread::sleep(Duration::from_millis(2_300).saturating_sub(took));
        took
    }

    /// These run in the loop that also moves the mouse.
    #[test]
    #[ignore = "opens a real window; run alone: cargo test -p kvm-stream -- --ignored an_app_that_hangs"]
    fn an_app_that_hangs_does_not_hold_up_the_mouse() {
        let place = |window: u64| {
            let mut rect = RECT::default();
            // SAFETY: Reads the place of the test's own window.
            unsafe { GetWindowRect(HWND(window as *mut std::ffi::c_void), &raw mut rect) }.unwrap();
            (rect.left, rect.top, rect.right, rect.bottom)
        };
        let _dpi = DpiAware::enter();
        let (window, _thread) = crate::win_viewer::spawn_self_test_source_window().unwrap();
        let screen = (300, 200, 1600, 1000);
        let before = place(window);
        let mut times = vec![(
            "park",
            while_hung(window, || {
                assert!(park_window(window, screen).is_err());
            }),
        )];
        assert_eq!(place(window), before, "a window that hangs stays");
        let saved = park_window(window, screen).unwrap();
        assert_ne!(place(window), before);
        times.push((
            "unpark",
            while_hung(window, || unpark_window(window, Some(saved)).unwrap()),
        ));
        assert_eq!(place(window), before, "it comes back when it answers again");
        times.push((
            "resize",
            while_hung(window, || {
                resize_sent_window(window, (700, 500), &[screen], None)
            }),
        ));
        assert_ne!(place(window), before, "resized when it answers again");
        times.push(("minimize", while_hung(window, || minimize_window(window))));
        assert!(is_minimized(window));
        times.push(("show", while_hung(window, || unminimize_window(window))));
        assert!(!is_minimized(window));
        crate::win_viewer::close_hwnd(window);
        eprintln!("{times:?}");
        for (what, took) in times {
            assert!(took < Duration::from_millis(400), "{what} took {took:?}");
        }
    }

    fn path(gdi: &str, friendly: &str, device: &str, active: bool) -> TargetPath {
        TargetPath {
            source_gdi: gdi.into(),
            friendly: friendly.into(),
            device_path: device.into(),
            technology: 5,
            refresh_hz: 60,
            active,
        }
    }

    const PANEL: &str = r"\\?\DISPLAY#BOE0D16#5&1";
    const VDD: &str = r"\\?\DISPLAY#MTT1337#1&2";

    #[test]
    fn duplicate_mode_never_marks_the_physical_source_virtual() {
        let paths = [
            path(r"\\.\DISPLAY1", "NE160QDM-NYM", PANEL, true),
            path(r"\\.\DISPLAY1", "VDD by MTT", VDD, true),
        ];
        let info = classify_source(&paths, r"\\.\DISPLAY1").unwrap();
        assert!(!info.virtual_only);
        assert!(info.mirrors_virtual);
        assert_eq!(info.friendly, "NE160QDM-NYM");
        assert_eq!(
            vdd_state_from(&paths, DriverPresence::Started),
            VddState::DuplicatedOnPrimary
        );
    }

    #[test]
    fn extended_source_is_virtual() {
        let paths = [
            path(r"\\.\DISPLAY1", "NE160QDM-NYM", PANEL, true),
            path(r"\\.\DISPLAY10", "VDD by MTT", VDD, true),
        ];
        assert!(
            classify_source(&paths, r"\\.\DISPLAY10")
                .unwrap()
                .virtual_only
        );
        assert!(
            !classify_source(&paths, r"\\.\DISPLAY1")
                .unwrap()
                .virtual_only
        );
        assert_eq!(
            vdd_state_from(&paths, DriverPresence::Started),
            VddState::ExtendedActive
        );
    }

    #[test]
    fn inactive_virtual_path_reports_driver_presence() {
        let paths = [
            path(r"\\.\DISPLAY1", "NE160QDM-NYM", PANEL, true),
            path(r"\\.\DISPLAY10", "VDD by MTT", VDD, false),
        ];
        let state = |d| vdd_state_from(&paths, d);
        assert_eq!(state(DriverPresence::Started), VddState::Detached);
        assert_eq!(
            state(DriverPresence::Problem(22)),
            VddState::DriverDisabledOrError
        );
        assert_eq!(
            state(DriverPresence::Missing {
                package_downloaded: true
            }),
            VddState::PackageDownloaded
        );
        assert_eq!(
            state(DriverPresence::Missing {
                package_downloaded: false
            }),
            VddState::NotInstalled
        );
    }

    #[test]
    fn usb_dock_panels_are_not_virtual() {
        assert!(!is_virtual_target(
            "DELL P2419H",
            r"\\?\DISPLAY#DELD0#1",
            16
        ));
    }

    #[test]
    fn virtual_monitor_only_touches_an_outer_corner() {
        assert_eq!(parking_position(&[(0, 0, 2560, 1600)]), Some((2560, 1600)));
        let stacked = [(0, 0, 1920, 1080), (0, 1080, 1920, 2160)];
        assert_eq!(parking_position(&stacked), Some((1920, 2160)));
        let side = [(0, 0, 1920, 1080), (-2560, 0, 0, 1440)];
        assert_eq!(parking_position(&side), Some((1920, 1080)));
        assert_eq!(parking_position(&[]), None);
    }

    #[test]
    fn resized_windows_stay_inside_the_monitor() {
        let mon = (100, 100, 2020, 1180);
        assert_eq!(
            fit_on_monitor(mon, (140, 140), (800, 600)),
            (140, 140, 800, 600)
        );
        assert_eq!(
            fit_on_monitor(mon, (140, 140), (1920, 1080)),
            (100, 100, 1920, 1080)
        );
        assert_eq!(
            fit_on_monitor(mon, (140, 140), (9000, 10)),
            (100, 140, 1920, 120)
        );
    }

    #[test]
    fn evacuated_windows_fit_inside_the_work_area() {
        assert_eq!(fit_into((0, 0, 1000, 800), (4000, 4000)), (0, 0, 1000, 800));
        assert_eq!(
            fit_into((0, 0, 1000, 800), (400, 200)),
            (300, 300, 700, 500)
        );
    }
}
