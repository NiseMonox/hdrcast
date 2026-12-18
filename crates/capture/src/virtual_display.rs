//! Virtual displays for a viewer in control (docs/design.md §9.4): on a Windows host with SudoVDA (SudoMaker's
//! Virtual Display Adapter) installed, a display just like the viewer's own screen (its resolution, refresh rate,
//! scale and HDR) is made, becomes the main display with the others moved out of the way, and is shared; once
//! nobody uses it, it is removed and the displays are as they were. The driver removes its displays by itself a few
//! seconds after the app stops pinging it, so a crash leaves none behind.
//!
//! The same viewer always gets the same display (its identity goes into the display's serial number), so Windows
//! keeps that display's settings for it, such as the brightness of SDR content in HDR mode.

/// What a virtual display is to be like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualMode {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    /// The scale of its desktop, in percent (100 = not scaled).
    pub scale_percent: u32,
    pub hdr: bool,
}

/// The smallest and largest displays made (what NVENC encodes, and what the driver takes).
const MIN_SIZE: u32 = 640;
const MAX_SIZE: u32 = 8192;
const MIN_REFRESH_MHZ: u32 = 23_000;
const MAX_REFRESH_MHZ: u32 = 500_000;

impl VirtualMode {
    /// The mode as it is made: within what the driver and the encoder take, an even size, a refresh rate of 60 Hz
    /// where none was said, and the Windows scale nearest to the one asked for.
    pub fn sanitized(self) -> Self {
        let even = |n: u32| n.clamp(MIN_SIZE, MAX_SIZE) & !1;
        let refresh_mhz = if self.refresh_mhz == 0 { 60_000 } else { self.refresh_mhz.clamp(MIN_REFRESH_MHZ, MAX_REFRESH_MHZ) };
        Self {
            width: even(self.width),
            height: even(self.height),
            refresh_mhz,
            scale_percent: nearest_scale(self.scale_percent),
            hdr: self.hdr,
        }
    }

    /// The refresh rate in whole Hz, as Windows' display settings count it (59.94 is 59).
    pub fn refresh_hz(&self) -> u32 {
        self.refresh_mhz / 1000
    }

    /// For the log: "3024x1964 at 120 Hz, scaled 200 %, HDR".
    pub fn describe(&self) -> String {
        let hz = f64::from(self.refresh_mhz) / 1000.0;
        let hz = if self.refresh_mhz % 1000 == 0 { format!("{hz:.0}") } else { format!("{hz:.2}") };
        format!(
            "{}x{} at {hz} Hz, scaled {} %, {}",
            self.width,
            self.height,
            self.scale_percent,
            if self.hdr { "HDR" } else { "SDR" }
        )
    }
}

/// The driver, as this computer has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverState {
    /// Installed, running and speaking a protocol this app knows: its version.
    Ready(String),
    /// Not installed (or not running).
    Missing,
    /// There, but not usable by this app: why.
    Unusable(String),
}

/// The scales Windows offers for a display, in percent.
pub const SCALE_STEPS: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// The Windows scale nearest to `percent` (100 for nothing said).
pub fn nearest_scale(percent: u32) -> u32 {
    if percent == 0 {
        return 100;
    }
    SCALE_STEPS.iter().copied().min_by_key(|step| step.abs_diff(percent)).unwrap_or(100)
}

/// Where the other displays go, given their top-left corners now, when a virtual display `size` big is the main
/// display at (0, 0): all moved together, so that they stay arranged as they were, and so that the one nearest the
/// top left touches the virtual display's bottom-right corner and nothing else of it. The pointer and windows keep
/// to the virtual display, and the host's own user still sees their displays.
pub fn isolated_positions(size: (i32, i32), others: &[(i32, i32)]) -> Vec<(i32, i32)> {
    // The corner nearest the top left: any display left of it is below it (or the sum would be smaller), and any
    // display above it is to its right, so after the move every display is right of or below the virtual one.
    let Some(&(cx, cy)) = others.iter().min_by_key(|(x, y)| (i64::from(*x) + i64::from(*y), *y)) else { return Vec::new() };
    others.iter().map(|&(x, y)| (x - cx + size.0, y - cy + size.1)).collect()
}

/// The longest identity that fits the driver's name fields (13 characters and a NUL).
#[cfg_attr(not(windows), allow(dead_code))]
const NAME_FIELD: usize = 14;

/// The display's serial number for the identity `id`: Windows tells displays apart by it.
pub fn serial_of(id: &[u8; 16]) -> String {
    let hex: String = id[..6].iter().map(|b| format!("{b:02X}")).collect();
    format!("H{hex}")
}

/// The driver's request to make a display: width, height and refresh rate (u32, millihertz), the display's GUID,
/// then its name and serial number as NUL-terminated ASCII in 14 bytes each (little-endian, as Windows lays the
/// structure out).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn add_request(mode: &VirtualMode, id: &[u8; 16], name: &str, serial: &str) -> [u8; 56] {
    let mut out = [0u8; 56];
    out[0..4].copy_from_slice(&mode.width.to_le_bytes());
    out[4..8].copy_from_slice(&mode.height.to_le_bytes());
    out[8..12].copy_from_slice(&mode.refresh_mhz.to_le_bytes());
    out[12..28].copy_from_slice(id);
    let ascii = |s: &str, field: &mut [u8]| {
        for (slot, c) in field.iter_mut().zip(s.chars().filter(char::is_ascii_graphic).take(NAME_FIELD - 1)) {
            *slot = c as u8;
        }
    };
    ascii(name, &mut out[28..42]);
    ascii(serial, &mut out[42..56]);
    out
}

/// The driver's answer to [`add_request`]: the adapter it put the display on (its LUID, low and high part) and the
/// display's target id there.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_add_answer(b: &[u8; 12]) -> (u32, i32, u32) {
    let low = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let high = i32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let target = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
    (low, high, target)
}

/// The driver's protocol is one this app speaks: 0.2 or a later 0.x (a later minor only adds requests).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn protocol_ok(major: u8, minor: u8) -> bool {
    major == 0 && minor >= 2
}

#[cfg(windows)]
use crate::win::virtual_display as imp;

#[cfg(not(windows))]
mod imp {
    use super::{DriverState, VirtualMode};

    pub(crate) fn driver_state() -> DriverState {
        DriverState::Missing
    }

    pub(crate) fn foreign_virtual_display(_own: Option<&VirtualDisplay>) -> Option<String> {
        None
    }

    pub(crate) struct VirtualDisplay {
        pub mode: VirtualMode,
        pub device_name: String,
    }

    impl VirtualDisplay {
        pub(crate) fn create(_id: [u8; 16], _mode: VirtualMode, _adapter: &str, _log: &dyn Fn(&str)) -> Result<Self, String> {
            Err("virtual displays are made on Windows only".to_string())
        }

        pub(crate) fn reshape(&mut self, _mode: VirtualMode, _log: &dyn Fn(&str)) -> Result<(), String> {
            Err("virtual displays are made on Windows only".to_string())
        }

        pub(crate) fn remove(self, _log: &dyn Fn(&str)) {}
    }

    pub(crate) fn remove_left_over(_id: [u8; 16], _log: &dyn Fn(&str)) {}
}

/// What the driver looks like on this computer.
pub fn driver_state() -> DriverState {
    imp::driver_state()
}

/// Another program's virtual display is on (a streaming host's such as Vibepollo or Apollo, which arranges the
/// displays around its own): which one. `own`: this app's, which does not count.
pub fn foreign_virtual_display(own: Option<&VirtualDisplay>) -> Option<String> {
    imp::foreign_virtual_display(own.map(|d| &d.inner))
}

/// A display left behind by a run of the app that ended before removing it, while another program kept the driver
/// awake: removed. Nothing happens when there is none.
pub fn remove_left_over(id: [u8; 16], log: &dyn Fn(&str)) {
    imp::remove_left_over(id, log)
}

/// A virtual display this app made. Remove it with [`VirtualDisplay::remove`]: dropped, it goes away when the driver
/// stops hearing from the app, but the displays are not arranged as they were.
pub struct VirtualDisplay {
    inner: imp::VirtualDisplay,
}

impl VirtualDisplay {
    /// Makes a display like `mode` (sanitized first) with the identity `id`, drawn by the GPU named `adapter` (the
    /// one that encodes; empty: the driver's choice), the main display with the others moved out of its way, with
    /// the mode's scale and HDR. `log` hears what was done.
    pub fn create(id: [u8; 16], mode: VirtualMode, adapter: &str, log: &dyn Fn(&str)) -> Result<Self, String> {
        Ok(Self { inner: imp::VirtualDisplay::create(id, mode.sanitized(), adapter, log)? })
    }

    /// Makes it again like `mode` (another size, say), arranged the same way.
    pub fn reshape(&mut self, mode: VirtualMode, log: &dyn Fn(&str)) -> Result<(), String> {
        self.inner.reshape(mode.sanitized(), log)
    }

    /// The name the capture engine knows it by (`\\.\DISPLAY9`).
    pub fn device_name(&self) -> &str {
        &self.inner.device_name
    }

    pub fn mode(&self) -> VirtualMode {
        self.inner.mode
    }

    /// Removes it and puts the displays back as they were before it was made.
    pub fn remove(self, log: &dyn Fn(&str)) {
        self.inner.remove(log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_are_made_within_reason() {
        let mac = VirtualMode { width: 3024, height: 1964, refresh_mhz: 120_000, scale_percent: 200, hdr: true };
        assert_eq!(mac.sanitized(), mac);
        let odd = VirtualMode { width: 1365, height: 100, refresh_mhz: 0, scale_percent: 133, hdr: false }.sanitized();
        assert_eq!((odd.width, odd.height, odd.refresh_mhz, odd.scale_percent), (1364, 640, 60_000, 125));
        let huge = VirtualMode { width: 20_000, height: 9000, refresh_mhz: 1_000_000, scale_percent: 900, hdr: false }.sanitized();
        assert_eq!((huge.width, huge.height, huge.refresh_mhz, huge.scale_percent), (8192, 8192, 500_000, 500));
        assert_eq!(mac.describe(), "3024x1964 at 120 Hz, scaled 200 %, HDR");
        let ntsc = VirtualMode { refresh_mhz: 59_940, hdr: false, ..mac };
        assert_eq!(ntsc.describe(), "3024x1964 at 59.94 Hz, scaled 200 %, SDR");
        assert_eq!(ntsc.refresh_hz(), 59);
    }

    #[test]
    fn scales_are_the_ones_windows_has() {
        assert_eq!(nearest_scale(0), 100);
        assert_eq!(nearest_scale(100), 100);
        assert_eq!(nearest_scale(112), 100);
        assert_eq!(nearest_scale(113), 125);
        assert_eq!(nearest_scale(275), 250, "halfway: the smaller");
        assert_eq!(nearest_scale(150), 150);
        assert_eq!(nearest_scale(200), 200);
        assert_eq!(nearest_scale(270), 250);
        assert_eq!(nearest_scale(280), 300);
        assert_eq!(nearest_scale(1000), 500);
    }

    #[test]
    fn the_other_displays_move_together_and_touch_the_virtual_one_at_a_corner() {
        // a 4K display at (0, 0) with a 1080p one to its left, a bit lower
        let others = [(0, 0), (-1920, 600)];
        let moved = isolated_positions((3024, 1964), &others);
        // the left one is nearest the top left (-1320 < 0): its corner goes to the virtual display's corner
        assert_eq!(moved, [(1920 + 3024, 1964 - 600), (3024, 1964)]);
        // nothing overlaps the virtual display, and only one corner touches it
        let sizes = [(3840, 2160), (1920, 1080)];
        for (&(x, y), &(w, h)) in moved.iter().zip(&sizes) {
            let overlaps = x < 3024 && y < 1964 && x + w > 0 && y + h > 0;
            assert!(!overlaps, "({x}, {y})");
            assert!(x >= 3024 || y >= 1964);
        }
        // one display: its corner at the virtual display's
        assert_eq!(isolated_positions((1920, 1080), &[(0, 0)]), [(1920, 1080)]);
        // displays above and to the left: still right of or below the virtual display
        let moved = isolated_positions((2560, 1440), &[(0, 0), (0, -1080), (-2560, 0)]);
        for (x, y) in moved {
            assert!(x >= 2560 || y >= 1440, "({x}, {y})");
        }
        assert!(isolated_positions((1920, 1080), &[]).is_empty());
    }

    #[test]
    fn the_driver_hears_the_request_as_its_structure_lays_it_out() {
        let mode = VirtualMode { width: 3024, height: 1964, refresh_mhz: 120_000, scale_percent: 200, hdr: true };
        let id = [0xA5; 16];
        let b = add_request(&mode, &id, "HdrCast", &serial_of(&id));
        assert_eq!(&b[0..4], &3024u32.to_le_bytes());
        assert_eq!(&b[4..8], &1964u32.to_le_bytes());
        assert_eq!(&b[8..12], &120_000u32.to_le_bytes());
        assert_eq!(&b[12..28], &id);
        assert_eq!(&b[28..36], b"HdrCast\0");
        assert_eq!(serial_of(&id), "HA5A5A5A5A5A5");
        assert_eq!(&b[42..56], b"HA5A5A5A5A5A5\0", "13 characters and the NUL");
        let long = add_request(&mode, &id, "a name far too long for it", "séríal 1");
        assert_eq!(&long[28..42], b"anamefartoolo\0", "13 printable characters at most");
        assert_eq!(&long[42..50], b"sral1\0\0\0", "printable ASCII only");
        let mut answer = [0u8; 12];
        answer[0..4].copy_from_slice(&0x1234u32.to_le_bytes());
        answer[4..8].copy_from_slice(&(-2i32).to_le_bytes());
        answer[8..12].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(parse_add_answer(&answer), (0x1234, -2, 7));
        assert!(protocol_ok(0, 2) && protocol_ok(0, 3) && !protocol_ok(0, 1) && !protocol_ok(1, 2));
    }
}
