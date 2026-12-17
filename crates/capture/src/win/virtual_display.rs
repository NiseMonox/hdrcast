//! SudoVDA, the virtual display driver of `crate::virtual_display`: requests (IOCTLs) on its device interface make
//! and remove displays, and Windows' display settings arrange them. The driver keeps its displays while somebody
//! pings it: its watchdog removes them all a few seconds after the last ping, so this app pings while it has one.
//!
//! `unsafe` here is FFI only; each block states what it relies on.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW, CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
    CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo, DISPLAYCONFIG_ADAPTER_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE,
    DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME,
};
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, LUID, POINTL};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplayDevicesW, EnumDisplaySettingsExW, CDS_NORESET, CDS_SET_PRIMARY, CDS_TYPE,
    CDS_UPDATEREGISTRY, DEVMODEW, DEVMODEW_0, DISPLAY_DEVICEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP,
    DISPLAY_DEVICE_PRIMARY_DEVICE, DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH,
    DM_POSITION, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

use super::display_config::query_paths;
use super::util::{error_text, to_wide, wide_to_string, DpiAwareThread, Handle};
use crate::virtual_display::{
    add_request, isolated_positions, parse_add_answer, protocol_ok, serial_of, DriverState, VirtualMode, SCALE_STEPS,
};

/// SudoVDA's device interface.
const INTERFACE: GUID = GUID::from_u128(0xe5bcc234_1e0c_418a_a0d4_ef8b7501414d);
// CTL_CODE(FILE_DEVICE_UNKNOWN, function, METHOD_BUFFERED, FILE_ANY_ACCESS)
const IOCTL_ADD: u32 = 0x0022_2000;
const IOCTL_REMOVE: u32 = 0x0022_2004;
const IOCTL_SET_RENDER_ADAPTER: u32 = 0x0022_2008;
const IOCTL_GET_WATCHDOG: u32 = 0x0022_200C;
const IOCTL_PING: u32 = 0x0022_2220;
const IOCTL_GET_PROTOCOL_VERSION: u32 = 0x0022_23FC;

/// The name the displays get (Windows shows it in its display settings).
const DISPLAY_NAME: &str = "HdrCast";
/// How long a display made takes at most to show up among the active ones, and one removed to go.
const APPEAR_WITHIN: Duration = Duration::from_secs(6);
const GO_WITHIN: Duration = Duration::from_secs(4);
/// Windows arranges the displays it knew as they were by itself once the virtual one is gone: given this long.
const SETTLE_WITHIN: Duration = Duration::from_secs(2);

/// Undocumented, as Windows' own display settings use them: the scale of a display's desktop, as steps from the one
/// Windows recommends for it.
const GET_DPI_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(-3);
const SET_DPI_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(-4);
/// Windows 11 24H2 on: HDR by itself (before it, "advanced color" is HDR).
const GET_ADVANCED_COLOR_INFO_2: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(15);
const SET_HDR_STATE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(16);

#[repr(C)]
struct DpiScaleGet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_relative: i32,
    current_relative: i32,
    max_relative: i32,
}

#[repr(C)]
struct DpiScaleSet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    relative: i32,
}

/// A packet that is a header and a 32-bit value (the HDR and advanced-color switches).
#[repr(C)]
struct Switch {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
}

/// DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO(_2): the flags, the color encoding, bits per channel, and (in _2 only) the
/// color mode (0 SDR, 1 WCG, 2 HDR).
#[repr(C)]
struct ColorInfo {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    flags: u32,
    encoding: i32,
    bits: u32,
    mode: u32,
}

fn header(kind: DISPLAYCONFIG_DEVICE_INFO_TYPE, size: usize, adapter: LUID, id: u32) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER { r#type: kind, size: size as u32, adapterId: adapter, id }
}

/// Asks Windows about a display: 0 when it answered (into `packet`).
///
/// # Safety
/// `packet` is a `#[repr(C)]` packet that starts with a [`header`] whose size is at most the packet's.
unsafe fn get_info<T>(packet: &mut T) -> i32 {
    // SAFETY: per the contract, Windows reads the header and writes at most `size` bytes of the packet.
    unsafe { DisplayConfigGetDeviceInfo(std::ptr::from_mut(packet).cast()) }
}

/// Tells Windows about a display: 0 when it took it.
///
/// # Safety
/// As for [`get_info`].
unsafe fn set_info<T>(packet: &T) -> i32 {
    // SAFETY: per the contract, Windows reads `size` bytes of the packet.
    unsafe { DisplayConfigSetDeviceInfo(std::ptr::from_ref(packet).cast()) }
}

/// The driver's device instance as device paths spell it (`ROOT#DISPLAY#0001`), from such a path.
fn instance_of(path: &str) -> String {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    path.rsplit_once("#{").map_or(path, |(instance, _)| instance).to_ascii_uppercase()
}

/// The paths of SudoVDA's device interfaces present (none when it is not installed).
fn interface_paths() -> Vec<String> {
    for _ in 0..3 {
        let mut len = 0u32;
        // SAFETY: valid out pointer and GUID for the call.
        let sized = unsafe {
            CM_Get_Device_Interface_List_SizeW(&mut len, &INTERFACE, PCWSTR::null(), CM_GET_DEVICE_INTERFACE_LIST_PRESENT)
        };
        if sized != CR_SUCCESS || len <= 1 {
            return Vec::new();
        }
        let mut buffer = vec![0u16; len as usize];
        // SAFETY: the buffer is as long as the slice says.
        let result =
            unsafe { CM_Get_Device_Interface_ListW(&INTERFACE, PCWSTR::null(), &mut buffer, CM_GET_DEVICE_INTERFACE_LIST_PRESENT) };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        if result != CR_SUCCESS {
            return Vec::new();
        }
        return buffer.split(|&c| c == 0).filter(|p| !p.is_empty()).map(String::from_utf16_lossy).collect();
    }
    Vec::new()
}

struct Driver {
    handle: Handle,
}

impl Driver {
    /// The driver, or None when it is not installed.
    fn open() -> Result<Option<Driver>, String> {
        let paths = interface_paths();
        let mut problem = None;
        for path in &paths {
            let wide = to_wide(path);
            // SAFETY: a NUL-terminated path that outlives the call; the handle returned is owned right below.
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            };
            match opened {
                // SAFETY: a valid handle that nobody else owns.
                Ok(handle) => return Ok(Some(Driver { handle: unsafe { Handle::from_raw(handle) } })),
                Err(e) => problem = Some(error_text(&e)),
            }
        }
        match problem {
            Some(e) => Err(format!("cannot open the virtual display driver: {e}")),
            None => Ok(None),
        }
    }

    fn ioctl(&self, code: u32, input: &[u8], output: &mut [u8]) -> Result<(), String> {
        let (in_len, out_len) = (input.len() as u32, output.len() as u32);
        let input = (!input.is_empty()).then_some(input.as_ptr() as *const c_void);
        let output = (out_len > 0).then_some(output.as_mut_ptr() as *mut c_void);
        let mut returned = 0u32;
        // SAFETY: the buffers are valid for their lengths for the whole call, which is synchronous (the handle was
        // not opened for overlapped I/O).
        unsafe { DeviceIoControl(self.handle.raw(), code, input, in_len, output, out_len, Some(&mut returned), None) }
            .map_err(|e| error_text(&e))
    }

    /// Major, minor and incremental version of its protocol.
    fn version(&self) -> Result<(u8, u8, u8), String> {
        let mut out = [0u8; 4];
        self.ioctl(IOCTL_GET_PROTOCOL_VERSION, &[], &mut out)?;
        Ok((out[0], out[1], out[2]))
    }

    /// Seconds without a ping after which it removes its displays (0 when it cannot say).
    fn watchdog_seconds(&self) -> u32 {
        let mut out = [0u8; 8];
        match self.ioctl(IOCTL_GET_WATCHDOG, &[], &mut out) {
            Ok(()) => u32::from_le_bytes([out[0], out[1], out[2], out[3]]),
            Err(_) => 0,
        }
    }

    fn ping(&self) -> bool {
        self.ioctl(IOCTL_PING, &[], &mut []).is_ok()
    }

    fn set_render_adapter(&self, luid: LUID) -> Result<(), String> {
        let mut input = [0u8; 8];
        input[0..4].copy_from_slice(&luid.LowPart.to_le_bytes());
        input[4..8].copy_from_slice(&luid.HighPart.to_le_bytes());
        self.ioctl(IOCTL_SET_RENDER_ADAPTER, &input, &mut [])
    }

    /// Makes the display: the adapter it is on and its target id there.
    fn add(&self, request: &[u8; 56]) -> Result<(LUID, u32), String> {
        let mut out = [0u8; 12];
        self.ioctl(IOCTL_ADD, request, &mut out)?;
        let (low, high, target) = parse_add_answer(&out);
        Ok((LUID { LowPart: low, HighPart: high }, target))
    }

    fn remove(&self, id: &[u8; 16]) -> Result<(), String> {
        self.ioctl(IOCTL_REMOVE, id, &mut [])
    }
}

/// Pings the driver often enough for its watchdog, until dropped.
struct Pinger {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Pinger {
    fn start(driver: Arc<Driver>) -> Pinger {
        let seconds = driver.watchdog_seconds();
        let every = if seconds == 0 { Duration::from_secs(1) } else { Duration::from_millis(u64::from(seconds) * 1000 / 3) }
            .max(Duration::from_millis(200));
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::Builder::new()
            .name("virtual-display".into())
            .spawn(move || {
                driver.ping();
                let mut last = Instant::now();
                while !stopped.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(50));
                    if last.elapsed() >= every {
                        driver.ping();
                        last = Instant::now();
                    }
                }
            })
            .ok();
        Pinger { stop, thread }
    }
}

impl Drop for Pinger {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) fn driver_state() -> DriverState {
    match Driver::open() {
        Ok(None) => DriverState::Missing,
        Err(e) => DriverState::Unusable(e),
        Ok(Some(driver)) => match driver.version() {
            Ok((major, minor, incremental)) if protocol_ok(major, minor) => {
                DriverState::Ready(format!("{major}.{minor}.{incremental}"))
            }
            Ok((major, minor, incremental)) => DriverState::Unusable(format!(
                "the virtual display driver speaks protocol {major}.{minor}.{incremental}, which this HdrCast does not"
            )),
            Err(e) => DriverState::Unusable(format!("the virtual display driver does not say its version: {e}")),
        },
    }
}

/// The adapter's device path (`\\?\ROOT#DISPLAY#0002#{…}` for a root-enumerated one).
fn adapter_path(adapter: LUID) -> Option<String> {
    let mut name = DISPLAYCONFIG_ADAPTER_NAME {
        header: header(DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME, size_of::<DISPLAYCONFIG_ADAPTER_NAME>(), adapter, 0),
        ..Default::default()
    };
    // SAFETY: the packet starts with its header, whose size is the packet's.
    (unsafe { get_info(&mut name) } == 0).then(|| wide_to_string(&name.adapterDevicePath))
}

/// The friendly name of the monitor on a path ("" when it has none).
fn monitor_name(path: &DISPLAYCONFIG_PATH_INFO) -> String {
    let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: header(
            DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(),
            path.targetInfo.adapterId,
            path.targetInfo.id,
        ),
        ..Default::default()
    };
    // SAFETY: as in `adapter_path`.
    if unsafe { get_info(&mut target) } != 0 {
        return String::new();
    }
    wide_to_string(&target.monitorFriendlyDeviceName).trim().to_string()
}

/// The GDI name of a path's source (`\\.\DISPLAY9`).
fn source_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: header(
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(),
            path.sourceInfo.adapterId,
            path.sourceInfo.id,
        ),
        ..Default::default()
    };
    // SAFETY: as in `adapter_path`.
    let ok = unsafe { get_info(&mut source) } == 0;
    let name = wide_to_string(&source.viewGdiDeviceName);
    (ok && !name.is_empty()).then_some(name)
}

/// A virtual display that is on, of a driver for them (root-enumerated `ROOT\DISPLAY\…` adapters, where SudoVDA and
/// the Sunshine Virtual Display Driver live), other than `own`.
pub(crate) fn foreign_virtual_display(own: Option<&VirtualDisplay>) -> Option<String> {
    let sudovda = interface_paths().first().map(|p| instance_of(p));
    for path in query_paths()? {
        let target = &path.targetInfo;
        if own.is_some_and(|d| d.adapter == target.adapterId && d.target == target.id) {
            continue;
        }
        let Some(adapter) = adapter_path(target.adapterId) else { continue };
        let instance = instance_of(&adapter);
        if !instance.starts_with("ROOT#DISPLAY#") {
            continue;
        }
        let monitor = monitor_name(&path);
        let monitor = if monitor.is_empty() { "a virtual display".to_string() } else { format!("the virtual display \"{monitor}\"") };
        return Some(if sudovda.as_deref() == Some(instance.as_str()) {
            format!("{monitor} of another program (SudoVDA)")
        } else {
            format!("{monitor} ({})", instance.replace('#', r"\"))
        });
    }
    None
}

/// The LUID of the GPU named `name` (as DXGI describes it).
fn adapter_luid(name: &str) -> Option<LUID> {
    // SAFETY: plain factory creation; the interface is reference counted by its wrapper.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    for index in 0.. {
        // SAFETY: plain COM calls on live interfaces; an error (DXGI_ERROR_NOT_FOUND) ends the enumeration.
        let adapter = unsafe { factory.EnumAdapters1(index) }.ok()?;
        // SAFETY: as above.
        let desc = unsafe { adapter.GetDesc1() }.ok()?;
        if wide_to_string(&desc.Description).trim().eq_ignore_ascii_case(name.trim()) {
            return Some(desc.AdapterLuid);
        }
    }
    None
}

/// Where a display is on the desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Placed {
    name: String,
    x: i32,
    y: i32,
    primary: bool,
}

/// The displays of the desktop, where they are.
fn placed_displays() -> Vec<Placed> {
    let mut out = Vec::new();
    for index in 0.. {
        let mut device = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        // SAFETY: a sized structure, valid for the call.
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0) }.as_bool() {
            break;
        }
        if !device.StateFlags.contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) {
            continue;
        }
        let name = wide_to_string(&device.DeviceName);
        let Some(mode) = current_mode(&name) else { continue };
        let position = position_of(&mode);
        out.push(Placed { name, x: position.x, y: position.y, primary: device.StateFlags.contains(DISPLAY_DEVICE_PRIMARY_DEVICE) });
    }
    out
}

fn current_mode(name: &str) -> Option<DEVMODEW> {
    mode_at(name, ENUM_CURRENT_SETTINGS)
}

fn mode_at(name: &str, which: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
    let wide = to_wide(name);
    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    // SAFETY: a NUL-terminated name and a sized structure, both valid for the call.
    unsafe { EnumDisplaySettingsExW(PCWSTR(wide.as_ptr()), which, &mut mode, ENUM_DISPLAY_SETTINGS_FLAGS(0)) }
        .as_bool()
        .then_some(mode)
}

fn position_of(mode: &DEVMODEW) -> POINTL {
    // SAFETY: for a display, EnumDisplaySettings fills the display variant of the union.
    unsafe { mode.Anonymous1.Anonymous2.dmPosition }
}

fn placed_at(mut mode: DEVMODEW, x: i32, y: i32) -> DEVMODEW {
    // SAFETY: as in `position_of`.
    let mut display = unsafe { mode.Anonymous1.Anonymous2 };
    display.dmPosition = POINTL { x, y };
    mode.Anonymous1 = DEVMODEW_0 { Anonymous2: display };
    mode
}

/// The refresh rates (whole Hz) the display offers at `width` x `height`.
fn refresh_rates(name: &str, width: u32, height: u32) -> Vec<u32> {
    let mut rates = Vec::new();
    for index in 0..4096 {
        let Some(mode) = mode_at(name, ENUM_DISPLAY_SETTINGS_MODE(index)) else { break };
        if mode.dmPelsWidth == width && mode.dmPelsHeight == height {
            rates.push(mode.dmDisplayFrequency);
        }
    }
    rates
}

/// Stores a display's settings, to be applied by [`apply_settings`].
fn store_settings(name: &str, mode: &DEVMODEW, flags: CDS_TYPE) -> Result<(), String> {
    let wide = to_wide(name);
    // SAFETY: a NUL-terminated name and a filled structure, both valid for the call.
    let result = unsafe { ChangeDisplaySettingsExW(PCWSTR(wide.as_ptr()), Some(mode as *const DEVMODEW), None, flags, None) };
    if result == DISP_CHANGE_SUCCESSFUL {
        Ok(())
    } else {
        Err(format!("Windows refused the settings of {name} ({})", result.0))
    }
}

/// Applies the settings stored for every display, at once.
fn apply_settings() -> Result<(), String> {
    // SAFETY: no device and no mode: applies what was stored with CDS_NORESET.
    let result = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
    if result == DISP_CHANGE_SUCCESSFUL {
        Ok(())
    } else {
        Err(format!("Windows could not arrange the displays ({})", result.0))
    }
}

/// Waits for the display on `adapter`'s target `target` to be on: its GDI name and its source (adapter and id).
fn wait_for(adapter: LUID, target: u32, within: Duration) -> Option<(String, LUID, u32)> {
    let start = Instant::now();
    let mut pause = Duration::from_millis(20);
    loop {
        for path in query_paths().unwrap_or_default() {
            if path.targetInfo.adapterId == adapter && path.targetInfo.id == target {
                if let Some(name) = source_name(&path) {
                    return Some((name, path.sourceInfo.adapterId, path.sourceInfo.id));
                }
            }
        }
        if start.elapsed() >= within {
            return None;
        }
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(250));
    }
}

/// Waits for the display `name` to leave the desktop.
fn wait_until_gone(name: &str, within: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < within {
        if !placed_displays().iter().any(|d| d.name.eq_ignore_ascii_case(name)) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Makes the virtual display `name` the main display, at `mode`'s size and the refresh rate nearest to its own, and
/// moves the others out of its way ([`isolated_positions`]), all in one change.
fn arrange(name: &str, mode: &VirtualMode, log: &dyn Fn(&str)) -> Result<(), String> {
    let rates = refresh_rates(name, mode.width, mode.height);
    let Some(hz) = rates.iter().copied().min_by_key(|hz| hz.abs_diff(mode.refresh_hz())) else {
        return Err(format!("the virtual display has no {}x{} mode", mode.width, mode.height));
    };
    let others: Vec<Placed> = placed_displays().into_iter().filter(|d| !d.name.eq_ignore_ascii_case(name)).collect();
    let corners: Vec<(i32, i32)> = others.iter().map(|d| (d.x, d.y)).collect();
    let moved = isolated_positions((mode.width as i32, mode.height as i32), &corners);

    let mut own = placed_at(current_mode(name).ok_or("the virtual display has no mode")?, 0, 0);
    own.dmPelsWidth = mode.width;
    own.dmPelsHeight = mode.height;
    own.dmDisplayFrequency = hz;
    own.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_POSITION;
    store_settings(name, &own, CDS_UPDATEREGISTRY | CDS_NORESET | CDS_SET_PRIMARY)?;
    for (display, (x, y)) in others.iter().zip(moved) {
        let Some(current) = current_mode(&display.name) else { continue };
        let mut placed = placed_at(current, x, y);
        placed.dmFields = DM_POSITION;
        store_settings(&display.name, &placed, CDS_UPDATEREGISTRY | CDS_NORESET)?;
    }
    apply_settings()?;
    let rest = match others.len() {
        0 => String::new(),
        1 => "; the other display moved to its bottom-right corner".to_string(),
        n => format!("; the other {n} displays moved to its bottom-right corner"),
    };
    log(&format!("[virtual] {name} is the main display now, {}x{} at {hz} Hz{rest}", mode.width, mode.height));
    Ok(())
}

/// Puts the displays where they were. Windows does that by itself once the virtual display is gone (it remembers
/// the arrangement of every set of displays): only when it did not are they placed again.
fn restore(saved: &[Placed], log: &dyn Fn(&str)) {
    let same = |now: &[Placed]| {
        saved.iter().all(|s| {
            !now.iter().any(|n| n.name.eq_ignore_ascii_case(&s.name))
                || now.iter().any(|n| n.name.eq_ignore_ascii_case(&s.name) && n.x == s.x && n.y == s.y && n.primary == s.primary)
        })
    };
    let start = Instant::now();
    while start.elapsed() < SETTLE_WITHIN {
        if same(&placed_displays()) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let now = placed_displays();
    let mut stored = 0;
    for s in saved {
        if !now.iter().any(|n| n.name.eq_ignore_ascii_case(&s.name)) {
            continue;
        }
        let Some(current) = current_mode(&s.name) else { continue };
        let mut placed = placed_at(current, s.x, s.y);
        placed.dmFields = DM_POSITION;
        let flags = if s.primary { CDS_UPDATEREGISTRY | CDS_NORESET | CDS_SET_PRIMARY } else { CDS_UPDATEREGISTRY | CDS_NORESET };
        match store_settings(&s.name, &placed, flags) {
            Ok(()) => stored += 1,
            Err(e) => log(&format!("[virtual] {e}")),
        }
    }
    match apply_settings() {
        Ok(()) if stored > 0 => log("[virtual] the displays are arranged as they were"),
        Ok(()) => {}
        Err(e) => log(&format!("[virtual] {e}: arrange the displays again in Windows' display settings")),
    }
}

/// Sets the scale of the desktop on the display whose source is `source` (adapter, id) to `percent`.
fn set_scale(source: (LUID, u32), percent: u32, log: &dyn Fn(&str)) {
    let Some(wanted) = SCALE_STEPS.iter().position(|&s| s == percent) else { return };
    let mut get = DpiScaleGet {
        header: header(GET_DPI_SCALE, size_of::<DpiScaleGet>(), source.0, source.1),
        min_relative: 0,
        current_relative: 0,
        max_relative: 0,
    };
    // SAFETY: the packet starts with its header, whose size is the packet's.
    let read = unsafe { get_info(&mut get) };
    if read != 0 {
        log(&format!("[virtual] Windows does not say the display's scale ({read}): it keeps its own"));
        return;
    }
    // the steps are counted from the recommended one, and the smallest is 100 %
    let recommended = -get.min_relative;
    let relative = wanted as i32 - recommended;
    if !(get.min_relative..=get.max_relative).contains(&relative) {
        log(&format!("[virtual] Windows does not offer {percent} % for the display: it keeps its own"));
        return;
    }
    if relative == get.current_relative {
        log(&format!("[virtual] the display is scaled {percent} %"));
        return;
    }
    let set = DpiScaleSet { header: header(SET_DPI_SCALE, size_of::<DpiScaleSet>(), source.0, source.1), relative };
    // SAFETY: as above.
    let result = unsafe { set_info(&set) };
    if result == 0 {
        log(&format!("[virtual] the display is scaled {percent} % now"));
    } else {
        log(&format!("[virtual] Windows did not scale the display to {percent} % ({result})"));
    }
}

/// Whether the display on `target` (adapter, id) shows HDR now, and whether it can.
fn hdr_state(target: (LUID, u32)) -> Option<(bool, bool)> {
    let mut info = ColorInfo {
        header: header(GET_ADVANCED_COLOR_INFO_2, size_of::<ColorInfo>(), target.0, target.1),
        flags: 0,
        encoding: 0,
        bits: 0,
        mode: 0,
    };
    // SAFETY: the packet starts with its header, whose size is the packet's.
    if unsafe { get_info(&mut info) } == 0 {
        // bit 4: HDR supported; mode 2: HDR
        return Some((info.mode == 2, info.flags & 0x10 != 0));
    }
    // before 24H2: bit 0 supported, bit 1 enabled (the packet has no mode)
    info.header = header(DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, size_of::<ColorInfo>() - 4, target.0, target.1);
    // SAFETY: as above; the size given leaves out the last field.
    if unsafe { get_info(&mut info) } == 0 {
        return Some((info.flags & 2 != 0, info.flags & 1 != 0));
    }
    None
}

/// Switches HDR on the display on `target` (adapter, id) on or off.
fn set_hdr(target: (LUID, u32), on: bool, log: &dyn Fn(&str)) {
    let word = if on { "on" } else { "off" };
    match hdr_state(target) {
        Some((now, _)) if now == on => {
            log(&format!("[virtual] HDR is {word} on the display"));
            return;
        }
        Some((_, false)) if on => {
            log("[virtual] the virtual display cannot show HDR: it stays SDR");
            return;
        }
        _ => {}
    }
    for kind in [SET_HDR_STATE, DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE] {
        let switch = Switch { header: header(kind, size_of::<Switch>(), target.0, target.1), value: on as u32 };
        // SAFETY: the packet starts with its header, whose size is the packet's.
        if unsafe { set_info(&switch) } == 0 {
            log(&format!("[virtual] HDR is {word} on the display now"));
            return;
        }
    }
    log(&format!("[virtual] Windows did not switch HDR {word} on the display"));
}

pub(crate) struct VirtualDisplay {
    pub mode: VirtualMode,
    pub device_name: String,
    id: [u8; 16],
    driver: Arc<Driver>,
    adapter: LUID,
    target: u32,
    /// Keeps the display: pings the driver until dropped.
    _pinger: Pinger,
    /// The displays as they were before this one was made.
    saved: Vec<Placed>,
}

impl VirtualDisplay {
    pub(crate) fn create(id: [u8; 16], mode: VirtualMode, adapter: &str, log: &dyn Fn(&str)) -> Result<Self, String> {
        let _dpi = DpiAwareThread::enter();
        let driver = Arc::new(Driver::open()?.ok_or("the virtual display driver (SudoVDA) is not installed")?);
        let (major, minor, incremental) = driver.version()?;
        if !protocol_ok(major, minor) {
            return Err(format!("the virtual display driver speaks protocol {major}.{minor}.{incremental}, which this HdrCast does not"));
        }
        // pinged from now on, so that the display is not removed while it is being arranged
        let pinger = Pinger::start(driver.clone());
        let saved = placed_displays();
        if !adapter.is_empty() {
            match adapter_luid(adapter).map(|luid| driver.set_render_adapter(luid)) {
                Some(Ok(())) => log(&format!("[virtual] the virtual display is drawn by {adapter}")),
                Some(Err(e)) => log(&format!("[virtual] the driver did not take {adapter} to draw the display ({e}): it picks one")),
                None => log(&format!("[virtual] cannot find {adapter}: the driver picks the GPU that draws the display")),
            }
        }
        let mut display = Self {
            mode,
            device_name: String::new(),
            id,
            driver,
            adapter: LUID::default(),
            target: u32::MAX,
            _pinger: pinger,
            saved,
        };
        if let Err(e) = display.add_and_arrange(log) {
            display.remove(log);
            return Err(e);
        }
        Ok(display)
    }

    fn add_and_arrange(&mut self, log: &dyn Fn(&str)) -> Result<(), String> {
        let request = add_request(&self.mode, &self.id, DISPLAY_NAME, &serial_of(&self.id));
        let (adapter, target) = self.driver.add(&request).map_err(|e| format!("the driver did not make the display: {e}"))?;
        self.adapter = adapter;
        self.target = target;
        let (name, source_adapter, source_id) =
            wait_for(adapter, target, APPEAR_WITHIN).ok_or("the virtual display did not show up in Windows")?;
        self.device_name = name;
        log(&format!("[virtual] made the virtual display {} ({})", self.device_name, self.mode.describe()));
        arrange(&self.device_name, &self.mode, log)?;
        set_scale((source_adapter, source_id), self.mode.scale_percent, log);
        set_hdr((adapter, target), self.mode.hdr, log);
        Ok(())
    }

    pub(crate) fn reshape(&mut self, mode: VirtualMode, log: &dyn Fn(&str)) -> Result<(), String> {
        let _dpi = DpiAwareThread::enter();
        let _ = self.driver.remove(&self.id);
        if !self.device_name.is_empty() {
            wait_until_gone(&self.device_name, GO_WITHIN);
        }
        self.mode = mode;
        self.device_name.clear();
        self.add_and_arrange(log)
    }

    pub(crate) fn remove(self, log: &dyn Fn(&str)) {
        let _dpi = DpiAwareThread::enter();
        let removed = self.driver.remove(&self.id);
        if self.device_name.is_empty() {
            // never showed up: nothing was arranged
            return;
        }
        match removed {
            Ok(()) if wait_until_gone(&self.device_name, GO_WITHIN) => {
                log(&format!("[virtual] removed the virtual display {}", self.device_name));
            }
            Ok(()) => log(&format!("[virtual] the virtual display {} is still there", self.device_name)),
            Err(e) => log(&format!("[virtual] the driver did not remove the virtual display ({e})")),
        }
        restore(&self.saved, log);
        // the pinger stops with `self`: the driver's watchdog would remove what is left
    }
}

pub(crate) fn remove_left_over(id: [u8; 16], log: &dyn Fn(&str)) {
    let Ok(Some(driver)) = Driver::open() else { return };
    if driver.remove(&id).is_ok() {
        log("[virtual] removed a virtual display left over from before");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_instances_are_read_from_device_paths() {
        assert_eq!(
            instance_of(r"\\?\ROOT#DISPLAY#0001#{e5bcc234-1e0c-418a-a0d4-ef8b7501414d}"),
            "ROOT#DISPLAY#0001"
        );
        assert_eq!(instance_of(r"\\?\root#display#0002#{5b45201d-f2f2-4f3b-85bb-30ff1f953599}"), "ROOT#DISPLAY#0002");
        assert_eq!(instance_of("PCI#VEN_10DE"), "PCI#VEN_10DE");
    }

    #[test]
    fn the_packets_have_the_sizes_windows_expects() {
        assert_eq!(size_of::<DISPLAYCONFIG_DEVICE_INFO_HEADER>(), 20);
        assert_eq!(size_of::<DpiScaleGet>(), 32);
        assert_eq!(size_of::<DpiScaleSet>(), 24);
        assert_eq!(size_of::<Switch>(), 24);
        assert_eq!(size_of::<ColorInfo>(), 36);
    }

    /// Reads the driver without changing anything: no display is made.
    #[test]
    fn the_driver_is_described_without_touching_the_displays() {
        match driver_state() {
            DriverState::Ready(version) => assert!(version.starts_with("0."), "{version}"),
            DriverState::Missing | DriverState::Unusable(_) => {}
        }
        let _ = foreign_virtual_display(None);
    }
}
