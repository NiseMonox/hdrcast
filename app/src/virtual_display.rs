//! The virtual display a viewer in control may have this computer make (docs/design.md §9.4), as the app keeps it:
//! one at most, for one viewer at a time, kept a little while after that viewer stops controlling this computer (a
//! viewer who reconnects gets it back as it was), and removed when sharing stops. Making and arranging it is
//! `hdrcast_capture::virtual_display`'s; which display the streams capture meanwhile is `share.rs`'s.

use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use hdrcast_capture::virtual_display::{self as vd, DriverState, VirtualDisplay, VirtualMode};
use hdrcast_control::displays::{Display, VirtualOffer, VirtualProblem, VirtualSpec, VIRTUAL};
use hdrcast_core::common::app_paths;
use hdrcast_core::group::keys::sha256;
use serde_json::{json, Value};

use crate::control_host::HostDisplay;

/// How long a virtual display stays once its viewer no longer controls this computer: their path may have broken,
/// they may take control back, or they join again (with a new delay, say). A viewer who stops watching (0.3.17
/// viewers say so in their BYE), or is disconnected, takes it with them at once.
pub const KEEP_UNUSED: Duration = Duration::from_secs(15);
/// The driver is looked at again this often (it may be installed or updated meanwhile).
const DRIVER_CHECK: Duration = Duration::from_secs(10);
/// Other programs' virtual displays are looked for again this often.
const FOREIGN_CHECK: Duration = Duration::from_secs(3);
/// Holds the identity of the display made until it is removed: a run that crashed while another program kept the
/// driver awake left it on, and the next run removes it.
const LEFT_OVER_FILE: &str = "virtual-display.txt";
/// What the display is called in the list a viewer in control gets (viewers from 0.3.16 on show their own words).
const LISTED_NAME: &str = "Virtual display";

/// The display's identity for a viewer: the same viewer (its device key) always gets the same display, so Windows
/// keeps that display's settings.
pub fn identity(owner: &str) -> [u8; 16] {
    let hash = sha256(format!("HdrCast virtual display\0{owner}").as_bytes());
    let mut id = [0u8; 16];
    id.copy_from_slice(&hash[..16]);
    id
}

/// The mode a viewer's screen asks for.
pub fn mode_of(spec: &VirtualSpec) -> VirtualMode {
    VirtualMode {
        width: u32::from(spec.width),
        height: u32::from(spec.height),
        refresh_mhz: spec.refresh_mhz,
        scale_percent: u32::from(spec.scale_percent),
        hdr: spec.hdr,
    }
    .sanitized()
}

fn left_over_path() -> PathBuf {
    app_paths::settings_file(LEFT_OVER_FILE)
}

fn remember(id: &[u8; 16]) {
    let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
    let _ = fs::write(left_over_path(), hex);
}

fn forget() {
    let _ = fs::remove_file(left_over_path());
}

fn parse_identity(text: &str) -> Option<[u8; 16]> {
    let text = text.trim();
    if text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(id)
}

/// A display a crashed run left on is removed (Windows then arranges the displays as before by itself).
pub fn clean_up_after_crash(log: &dyn Fn(&str)) {
    let Ok(text) = fs::read_to_string(left_over_path()) else { return };
    if let Some(id) = parse_identity(&text) {
        vd::remove_left_over(id, log);
    }
    forget();
}

/// The display made, and for whom.
pub struct Made {
    display: VirtualDisplay,
    /// The viewer's identity ("d:<device key>", or "p:<peer id>" for a viewer without a device key).
    owner: String,
    owner_name: String,
    /// When it is to go.
    leaving: Leaving,
}

/// When a virtual display nobody uses goes (§9.4).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Leaving {
    /// Since when nobody with its owner's identity controls this computer.
    unused_since: Option<Instant>,
    /// Its owner ended their session or was disconnected: it goes at the next look, without waiting.
    owner_gone: bool,
    /// Its removal is on its way.
    due: bool,
}

impl Leaving {
    /// True, once, when its removal should begin. `in_use`: its owner controls this computer now; `allowed`: the
    /// Share page's switch (off: it goes at once).
    fn due_now(&mut self, allowed: bool, in_use: bool, now: Instant) -> bool {
        if self.due {
            return false;
        }
        if allowed && in_use {
            *self = Leaving::default();
            return false;
        }
        let since = *self.unused_since.get_or_insert(now);
        if allowed && !self.owner_gone && now.saturating_duration_since(since) < KEEP_UNUSED {
            return false;
        }
        self.due = true;
        true
    }
}

impl Made {
    /// Removes it, and the displays are arranged as before.
    pub fn remove(self, log: &dyn Fn(&str)) {
        self.display.remove(log);
        forget();
    }
}

#[derive(Default)]
struct State {
    made: Option<Made>,
    driver: Option<(DriverState, Instant)>,
    foreign: Option<(Option<String>, Instant)>,
}

/// What [`VirtualDisplays::make`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The display the viewer had is already like that.
    Kept,
    /// Made, or made again like that (another display for Windows: whatever captured the old one lost it).
    Made,
}

pub struct VirtualDisplays {
    state: Mutex<State>,
    /// One change (making, reshaping, removing) at a time: each takes seconds.
    changing: Mutex<()>,
    /// What viewers were told last, said again while a change is under way.
    last_offer: Mutex<VirtualOffer>,
}

impl Default for VirtualDisplays {
    fn default() -> Self {
        Self { state: Mutex::default(), changing: Mutex::new(()), last_offer: Mutex::new(VirtualOffer::None) }
    }
}

impl VirtualDisplays {
    /// Held while one is made, made again or removed.
    pub fn changing(&self) -> MutexGuard<'_, ()> {
        self.changing.lock().unwrap()
    }

    /// The driver, looked at again every [`DRIVER_CHECK`].
    pub fn driver(&self) -> DriverState {
        let mut state = self.state.lock().unwrap();
        if let Some((driver, at)) = &state.driver {
            if at.elapsed() < DRIVER_CHECK {
                return driver.clone();
            }
        }
        let driver = vd::driver_state();
        state.driver = Some((driver.clone(), Instant::now()));
        driver
    }

    /// Another program's virtual display that is on now (a streaming host's), which makes making one a bad idea:
    /// both would arrange the displays.
    pub fn foreign(&self) -> Option<String> {
        let mut state = self.state.lock().unwrap();
        let found = vd::foreign_virtual_display(state.made.as_ref().map(|m| &m.display));
        state.foreign = Some((found.clone(), Instant::now()));
        found
    }

    /// [`VirtualDisplays::foreign`] as looked at last, looked at again when that is [`FOREIGN_CHECK`] ago.
    fn foreign_lately(state: &mut State) -> Option<String> {
        if state.foreign.as_ref().is_none_or(|(_, at)| at.elapsed() >= FOREIGN_CHECK) {
            let found = vd::foreign_virtual_display(state.made.as_ref().map(|m| &m.display));
            state.foreign = Some((found, Instant::now()));
        }
        state.foreign.as_ref().and_then(|(found, _)| found.clone())
    }

    /// Whether a viewer in control can have one now; `allowed`: the Share page's switch.
    pub fn offer(&self, allowed: bool) -> VirtualOffer {
        if !cfg!(windows) {
            return VirtualOffer::None;
        }
        if !allowed {
            return VirtualOffer::Unavailable(VirtualProblem::Off);
        }
        if !matches!(self.driver(), DriverState::Ready(_)) {
            return VirtualOffer::Unavailable(VirtualProblem::NoDriver);
        }
        // while one is being made or removed, what was said last stands: the display may be half there
        let Ok(_free) = self.changing.try_lock() else { return *self.last_offer.lock().unwrap() };
        let offer = {
            let mut state = self.state.lock().unwrap();
            if state.made.is_some() || Self::foreign_lately(&mut state).is_none() {
                VirtualOffer::Offered
            } else {
                VirtualOffer::Unavailable(VirtualProblem::Busy)
            }
        };
        *self.last_offer.lock().unwrap() = offer;
        offer
    }

    /// The virtual display as the list a viewer in control gets has it, while there is one.
    pub fn listed(&self) -> Option<HostDisplay> {
        let state = self.state.lock().unwrap();
        let made = state.made.as_ref()?;
        let mode = made.display.mode();
        let short = |n: u32| u16::try_from(n).unwrap_or(u16::MAX);
        Some(HostDisplay {
            device_name: made.display.device_name().to_string(),
            display: Display {
                id: VIRTUAL,
                name: LISTED_NAME.to_string(),
                width: short(mode.width),
                height: short(mode.height),
                refresh_hz: short((mode.refresh_mhz + 500) / 1000),
                hdr: mode.hdr,
            },
        })
    }

    /// The display there is: whose it is (identity, name), its device name and mode.
    pub fn current(&self) -> Option<(String, String, String, VirtualMode)> {
        let state = self.state.lock().unwrap();
        let made = state.made.as_ref()?;
        Some((made.owner.clone(), made.owner_name.clone(), made.display.device_name().to_string(), made.display.mode()))
    }

    /// Makes a display like `mode` for `owner` (named `owner_name`), drawn by the GPU named `adapter`; when they
    /// have one already, it stays, made again if it is not like `mode`. Call with [`VirtualDisplays::changing`]
    /// held, and only when nobody else has one.
    pub fn make(&self, owner: &str, owner_name: &str, mode: VirtualMode, adapter: &str, log: &dyn Fn(&str)) -> Result<Outcome, String> {
        let existing = self.state.lock().unwrap().made.take();
        let made = match existing {
            Some(mut made) if made.owner == owner => {
                made.owner_name = owner_name.to_string();
                made.leaving = Leaving::default();
                if made.display.mode() == mode {
                    self.state.lock().unwrap().made = Some(made);
                    return Ok(Outcome::Kept);
                }
                log(&format!("[virtual] making the virtual display again for {owner_name}: {}", mode.describe()));
                if let Err(e) = made.display.reshape(mode, log) {
                    made.remove(log);
                    return Err(e);
                }
                made
            }
            Some(other) => {
                self.state.lock().unwrap().made = Some(other);
                return Err("another viewer's virtual display is in use".to_string());
            }
            None => {
                let id = identity(owner);
                remember(&id);
                log(&format!("[virtual] making a virtual display for {owner_name}: {}", mode.describe()));
                match VirtualDisplay::create(id, mode, adapter, log) {
                    Ok(display) => Made { display, owner: owner.to_string(), owner_name: owner_name.to_string(), leaving: Leaving::default() },
                    Err(e) => {
                        forget();
                        return Err(e);
                    }
                }
            }
        };
        self.state.lock().unwrap().made = Some(made);
        Ok(Outcome::Made)
    }

    /// Takes the display out, to be removed (`Made::remove`) once nothing captures it.
    pub fn take(&self) -> Option<Made> {
        self.state.lock().unwrap().made.take()
    }

    /// With every status tick: `in_control` are the identities of the viewers who control this computer now. True,
    /// once, when the display has been unused for [`KEEP_UNUSED`] (at once when virtual displays were switched off,
    /// `allowed` false, or its owner left: [`VirtualDisplays::owner_left`]): its removal should begin.
    pub fn due_for_removal(&self, allowed: bool, in_control: &[String]) -> bool {
        let mut state = self.state.lock().unwrap();
        let Some(made) = state.made.as_mut() else { return false };
        let in_use = in_control.contains(&made.owner);
        made.leaving.due_now(allowed, in_use, Instant::now())
    }

    /// Its owner stopped watching for good or was disconnected (their path did not just break, and they do not
    /// join again): it goes at the next [`VirtualDisplays::due_for_removal`] rather than [`KEEP_UNUSED`] later,
    /// unless they control this computer again by then.
    pub fn owner_left(&self, owner: &str) {
        if let Some(made) = self.state.lock().unwrap().made.as_mut().filter(|m| m.owner == owner) {
            made.leaving.owner_gone = true;
        }
    }

    /// Its removal was found due ([`VirtualDisplays::due_for_removal`]) and its viewer has not had it back since.
    pub fn still_leaving(&self) -> bool {
        self.state.lock().unwrap().made.as_ref().is_some_and(|m| m.leaving.due)
    }

    /// For the Share page: the driver, the display there is, and another program's in the way.
    pub fn status(&self, allowed: bool) -> Value {
        if !cfg!(windows) {
            return json!({ "supported": false });
        }
        let driver = self.driver();
        let (name, version, problem) = match &driver {
            DriverState::Ready(version) => ("ready", Some(version.clone()), None),
            DriverState::Missing => ("missing", None, None),
            DriverState::Unusable(why) => ("unusable", None, Some(why.clone())),
        };
        let mut state = self.state.lock().unwrap();
        let active = state.made.as_ref().map(|m| {
            let mode = m.display.mode();
            json!({
                "viewer": m.owner_name,
                "width": mode.width,
                "height": mode.height,
                "hz": (mode.refresh_mhz + 500) / 1000,
                "scale": mode.scale_percent,
                "hdr": mode.hdr,
                "deviceName": m.display.device_name(),
            })
        });
        // only worth saying while it keeps a viewer from having one
        let busy = if allowed && active.is_none() && matches!(driver, DriverState::Ready(_)) {
            Self::foreign_lately(&mut state)
        } else {
            None
        };
        json!({
            "supported": true,
            "allowed": allowed,
            "driver": name,
            "version": version,
            "problem": problem,
            "active": active,
            "busy": busy,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_viewer_always_gets_the_same_identity_and_another_viewer_another() {
        let a = identity("d:AAAA");
        assert_eq!(a, identity("d:AAAA"));
        assert_ne!(a, identity("d:AAAB"));
        assert_ne!(a, identity("p:AAAA"));
        let hex: String = a.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(parse_identity(&format!("{hex}\n")), Some(a));
        assert_eq!(parse_identity("12"), None);
        assert_eq!(parse_identity(&"zz".repeat(16)), None);
    }

    #[test]
    fn a_viewers_screen_becomes_a_mode_windows_can_make() {
        let mac = VirtualSpec { width: 3024, height: 1964, refresh_mhz: 120_000, scale_percent: 200, hdr: true };
        assert_eq!(
            mode_of(&mac),
            VirtualMode { width: 3024, height: 1964, refresh_mhz: 120_000, scale_percent: 200, hdr: true }
        );
        let odd = VirtualSpec { width: 1365, height: 767, refresh_mhz: 59_940, scale_percent: 133, hdr: false };
        let mode = mode_of(&odd);
        assert_eq!((mode.width, mode.height, mode.scale_percent), (1364, 766, 125));
    }

    #[test]
    fn nothing_is_offered_where_it_is_not_allowed_and_an_unused_display_goes_after_a_while() {
        let displays = VirtualDisplays::default();
        if cfg!(windows) {
            assert_eq!(displays.offer(false), VirtualOffer::Unavailable(VirtualProblem::Off));
        } else {
            assert_eq!(displays.offer(true), VirtualOffer::None);
        }
        assert!(displays.listed().is_none() && displays.current().is_none());
        assert!(!displays.due_for_removal(true, &[]), "none to remove");
        displays.owner_left("d:AAAA");
        assert!(!displays.still_leaving());
        assert_eq!(displays.status(false)["supported"], json!(cfg!(windows)));
    }

    #[test]
    fn an_unused_display_goes_after_a_while_and_at_once_when_its_viewer_left() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        // in use it stays; unused, it goes KEEP_UNUSED later, and that is said once
        let mut leaving = Leaving::default();
        assert!(!leaving.due_now(true, true, at(0)));
        assert!(!leaving.due_now(true, false, at(1)));
        assert!(!leaving.due_now(true, false, at(15)));
        assert!(leaving.due_now(true, false, at(16)));
        assert!(!leaving.due_now(true, false, at(17)), "said once");
        // taken back in time, it stays, and the wait starts again
        let mut leaving = Leaving::default();
        assert!(!leaving.due_now(true, false, at(0)));
        assert!(!leaving.due_now(true, true, at(10)));
        assert!(!leaving.due_now(true, false, at(20)));
        assert!(!leaving.due_now(true, false, at(34)));
        assert!(leaving.due_now(true, false, at(35)));
        // its viewer ended the session or was disconnected: at once
        let mut leaving = Leaving::default();
        assert!(!leaving.due_now(true, true, at(0)));
        leaving.owner_gone = true;
        assert!(leaving.due_now(true, false, at(1)));
        // unless they control this computer again by then (another session of theirs): the wait starts afresh
        let mut leaving = Leaving { owner_gone: true, ..Leaving::default() };
        assert!(!leaving.due_now(true, true, at(0)));
        assert!(!leaving.due_now(true, false, at(1)));
        assert!(leaving.due_now(true, false, at(16)));
        // virtual displays switched off: at once, in use or not
        let mut leaving = Leaving::default();
        assert!(leaving.due_now(false, true, at(0)));
    }
}
