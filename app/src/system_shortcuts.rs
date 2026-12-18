//! Keyboard shortcuts macOS keeps for itself never reach the player, so never the host (docs/design.md §9). One of
//! them is turned off while the player has the keyboard in control mode: "Select the previous input source",
//! Control+Space, which on a host that is not a Mac is the Windows key+Space (a Mac's Control is its Windows key), the
//! shortcut that switches the input method there. It is turned back on as soon as the player loses the keyboard or
//! control ends. If the app ends without doing so (it crashed, it was killed), a file in the settings folder says so,
//! and the next start turns it back on ([`give_back_left_over`]).
//!
//! macOS has no public way to do this: SkyLight's `CGSIsSymbolicHotKeyEnabled` and `CGSSetSymbolicHotKeyEnabled` (what
//! other apps use for Command+Tab), looked up when first needed. Where they are missing, the shortcut stays macOS's and
//! the log says so. One the user turned off is left alone, and only one this app turned off is turned back on.
//! Elsewhere there is nothing to do.

use std::path::{Path, PathBuf};

/// macOS's symbolic hot key "Select the previous input source" (Control+Space unless the user changed it).
const PREVIOUS_INPUT_SOURCE: i32 = 60;
/// The shortcuts turned off while the player has the keyboard in control mode.
const TAKEN: [i32; 1] = [PREVIOUS_INPUT_SOURCE];
/// In the settings folder while any of them is off by this app's doing: which ones, a number a line.
const LEFT_OFF_FILE: &str = "shortcuts-off.txt";

/// macOS's symbolic hot keys (a stand-in in tests).
pub trait HotKeys: Send {
    /// Whether the shortcut is on; `None` when this computer cannot say (the functions are missing).
    fn enabled(&self, id: i32) -> Option<bool>;
    fn set_enabled(&self, id: i32, on: bool);
}

pub struct SystemShortcuts {
    keys: Box<dyn HotKeys>,
    /// Where [`LEFT_OFF_FILE`] is written (`None`: nowhere).
    file: Option<PathBuf>,
    /// The player has the keyboard in control mode (as of the last [`SystemShortcuts::hold`]).
    holding: bool,
    /// Those this app turned off, to be turned back on.
    off: Vec<i32>,
    /// The log said what became of them.
    noted: bool,
}

impl Default for SystemShortcuts {
    /// This computer's, with the file in the settings folder.
    fn default() -> Self {
        Self::new(this_computer(), Some(left_off_file(&hdrcast_core::common::app_paths::config_dir())))
    }
}

impl SystemShortcuts {
    pub fn new(keys: Box<dyn HotKeys>, file: Option<PathBuf>) -> Self {
        Self { keys, file, holding: false, off: Vec::new(), noted: false }
    }

    /// `keyboard`: the player has the keyboard in control mode now. Turns the shortcuts off when it gets it and back on
    /// when it loses it; what to say in the log about it (once).
    pub fn hold(&mut self, keyboard: bool) -> Option<&'static str> {
        if keyboard == self.holding {
            return None;
        }
        self.holding = keyboard;
        if !keyboard {
            self.give_back();
            return None;
        }
        let mut missing = false;
        for id in TAKEN {
            match self.keys.enabled(id) {
                Some(true) => {
                    // the file first: an app that ends right after still finds it at its next start
                    self.off.push(id);
                    self.write_file();
                    self.keys.set_enabled(id, false);
                }
                // off already (the user's choice): its keys reach the player as they are, and it stays off
                Some(false) => {}
                None => missing = true,
            }
        }
        if self.noted {
            return None;
        }
        let note = if missing {
            "[control] Control+Space stays macOS's (the previous input source): it does not reach the host"
        } else if !self.off.is_empty() {
            "[control] Control+Space reaches the host while the player has the keyboard (the Windows key+Space switches \
             a PC's input method): macOS's own shortcut for the previous input source is off until the player loses it"
        } else {
            return None;
        };
        self.noted = true;
        Some(note)
    }

    fn give_back(&mut self) {
        if self.off.is_empty() {
            return;
        }
        for id in self.off.drain(..) {
            self.keys.set_enabled(id, true);
        }
        if let Some(file) = &self.file {
            let _ = std::fs::remove_file(file);
        }
    }

    fn write_file(&self) {
        if let Some(file) = &self.file {
            let text: String = self.off.iter().map(|id| format!("{id}\n")).collect();
            let _ = std::fs::write(file, text);
        }
    }
}

impl Drop for SystemShortcuts {
    fn drop(&mut self) {
        self.give_back();
    }
}

/// At the app's start: turns back on what the app turned off last time and left off (it ended while the player had
/// the keyboard in control mode). What to say in the log.
pub fn give_back_left_over() -> Option<String> {
    give_back_left_over_with(&*this_computer(), &left_off_file(&hdrcast_core::common::app_paths::config_dir()))
}

fn give_back_left_over_with(keys: &dyn HotKeys, file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let _ = std::fs::remove_file(file);
    let mut turned_on = 0;
    for id in text.lines().filter_map(|line| line.trim().parse::<i32>().ok()).filter(|id| TAKEN.contains(id)) {
        if keys.enabled(id) == Some(false) {
            keys.set_enabled(id, true);
            turned_on += 1;
        }
    }
    (turned_on > 0).then(|| {
        "macOS's shortcut for the previous input source (Control+Space) was left off when HdrCast last ended: it is on \
         again"
            .to_string()
    })
}

fn left_off_file(settings: &Path) -> PathBuf {
    settings.join(LEFT_OFF_FILE)
}

#[cfg(target_os = "macos")]
fn this_computer() -> Box<dyn HotKeys> {
    Box::new(SkyLight)
}

#[cfg(not(target_os = "macos"))]
fn this_computer() -> Box<dyn HotKeys> {
    Box::new(NoHotKeys)
}

/// Not a Mac: none of these shortcuts, so none of them on.
#[cfg(not(target_os = "macos"))]
struct NoHotKeys;

#[cfg(not(target_os = "macos"))]
impl HotKeys for NoHotKeys {
    fn enabled(&self, _id: i32) -> Option<bool> {
        Some(false)
    }

    fn set_enabled(&self, _id: i32, _on: bool) {}
}

/// `bool CGSIsSymbolicHotKeyEnabled(CGSSymbolicHotKey)`, the hot key being an `int`.
#[cfg(target_os = "macos")]
type IsEnabledFn = unsafe extern "C" fn(i32) -> bool;
/// `CGError CGSSetSymbolicHotKeyEnabled(CGSSymbolicHotKey, bool)`, `CGError` being an `int32_t`.
#[cfg(target_os = "macos")]
type SetEnabledFn = unsafe extern "C" fn(i32, bool) -> i32;

#[cfg(target_os = "macos")]
struct SkyLight;

#[cfg(target_os = "macos")]
impl SkyLight {
    fn functions() -> Option<(IsEnabledFn, SetEnabledFn)> {
        static FOUND: std::sync::OnceLock<Option<(IsEnabledFn, SetEnabledFn)>> = std::sync::OnceLock::new();
        *FOUND.get_or_init(|| {
            // SAFETY: dlopen and dlsym with NUL-terminated names; a symbol found under these names is the function of
            // the signature above
            unsafe {
                let framework = c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
                let handle = libc::dlopen(framework.as_ptr(), libc::RTLD_LAZY);
                let handle = if handle.is_null() { libc::RTLD_DEFAULT } else { handle };
                let is = libc::dlsym(handle, c"CGSIsSymbolicHotKeyEnabled".as_ptr());
                let set = libc::dlsym(handle, c"CGSSetSymbolicHotKeyEnabled".as_ptr());
                if is.is_null() || set.is_null() {
                    return None;
                }
                Some((
                    std::mem::transmute::<*mut libc::c_void, IsEnabledFn>(is),
                    std::mem::transmute::<*mut libc::c_void, SetEnabledFn>(set),
                ))
            }
        })
    }
}

#[cfg(target_os = "macos")]
impl HotKeys for SkyLight {
    fn enabled(&self, id: i32) -> Option<bool> {
        let (is_enabled, _) = Self::functions()?;
        // SAFETY: the function found above, with a hot key number
        Some(unsafe { is_enabled(id) })
    }

    fn set_enabled(&self, id: i32, on: bool) {
        if let Some((_, set_enabled)) = Self::functions() {
            // SAFETY: as above
            unsafe { set_enabled(id, on) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// The hot keys as the system would have them, and every change made to them.
    #[derive(Clone, Default)]
    struct Fake {
        on: Arc<Mutex<HashMap<i32, bool>>>,
        missing: bool,
        changes: Arc<Mutex<Vec<(i32, bool)>>>,
    }

    impl Fake {
        fn with(id: i32, on: bool) -> Self {
            let fake = Self::default();
            fake.on.lock().unwrap().insert(id, on);
            fake
        }

        fn is_on(&self, id: i32) -> bool {
            self.on.lock().unwrap()[&id]
        }

        fn changes(&self) -> Vec<(i32, bool)> {
            std::mem::take(&mut self.changes.lock().unwrap())
        }
    }

    impl HotKeys for Fake {
        fn enabled(&self, id: i32) -> Option<bool> {
            (!self.missing).then(|| self.on.lock().unwrap().get(&id).copied().unwrap_or(false))
        }

        fn set_enabled(&self, id: i32, on: bool) {
            self.on.lock().unwrap().insert(id, on);
            self.changes.lock().unwrap().push((id, on));
        }
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hdrcast-shortcuts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn control_space_is_off_while_the_player_has_the_keyboard_and_on_again_after() {
        let dir = folder("hold");
        let file = left_off_file(&dir);
        let fake = Fake::with(PREVIOUS_INPUT_SOURCE, true);
        let mut shortcuts = SystemShortcuts::new(Box::new(fake.clone()), Some(file.clone()));
        assert_eq!(shortcuts.hold(false), None);
        assert!(fake.changes().is_empty());

        let note = shortcuts.hold(true).expect("said once");
        assert!(note.contains("Control+Space reaches the host"), "{note}");
        assert!(!fake.is_on(PREVIOUS_INPUT_SOURCE));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "60\n");
        // held on: nothing more is done, nor said
        assert_eq!(shortcuts.hold(true), None);
        assert_eq!(fake.changes(), [(PREVIOUS_INPUT_SOURCE, false)]);

        assert_eq!(shortcuts.hold(false), None);
        assert!(fake.is_on(PREVIOUS_INPUT_SOURCE));
        assert!(!file.exists());
        assert_eq!(fake.changes(), [(PREVIOUS_INPUT_SOURCE, true)]);

        // the next time: off and on again, without a word
        assert_eq!(shortcuts.hold(true), None);
        assert!(!fake.is_on(PREVIOUS_INPUT_SOURCE));
        drop(shortcuts);
        assert!(fake.is_on(PREVIOUS_INPUT_SOURCE), "on again when the player's link goes");
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_the_user_turned_off_is_left_alone() {
        let fake = Fake::with(PREVIOUS_INPUT_SOURCE, false);
        let mut shortcuts = SystemShortcuts::new(Box::new(fake.clone()), None);
        assert_eq!(shortcuts.hold(true), None);
        assert_eq!(shortcuts.hold(false), None);
        drop(shortcuts);
        assert!(fake.changes().is_empty());
        assert!(!fake.is_on(PREVIOUS_INPUT_SOURCE));
    }

    #[test]
    fn without_the_functions_the_log_says_so_once() {
        let fake = Fake { missing: true, ..Fake::default() };
        let mut shortcuts = SystemShortcuts::new(Box::new(fake.clone()), None);
        let note = shortcuts.hold(true).expect("said");
        assert!(note.contains("stays macOS's"), "{note}");
        shortcuts.hold(false);
        assert_eq!(shortcuts.hold(true), None);
        assert!(fake.changes().is_empty());
    }

    #[test]
    fn the_next_start_turns_back_on_what_was_left_off() {
        let dir = folder("left");
        let file = left_off_file(&dir);
        let fake = Fake::with(PREVIOUS_INPUT_SOURCE, true);
        {
            let mut shortcuts = SystemShortcuts::new(Box::new(fake.clone()), Some(file.clone()));
            shortcuts.hold(true);
            // the app ends without a word (crashed): nothing turns it back on
            std::mem::forget(shortcuts);
        }
        assert!(!fake.is_on(PREVIOUS_INPUT_SOURCE));
        fake.changes();
        let note = give_back_left_over_with(&fake, &file).expect("said");
        assert!(note.contains("on again"), "{note}");
        assert!(fake.is_on(PREVIOUS_INPUT_SOURCE));
        assert!(!file.exists());
        // nothing left: nothing to do
        assert_eq!(give_back_left_over_with(&fake, &file), None);

        // a file that lists one turned on again meanwhile (or one this app never takes) changes nothing
        std::fs::write(&file, "60\n61\nnot a number\n").unwrap();
        assert_eq!(give_back_left_over_with(&fake, &file), None);
        assert_eq!(fake.changes(), [(PREVIOUS_INPUT_SOURCE, true)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
