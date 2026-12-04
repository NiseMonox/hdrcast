//! Remote control, viewer side: mpv's window is where the stream plays, so mpv tells us (over its JSON IPC)
//! where the pointer is and which keys and buttons go down; those go to the host over the P2P side channel.
//!
//! While the host allows control, an input section is switched on in mpv that sends every key to this IPC
//! client instead of acting on it (see `hdrcast_control::keys`); Ctrl+Alt+Enter stays with the player and
//! toggles full screen. On a Mac the host is told that the keys come from a Mac's keyboard (Command where a PC
//! has Ctrl), and as mpv reports Command, Option and Control only together with another key, the system's own
//! reading of them is sent too while the player has the keyboard (held by themselves, pressed alone). While this
//! viewer controls the host, the host also says which displays it has, and the panel over the player can have it
//! share another one (`hdrcast_control::displays`); and the clipboard is shared with the host (`clipboard_sync.rs`),
//! this computer's being read only while the player has the keyboard.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use hdrcast_control::clipboard as clips;
use hdrcast_control::displays::{self, ViewerDisplays};
use hdrcast_control::{keys, ControlState, Mods, ViewerControl};
use hdrcast_media::receiver::mpv_ipc::{observed, MpvIpcMessage, MpvIpcMessageKind};
use serde_json::{json, Value};

use crate::clipboard_sync::{ClipLink, ClipboardSync};
use crate::mpv_ipc::MpvIpcClient;

type LogFn = Arc<dyn Fn(&str) + Send + Sync>;
/// Sends a side-channel datagram to the host; false when there is no path (or the host does not take them).
pub type SendFn = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

#[derive(Default, Clone, Copy)]
struct Osd {
    w: f64,
    h: f64,
    left: f64,
    right: f64,
    top: f64,
    bottom: f64,
}

#[derive(Default)]
struct Inner {
    control: Option<ViewerControl>,
    /// The host's displays, heard while this viewer controls it.
    displays: Option<ViewerDisplays>,
    /// The clipboard, shared with the host while this viewer controls it.
    clip: Option<ClipLink>,
    /// The user gave control back ("Just Watch"): not taken again by itself until they ask for it.
    released: bool,
    sid: String,
    ipc: Option<MpvIpcClient>,
    /// Our client name inside mpv ("ipc_0"), which the input section's bindings address.
    client_name: Option<String>,
    name_request: Option<i64>,
    section_on: bool,
    osd: Osd,
    mouse: (f64, f64, bool),
    /// The player's window has the keyboard (mpv's `focused`; None until it says, or where it cannot say).
    focused: Option<bool>,
    /// Keys that came with Command, Option or Control while the system's reading had shown none of them held.
    unread_modifiers: u8,
    /// The log says how this Mac's modifier keys reach the host (once per session).
    modifiers_noted: bool,
    /// The log says a Shift pressed by itself went to the host (once per session).
    shift_noted: bool,
    /// The log says Caps Lock went to the host (once per session).
    caps_noted: bool,
    last_state: Option<ControlState>,
}

/// Keys with a modifier that the system's reading never showed before saying in the log that it does not.
const UNREAD_MODIFIERS_NOTE_AFTER: u8 = 3;

pub struct ViewerControlLink {
    inner: Mutex<Inner>,
    send: SendFn,
    log: LogFn,
    /// The app's clipboard, and this link's number in it (the same for every session, so that what came from the
    /// host is not sent back to it after a reconnect).
    clipboard: Option<(Arc<ClipboardSync>, u64)>,
    started: Instant,
    stopped: AtomicBool,
}

impl ViewerControlLink {
    /// `clipboard`: the app's, shared with the host while this viewer controls it.
    pub fn start(send: SendFn, log: LogFn, clipboard: Option<Arc<ClipboardSync>>) -> Arc<Self> {
        let link = Arc::new(Self {
            inner: Mutex::new(Inner::default()),
            send,
            log,
            clipboard: clipboard.map(|sync| {
                let link = sync.new_link();
                (sync, link)
            }),
            started: Instant::now(),
            stopped: AtomicBool::new(false),
        });
        let me = link.clone();
        thread::Builder::new()
            .name("control-viewer".into())
            .spawn(move || {
                while !me.stopped.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(4));
                    me.poll();
                }
            })
            .ok();
        link
    }

    fn now_us(&self) -> i64 {
        self.started.elapsed().as_micros() as i64
    }

    /// The path to the host is up with session `sid` (a reconnect makes a new session, with a new key).
    /// `key` = None: this host does not offer remote control. Control is not asked for at first: the host's
    /// answer says whether this computer may have it at once (then it is taken), or would have to ask.
    pub fn session(&self, sid: &str, key: Option<[u8; 32]>) {
        let mut inner = self.inner.lock().unwrap();
        if inner.sid == sid && inner.control.is_some() == key.is_some() {
            return;
        }
        inner.sid = sid.to_string();
        inner.control = key.map(|k| ViewerControl::new(&k, false, self.now_us()).with_mac_keyboard(cfg!(target_os = "macos")));
        inner.displays = key.map(|k| ViewerDisplays::new(&k));
        inner.clip = key.and_then(|k| self.clipboard.as_ref().map(|(sync, link)| ClipLink::viewer(sync, *link, &k)));
        inner.last_state = None;
        inner.unread_modifiers = 0;
        inner.modifiers_noted = false;
        inner.shift_noted = false;
        inner.caps_noted = false;
    }

    /// The user asks for control (true) or gives it back to just watch (false).
    pub fn want(&self, want: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.released = !want;
        if let Some(control) = inner.control.as_mut() {
            control.set_wants(want);
        }
    }

    /// A side-channel datagram from the host.
    pub fn on_datagram(&self, payload: &[u8]) {
        let now = self.now_us();
        let mut notes = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap();
            if displays::is_display_datagram(payload) {
                if let Some(displays) = inner.displays.as_mut() {
                    displays.on_datagram(payload, now);
                }
            } else if clips::is_clipboard_datagram(payload) {
                if let Some(clip) = inner.clip.as_mut() {
                    clip.on_datagram(payload, now, &mut notes);
                }
            } else if let Some(control) = inner.control.as_mut() {
                control.on_datagram(payload);
            }
        }
        for line in notes {
            (self.log)(&line);
        }
    }

    /// The user wants the host to share its display `id` (from the host's list). The error is a sentence to show.
    pub fn pick_display(&self, id: u8) -> Result<(), String> {
        let now = self.now_us();
        let name = {
            let mut guard = self.inner.lock().unwrap();
            let inner = &mut *guard;
            let granted = inner.control.as_ref().is_some_and(ViewerControl::granted);
            let displays = inner.displays.as_mut().filter(|_| granted).ok_or("Only while you control the host.")?;
            if !displays.pick(id, now) {
                return Err("The host has no such display.".to_string());
            }
            displays.list().and_then(|l| l.displays.iter().find(|d| d.id == id)).map(|d| d.name.clone()).unwrap_or_default()
        };
        (self.log)(&format!("[control] asked the host to share its display {name}"));
        Ok(())
    }

    /// The host's displays for the page while this viewer controls it (null otherwise): the list, the one shared and
    /// the one asked for that is not shared yet.
    pub fn displays_view(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        let granted = inner.control.as_ref().is_some_and(ViewerControl::granted);
        let Some((list, pending)) = inner.displays.as_ref().filter(|_| granted).and_then(|d| Some((d.list()?, d.pending())))
        else {
            return Value::Null;
        };
        let shown: Vec<Value> = list
            .displays
            .iter()
            .map(|d| json!({ "id": d.id, "name": d.name, "width": d.width, "height": d.height, "hz": d.refresh_hz, "hdr": d.hdr }))
            .collect();
        json!({ "list": shown, "shared": list.shared, "pending": pending })
    }

    /// A (re)started mpv is reachable: ask who we are in it; its input section has to be defined again.
    pub fn ipc_ready(&self, ipc: MpvIpcClient) {
        let mut inner = self.inner.lock().unwrap();
        inner.client_name = None;
        inner.section_on = false;
        inner.focused = None;
        inner.name_request = Some(ipc.command(&[json!("client_name")]));
        inner.ipc = Some(ipc);
    }

    pub fn on_ipc_message(&self, msg: &MpvIpcMessage) {
        let mut inner = self.inner.lock().unwrap();
        match msg.kind {
            MpvIpcMessageKind::Reply => {
                if msg.request_id.is_some() && msg.request_id == inner.name_request {
                    inner.name_request = None;
                    inner.client_name = msg.data.as_str().map(str::to_string);
                }
            }
            MpvIpcMessageKind::Event => match msg.event.as_deref() {
                Some("client-message") => {
                    // ["key-binding", <binding name>, <state: "d-", "u-", "r-", "p-", …>, <key name>, …]
                    let args: Vec<&str> =
                        msg.raw.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
                    if args.len() >= 4 && args[0] == "key-binding" && args[1] == keys::BINDING {
                        let focused = inner.focused == Some(true);
                        let mut unread = false;
                        if let Some(control) = inner.control.as_mut() {
                            control.key_binding(args[2], args[3]);
                            // a Mac's key that went down with Command, Option or Control, none of which the system
                            // has shown held so far: it does not say (the reading is in `poll`)
                            let modifier = keys::parse_mpv_key(args[3])
                                .is_some_and(|(mods, _)| mods.0 & (Mods::CTRL | Mods::ALT | Mods::META) != 0);
                            unread = cfg!(target_os = "macos")
                                && focused
                                && modifier
                                && args[2].starts_with('d')
                                && control.granted()
                                && !control.modifiers_live();
                        }
                        if unread {
                            inner.unread_modifiers = inner.unread_modifiers.saturating_add(1);
                        }
                    }
                }
                Some("property-change") => {
                    let number = |v: &Value, key: &str| v.get(key).and_then(Value::as_f64).unwrap_or(0.0);
                    match msg.name.as_deref() {
                        Some(observed::FOCUSED) => {
                            inner.focused = msg.data.as_bool();
                            return;
                        }
                        Some(observed::MOUSE_POS) => {
                            let hover = msg.data.get("hover").and_then(Value::as_bool).unwrap_or(false);
                            inner.mouse = (number(&msg.data, "x"), number(&msg.data, "y"), hover);
                        }
                        Some(observed::OSD_DIMENSIONS) => {
                            inner.osd = Osd {
                                w: number(&msg.data, "w"),
                                h: number(&msg.data, "h"),
                                left: number(&msg.data, "ml"),
                                right: number(&msg.data, "mr"),
                                top: number(&msg.data, "mt"),
                                bottom: number(&msg.data, "mb"),
                            };
                        }
                        _ => return,
                    }
                    // The picture sits inside the window with black bars where the shapes differ.
                    let (x, y, hover) = inner.mouse;
                    let osd = inner.osd;
                    let (pw, ph) = (osd.w - osd.left - osd.right, osd.h - osd.top - osd.bottom);
                    if pw >= 1.0 && ph >= 1.0 {
                        let (fx, fy) = ((x - osd.left) / pw, (y - osd.top) / ph);
                        let inside = hover && (0.0..=1.0).contains(&fx) && (0.0..=1.0).contains(&fy);
                        if let Some(control) = inner.control.as_mut() {
                            control.pointer(fx, fy, inside);
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn poll(&self) {
        let now = self.now_us();
        let mut note = None;
        let mut modifier_note = None;
        let mut shift_note = None;
        let mut caps_note = None;
        let mut clip_notes = Vec::new();
        let (datagram, pick, clips) = {
            let mut guard = self.inner.lock().unwrap();
            let inner = &mut *guard;
            let released = inner.released;
            let focused = inner.focused == Some(true);
            let Some(control) = inner.control.as_mut() else { return };
            // This computer may control the host as soon as it connects: take it, unless the user gave it back.
            if control.state(now) == ControlState::Allowed && !released {
                control.set_wants(true);
            }
            // The keyboard's own modifier keys, while the player has the keyboard: a Shift pressed by itself, and a
            // Mac's Command, Option and Control by themselves, and its Caps Lock.
            let reading = if focused && control.granted() { keyboard_state() } else { None };
            control.caps_lock(reading.and_then(|(_, caps)| caps));
            control.modifiers(reading.map(|(held, _)| held), now);
            if !inner.shift_noted && control.shift_taps() > 0 {
                inner.shift_noted = true;
                shift_note = Some("[control] a Shift pressed by itself went to the host (input methods switch language on it)");
            }
            if !inner.caps_noted && control.caps_presses() > 0 {
                inner.caps_noted = true;
                caps_note = Some("[control] Caps Lock went to the host: each press of it here presses the host's");
            }
            if cfg!(target_os = "macos") && !inner.modifiers_noted {
                let line = if control.modifiers_live() {
                    Some("[control] this Mac's Command, Option and Control keys reach the host by themselves too")
                } else if inner.unread_modifiers >= UNREAD_MODIFIERS_NOTE_AFTER {
                    Some(
                        "[control] macOS does not say which of Command, Option and Control are held: they reach \
                         the host only together with another key",
                    )
                } else {
                    None
                };
                if line.is_some() {
                    inner.modifiers_noted = true;
                    modifier_note = line;
                }
            }
            let datagram = control.poll(now);
            let state = control.state(now);
            let granted = control.granted();
            if inner.last_state != Some(state) {
                inner.last_state = Some(state);
                note = Some(match state {
                    ControlState::Granted => {
                        "[control] remote control is on: the player window now sends your mouse and keyboard \
                         (Ctrl+Alt+Enter toggles full screen)"
                    }
                    ControlState::Denied => "[control] the host does not allow remote control",
                    ControlState::Requested => "[control] asked the host for remote control",
                    ControlState::Offered => "[control] the host would ask its user before you could control it",
                    ControlState::Allowed => "[control] just watching (you may take control at any time)",
                    ControlState::Unsupported => "[control] the host did not answer the remote control request",
                    ControlState::Off => "[control] off",
                });
            }
            // the host only talks about its displays to whoever controls it
            let pick = match inner.displays.as_mut() {
                Some(displays) if granted => displays.poll(now),
                Some(displays) => {
                    displays.forget();
                    None
                }
                None => None,
            };
            Self::sync_section(inner, granted);
            // the clipboard: this computer's is read only while the player has the keyboard (where mpv cannot say,
            // on Windows, it is taken to have it)
            let may_read = inner.focused.unwrap_or(!cfg!(target_os = "macos"));
            let clips = match inner.clip.as_mut() {
                Some(clip) => clip.poll(granted, may_read, now, &mut clip_notes),
                None => Vec::new(),
            };
            (datagram, pick, clips)
        };
        for line in [note, modifier_note, shift_note, caps_note].into_iter().flatten() {
            (self.log)(line);
        }
        for line in clip_notes {
            (self.log)(&line);
        }
        for datagram in [datagram, pick].into_iter().flatten().chain(clips) {
            (self.send)(&datagram);
        }
    }

    /// Switches mpv's input section on while control is granted and off otherwise.
    fn sync_section(inner: &mut Inner, granted: bool) {
        if granted == inner.section_on {
            return;
        }
        let (Some(ipc), Some(name)) = (inner.ipc.as_ref(), inner.client_name.as_ref()) else { return };
        if !ipc.is_connected() {
            return;
        }
        // (a drag in the picture reaches the host: the player's window is never moved by one, --window-dragging=no)
        if granted {
            ipc.command(&[json!("define-section"), json!(keys::SECTION), json!(keys::mpv_input_section(name)), json!("force")]);
            ipc.command(&[json!("enable-section"), json!(keys::SECTION)]);
        } else {
            ipc.command(&[json!("disable-section"), json!(keys::SECTION)]);
        }
        inner.section_on = granted;
    }

    /// "off", "offered", "allowed", "requested", "granted", "denied" or "unsupported", for the page.
    pub fn state(&self) -> &'static str {
        let inner = self.inner.lock().unwrap();
        match inner.control.as_ref().map(|c| c.state(self.now_us())) {
            Some(ControlState::Offered) => "offered",
            Some(ControlState::Allowed) => "allowed",
            Some(ControlState::Requested) => "requested",
            Some(ControlState::Granted) => "granted",
            Some(ControlState::Denied) => "denied",
            Some(ControlState::Unsupported) => "unsupported",
            Some(ControlState::Off) | None => "off",
        }
    }

    /// No session any more (the path dropped): stop sending until the next one.
    pub fn session_ended(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.control = None;
        inner.displays = None;
        inner.clip = None;
        inner.sid.clear();
        let _ = &inner.last_state;
        Self::sync_section(&mut inner, false);
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let mut inner = self.inner.lock().unwrap();
        inner.control = None;
        inner.displays = None;
        inner.clip = None;
        Self::sync_section(&mut inner, false);
        inner.ipc = None;
    }
}

/// The Mac keyboard's Shift, Command, Option and Control as the system has them now ([`Mods`] bits), and whether its
/// Caps Lock is on. The right Option key is left out: mpv takes it as AltGr, which types characters (and reports no
/// Alt with them).
#[cfg(target_os = "macos")]
fn keyboard_state() -> Option<(u8, Option<bool>)> {
    use objc2_core_graphics::{CGEventSource, CGEventSourceStateID};
    let flags = CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState).0;
    Some((mac_modifier_bits(flags), Some(mac_caps_lock(flags))))
}

/// The PC keyboard's Shift, Ctrl, Alt and Windows keys as they are now ([`Mods`] bits). Only Shift by itself is sent
/// from these (the others go with the keys they are used with); the rest tell whether it was by itself. Its Caps Lock
/// is not read: it stays this computer's ([`ViewerControl::caps_lock`] says why).
#[cfg(windows)]
fn keyboard_state() -> Option<(u8, Option<bool>)> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    // the high bit: down now
    let down = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0;
    let mut mods = 0;
    if down(VK_SHIFT) {
        mods |= Mods::SHIFT;
    }
    if down(VK_CONTROL) {
        mods |= Mods::CTRL;
    }
    if down(VK_MENU) {
        mods |= Mods::ALT;
    }
    if down(VK_LWIN) || down(VK_RWIN) {
        mods |= Mods::META;
    }
    Some((mods, None))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn keyboard_state() -> Option<(u8, Option<bool>)> {
    None
}

/// Whether `CGEventFlags` have Caps Lock on (`kCGEventFlagMaskAlphaShift`: the lock, not the key being held).
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
fn mac_caps_lock(flags: u64) -> bool {
    flags & 0x0001_0000 != 0
}

/// `CGEventFlags` as [`Mods`] bits: Shift, Control, Option (the left one, by its device bit) and Command.
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
fn mac_modifier_bits(flags: u64) -> u8 {
    const SHIFT: u64 = 0x0002_0000;
    const CONTROL: u64 = 0x0004_0000;
    const OPTION: u64 = 0x0008_0000;
    const COMMAND: u64 = 0x0010_0000;
    /// `NX_DEVICELALTKEYMASK`: of the two Option keys, the left one is down.
    const LEFT_OPTION: u64 = 0x0000_0020;
    let mut mods = 0;
    if flags & SHIFT != 0 {
        mods |= Mods::SHIFT;
    }
    if flags & CONTROL != 0 {
        mods |= Mods::CTRL;
    }
    if flags & OPTION != 0 && flags & LEFT_OPTION != 0 {
        mods |= Mods::ALT;
    }
    if flags & COMMAND != 0 {
        mods |= Mods::META;
    }
    mods
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_macs_modifier_flags_become_the_controls_bits() {
        assert_eq!(mac_modifier_bits(0), 0);
        // caps lock and the numeric pad flags are not modifier keys
        assert_eq!(mac_modifier_bits(0x0001_0000 | 0x0020_0000 | 0x0000_0100), 0);
        // Shift (left device bit 0x02, right 0x04)
        assert_eq!(mac_modifier_bits(0x0002_0102), Mods::SHIFT);
        assert_eq!(mac_modifier_bits(0x0003_0004), Mods::SHIFT);
        // Control (left device bit 0x01), Command (left 0x08)
        assert_eq!(mac_modifier_bits(0x0004_0001), Mods::CTRL);
        assert_eq!(mac_modifier_bits(0x0010_0008), Mods::META);
        // left Option is Alt; the right one alone (device bit 0x40) is AltGr, typing characters
        assert_eq!(mac_modifier_bits(0x0008_0020), Mods::ALT);
        assert_eq!(mac_modifier_bits(0x0008_0040), 0);
        assert_eq!(mac_modifier_bits(0x0008_0060), Mods::ALT);
        assert_eq!(mac_modifier_bits(0x001C_0029), Mods::CTRL | Mods::ALT | Mods::META);
        assert_eq!(mac_modifier_bits(0x001E_002B), Mods::SHIFT | Mods::CTRL | Mods::ALT | Mods::META);
    }

    #[test]
    fn a_macs_caps_lock_is_its_own_flag() {
        assert!(!mac_caps_lock(0));
        assert!(mac_caps_lock(0x0001_0000));
        assert!(mac_caps_lock(0x001F_0100), "with every modifier and the numeric pad");
        // Shift, Control, Option, Command and the numeric pad are not it
        assert!(!mac_caps_lock(0x001E_002B | 0x0020_0000 | 0x0000_0100));
    }
}
