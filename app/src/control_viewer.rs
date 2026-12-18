//! Remote control, viewer side: mpv's window is where the stream plays, so mpv tells us (over its JSON IPC)
//! where the pointer is and which keys and buttons go down; those go to the host over the P2P side channel.
//!
//! While the host allows control, an input section is switched on in mpv that sends every key to this IPC
//! client instead of acting on it (see `hdrcast_control::keys`); Ctrl+Alt+Enter stays with the player and
//! toggles full screen. On a Mac the host is told that the keys come from a Mac's keyboard (Command where a PC
//! has Ctrl), and as mpv reports Command, Option and Control only together with another key, the system's own
//! reading of them is sent too while the player has the keyboard (held by themselves, pressed alone). While this
//! viewer controls the host, the host also says which displays it has, and the panel over the player can have it
//! share another one (`hdrcast_control::displays`), or a virtual display made just like the screen the player is on,
//! which is then shown full screen (docs/design.md §9.4); and the clipboard is shared with the host
//! (`clipboard_sync.rs`), this computer's being read only while the player has the keyboard.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use hdrcast_capture::virtual_display::VirtualMode;
use hdrcast_capture::OutputInfo;
use hdrcast_control::clipboard as clips;
use hdrcast_control::displays::{self, ViewerDisplays, VirtualSpec, VIRTUAL};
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

/// The screen the player is on, as the player says.
#[derive(Debug, Default, Clone, PartialEq)]
struct Screen {
    width: f64,
    height: f64,
    fps: f64,
    /// 1 = not scaled; 2 on a Retina display.
    scale: f64,
    /// GDI names on Windows ("\\.\DISPLAY1"), product names on a Mac.
    names: Vec<String>,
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
    /// The pointer as mpv last reported it, and whether it is over the window (see the `mouse-pos` handling).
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
    /// The screen the player is on, and since when it is as it is (measured once it stays put).
    screen: Screen,
    screen_changed: Option<Instant>,
    measuring: bool,
    /// A virtual display like that screen (docs/design.md §9.4).
    spec: Option<VirtualSpec>,
    /// The user wants one whenever this viewer controls the host (the Watch page's switch, in control mode).
    virtual_wanted: bool,
    /// What was asked for since this viewer last got control (None: nothing yet).
    virtual_asked: Option<VirtualSpec>,
    /// That ask is waiting for the host's answer.
    virtual_waiting: bool,
    /// The user picked another display, or the host could not make one: not asked for again by itself.
    virtual_declined: bool,
    /// The player went full screen for the virtual display being shared.
    fullscreen_done: bool,
}

/// How long the player's screen has to stay the same before it is measured: moving the window across screens says
/// several in a row.
const SCREEN_SETTLE: Duration = Duration::from_secs(1);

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
    /// `clipboard`: the app's, shared with the host while this viewer controls it. `virtual_wanted`: have the host
    /// share a virtual display like this screen whenever this viewer controls it (§9.4).
    pub fn start(send: SendFn, log: LogFn, clipboard: Option<Arc<ClipboardSync>>, virtual_wanted: bool) -> Arc<Self> {
        let link = Arc::new(Self {
            inner: Mutex::new(Inner { virtual_wanted, ..Inner::default() }),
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
        // asked again in the new session, unless the user had picked another display
        inner.virtual_asked = None;
        inner.virtual_waiting = false;
        inner.fullscreen_done = false;
    }

    /// The user switched the virtual display on or off (the Watch page): from the next time this viewer gets control
    /// (and at once when it has control and the host shares something else).
    pub fn set_virtual_wanted(&self, wanted: bool) {
        let mut inner = self.inner.lock().unwrap();
        if inner.virtual_wanted != wanted {
            inner.virtual_wanted = wanted;
            inner.virtual_declined = false;
            inner.virtual_asked = None;
        }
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

    /// The user wants the host to share its display `id` (from the host's list; [`VIRTUAL`]: a virtual display like
    /// this screen). The error is a sentence to show.
    pub fn pick_display(&self, id: u8) -> Result<(), String> {
        if id == VIRTUAL {
            return self.pick_virtual();
        }
        let now = self.now_us();
        let name = {
            let mut guard = self.inner.lock().unwrap();
            let inner = &mut *guard;
            let granted = inner.control.as_ref().is_some_and(ViewerControl::granted);
            let displays = inner.displays.as_mut().filter(|_| granted).ok_or("Only while you control the host.")?;
            if !displays.pick(id, now) {
                return Err("The host has no such display.".to_string());
            }
            // the user's choice: no virtual display is asked for by itself any more
            inner.virtual_declined = true;
            inner.virtual_waiting = false;
            displays.list().and_then(|l| l.displays.iter().find(|d| d.id == id)).map(|d| d.name.clone()).unwrap_or_default()
        };
        (self.log)(&format!("[control] asked the host to share its display {name}"));
        Ok(())
    }

    /// The user wants a virtual display like this screen shared (§9.4). The error is a sentence to show.
    fn pick_virtual(&self) -> Result<(), String> {
        let now = self.now_us();
        let spec = {
            let mut guard = self.inner.lock().unwrap();
            let inner = &mut *guard;
            let granted = inner.control.as_ref().is_some_and(ViewerControl::granted);
            let spec = inner.spec.ok_or("The player's screen has not been measured yet.")?;
            let displays = inner.displays.as_mut().filter(|_| granted).ok_or("Only while you control the host.")?;
            if !displays.pick_virtual(spec, now) {
                return Err("The host cannot make a virtual display.".to_string());
            }
            inner.virtual_asked = Some(spec);
            inner.virtual_waiting = true;
            inner.virtual_declined = false;
            spec
        };
        (self.log)(&format!("[control] asked the host for a virtual display like this screen ({})", describe(&spec)));
        Ok(())
    }

    /// Measures the screen the player is on, once the player has said which one it is and that stayed so for
    /// [`SCREEN_SETTLE`] (on a thread of its own: a Mac asks its main thread). Call it from time to time.
    pub fn refresh_screen(self: &Arc<Self>) {
        let screen = {
            let mut inner = self.inner.lock().unwrap();
            match inner.screen_changed {
                Some(at) if at.elapsed() >= SCREEN_SETTLE && !inner.measuring => {
                    inner.screen_changed = None;
                    inner.measuring = true;
                    inner.screen.clone()
                }
                _ => return,
            }
        };
        let me = self.clone();
        let measuring = thread::Builder::new().name("screen".into()).spawn(move || {
            let outputs = hdrcast_capture::enumerate_outputs().unwrap_or_default();
            let spec = screen_spec(&screen, &outputs);
            let news = {
                let mut inner = me.inner.lock().unwrap();
                inner.measuring = false;
                // moved again meanwhile: measured again
                let news = inner.screen_changed.is_none() && inner.spec != spec;
                if inner.screen_changed.is_none() {
                    inner.spec = spec;
                }
                news
            };
            if let Some(spec) = spec.filter(|_| news) {
                (me.log)(&format!("[control] the player is on a screen of {}", describe(&spec)));
            }
        });
        if measuring.is_err() {
            self.inner.lock().unwrap().measuring = false;
        }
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
            .map(|d| {
                json!({
                    "id": d.id, "name": d.name, "width": d.width, "height": d.height, "hz": d.refresh_hz, "hdr": d.hdr,
                    "virtual": d.id == VIRTUAL,
                })
            })
            .collect();
        json!({
            "list": shown,
            "shared": list.shared,
            "pending": pending,
            // a virtual display like this screen (§9.4): whether the host can make one, why not, and this screen
            "virtual": {
                "offered": list.virtual_offered,
                "problem": list.virtual_problem.map(|p| p.name()),
                "screen": inner.spec.map(|s| json!({
                    "width": s.width, "height": s.height, "hz": (s.refresh_mhz + 500) / 1000, "scale": s.scale_percent, "hdr": s.hdr,
                })),
                "wanted": inner.virtual_wanted,
            },
        })
    }

    /// A (re)started mpv is reachable: ask who we are in it; its input section has to be defined again.
    pub fn ipc_ready(&self, ipc: MpvIpcClient) {
        let mut inner = self.inner.lock().unwrap();
        inner.client_name = None;
        inner.section_on = false;
        // the new mpv starts again from 0,0: that is not a move
        inner.mouse = (0.0, 0.0, false);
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
                    // ["key-binding", <binding name>, <state: "d-", "u-", "r-", "p-", …>, <key name>, <text>, <scale>, …]
                    let args: Vec<&str> =
                        msg.raw.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
                    if args.len() >= 4 && args[0] == "key-binding" && args[1] == keys::BINDING {
                        // the scale is how far a touchpad scrolled, in wheel notches (1 for keys, buttons and older mpv)
                        let scale = args.get(5).and_then(|s| s.parse::<f64>().ok()).filter(|s| s.is_finite() && *s > 0.0).unwrap_or(1.0);
                        let focused = inner.focused == Some(true);
                        let mut unread = false;
                        if let Some(control) = inner.control.as_mut() {
                            control.key_binding_scaled(args[2], args[3], scale);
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
                    let screen = &mut inner.screen;
                    let before = screen.clone();
                    match msg.name.as_deref() {
                        Some(observed::DISPLAY_WIDTH) => screen.width = msg.data.as_f64().unwrap_or(0.0),
                        Some(observed::DISPLAY_HEIGHT) => screen.height = msg.data.as_f64().unwrap_or(0.0),
                        Some(observed::DISPLAY_FPS) => screen.fps = msg.data.as_f64().unwrap_or(0.0),
                        Some(observed::DISPLAY_SCALE) => screen.scale = msg.data.as_f64().unwrap_or(0.0),
                        Some(observed::DISPLAY_NAMES) => {
                            screen.names =
                                msg.data.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
                        }
                        _ => {}
                    }
                    if *screen != before {
                        inner.screen_changed = Some(Instant::now());
                        return;
                    }
                    match msg.name.as_deref() {
                        Some(observed::FOCUSED) => {
                            inner.focused = msg.data.as_bool();
                            return;
                        }
                        Some(observed::MOUSE_POS) => {
                            let (x, y) = (number(&msg.data, "x"), number(&msg.data, "y"));
                            let hover = msg.data.get("hover").and_then(Value::as_bool).unwrap_or(false);
                            // mpv learns positions only from a pointer over its window (or dragging out of it), so a
                            // new one means the pointer is there whatever `hover` says. On macOS mpv 0.41 clears
                            // `hover` when its window opens, changes size or goes full screen under the pointer, and
                            // sets it again only once the pointer has left the window and come back.
                            let moved = (x, y) != (inner.mouse.0, inner.mouse.1);
                            inner.mouse = (x, y, hover || moved);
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
                    let (x, y, over) = inner.mouse;
                    let osd = inner.osd;
                    let (pw, ph) = (osd.w - osd.left - osd.right, osd.h - osd.top - osd.bottom);
                    if pw >= 1.0 && ph >= 1.0 {
                        let (fx, fy) = ((x - osd.left) / pw, (y - osd.top) / ph);
                        let inside = over && (0.0..=1.0).contains(&fx) && (0.0..=1.0).contains(&fy);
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
        let virtual_note;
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
            // a virtual display like this screen (§9.4)
            virtual_note = Self::virtual_display(inner, granted, now);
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
        if let Some(line) = virtual_note {
            (self.log)(&line);
        }
        for line in clip_notes {
            (self.log)(&line);
        }
        for datagram in [datagram, pick].into_iter().flatten().chain(clips) {
            (self.send)(&datagram);
        }
    }

    /// A virtual display like this screen (§9.4): asked for once this viewer has control and the host can make one
    /// (and again when the player moved to another screen while it is shared), unless the user picked another display
    /// or the host could not; the player goes full screen when it is shared. What to say in the log.
    fn virtual_display(inner: &mut Inner, granted: bool, now: i64) -> Option<String> {
        if !granted {
            // asked for again the next time control comes
            inner.virtual_asked = None;
            inner.virtual_waiting = false;
            inner.fullscreen_done = false;
            return None;
        }
        let displays = inner.displays.as_mut()?;
        let list = displays.list()?;
        let shared = list.shared == Some(VIRTUAL);
        let (offered, problem) = (list.virtual_offered, list.virtual_problem);
        let mut note = None;
        // the answer to an ask
        if inner.virtual_waiting && displays.pending().is_none() {
            inner.virtual_waiting = false;
            if shared {
                note = Some("[control] the host shares a virtual display like this screen".to_string());
            } else {
                inner.virtual_declined = true;
                note = Some(format!(
                    "[control] the host did not make a virtual display ({})",
                    problem.map_or("no answer", |p| p.name())
                ));
            }
        }
        if inner.virtual_wanted && !inner.virtual_declined && !inner.virtual_waiting && displays.pending().is_none() {
            if let Some(spec) = inner.spec {
                let ask = match inner.virtual_asked {
                    None => offered,
                    Some(asked) => asked != spec && shared,
                };
                if ask && displays.pick_virtual(spec, now) {
                    inner.virtual_asked = Some(spec);
                    inner.virtual_waiting = true;
                    note = Some(format!("[control] asked the host for a virtual display like this screen ({})", describe(&spec)));
                }
            }
        }
        // shown full screen, once each time it comes
        if !shared {
            inner.fullscreen_done = false;
        } else if !inner.fullscreen_done {
            if let Some(ipc) = inner.ipc.as_ref().filter(|ipc| ipc.is_connected()) {
                inner.fullscreen_done = ipc.set_property("fullscreen", true);
            }
        }
        note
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

/// A virtual display like the screen the player is on (§9.4): its size, refresh rate and HDR as this computer lists
/// that screen (found by the name the player gives it), else as the player measures it, and its scale as the player
/// has it; made what the host will make (an even size within what the driver takes), so that the host's display can
/// be seen to be the one asked for.
fn screen_spec(screen: &Screen, outputs: &[OutputInfo]) -> Option<VirtualSpec> {
    let listed = listed_output(screen, outputs, &display_serial);
    let (width, height, hz, hdr) = match listed {
        Some(o) => (f64::from(o.width), f64::from(o.height), o.refresh_rate, o.hdr),
        None => (screen.width, screen.height, screen.fps, false),
    };
    if !(width >= 1.0 && height >= 1.0) {
        return None;
    }
    let hz = if hz.is_finite() && hz > 0.0 { hz } else { screen.fps };
    let scale = if screen.scale.is_finite() && screen.scale > 0.0 { screen.scale } else { 1.0 };
    let mode = VirtualMode {
        width: width.round() as u32,
        height: height.round() as u32,
        refresh_mhz: if hz.is_finite() && hz > 0.0 { (hz * 1000.0).round() as u32 } else { 0 },
        scale_percent: (scale * 100.0).round() as u32,
        hdr,
    }
    .sanitized();
    Some(VirtualSpec {
        width: u16::try_from(mode.width).ok()?,
        height: u16::try_from(mode.height).ok()?,
        refresh_mhz: mode.refresh_mhz,
        scale_percent: u16::try_from(mode.scale_percent).ok()?,
        hdr: mode.hdr,
    })
}

/// The output in this computer's list that is the screen the player names (`display-names`). A PC's mpv gives the GDI
/// name (`\\.\DISPLAY2`). A Mac's mpv 0.41 gives "<name> (<serial number>)", the number being `CGDisplaySerialNumber`
/// and the name `NSScreen.localizedName` without the "(1)", "(2)" macOS adds to identical displays, in mpv's language
/// (English: "Built-in Retina Display (4251086178)" where our list may say "内蔵Retinaディスプレイ"). So on a Mac the
/// serial number decides when exactly one display has it, else the name without the numbers when exactly one has it.
fn listed_output<'a>(screen: &Screen, outputs: &'a [OutputInfo], serial_of: &dyn Fn(&OutputInfo) -> Option<u32>) -> Option<&'a OutputInfo> {
    let name = screen.names.first()?;
    let as_named = outputs.iter().find(|o| o.device_name.eq_ignore_ascii_case(name) || (!o.friendly_name.is_empty() && o.friendly_name == *name));
    if as_named.is_some() {
        return as_named;
    }
    let (base, number) = numbered(name)?;
    // 0: the display has no serial number (some external ones)
    let serial = number.parse::<u32>().ok().filter(|&serial| serial != 0);
    if let Some(found) = serial.and_then(|serial| only(outputs.iter().filter(|o| serial_of(o) == Some(serial)))) {
        return Some(found);
    }
    only(outputs.iter().filter(|o| !o.friendly_name.is_empty() && numbered(&o.friendly_name).map_or(o.friendly_name.as_str(), |(b, _)| b) == base))
}

/// "DELL U2720Q (2)" → ("DELL U2720Q", "2"); None for a name that does not end in a number in brackets.
fn numbered(name: &str) -> Option<(&str, &str)> {
    let (base, number) = name.strip_suffix(')')?.rsplit_once(" (")?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some((base, number))
}

/// The one item there is; None for none or several.
fn only<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

/// A Mac display's serial number (`CGDisplaySerialNumber`, 0 when it has none), by the display id our list gives as
/// its device name.
#[cfg(target_os = "macos")]
fn display_serial(output: &OutputInfo) -> Option<u32> {
    output.device_name.parse().ok().map(|id| objc2_core_graphics::CGDisplaySerialNumber(id))
}

#[cfg(not(target_os = "macos"))]
fn display_serial(_output: &OutputInfo) -> Option<u32> {
    None
}

/// "3024x1964 at 120 Hz, scaled 200 %, HDR"
fn describe(spec: &VirtualSpec) -> String {
    VirtualMode {
        width: u32::from(spec.width),
        height: u32::from(spec.height),
        refresh_mhz: spec.refresh_mhz,
        scale_percent: u32::from(spec.scale_percent),
        hdr: spec.hdr,
    }
    .describe()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use hdrcast_control::{Button, Grant, HostControl, Injector, Key};

    use super::*;
    use crate::mpv_ipc::Handlers;

    const KEY: [u8; 32] = [7; 32];

    /// What reaches the host's operating system.
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<String>>>);

    impl Recorder {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    impl Injector for Recorder {
        fn pointer(&mut self, x: u16, y: u16) {
            self.0.lock().unwrap().push(format!("move {x},{y}"));
        }
        fn button(&mut self, button: Button, down: bool) {
            self.0.lock().unwrap().push(format!("{button:?} {}", if down { "down" } else { "up" }));
        }
        fn wheel(&mut self, axis: u8, delta: i16) {
            self.0.lock().unwrap().push(format!("wheel {axis} {delta}"));
        }
        fn modifier(&mut self, _bit: u8, _down: bool) {}
        fn key(&mut self, _key: Key, _down: bool) {}
    }

    /// A viewer link whose datagrams go to a host that lets this viewer control it.
    struct Pair {
        link: Arc<ViewerControlLink>,
        to_host: mpsc::Receiver<Vec<u8>>,
        host: HostControl,
        rec: Recorder,
        started: Instant,
    }

    impl Pair {
        fn new() -> Self {
            let (tx, to_host) = mpsc::channel();
            let tx = Mutex::new(tx);
            let link =
                ViewerControlLink::start(Arc::new(move |d: &[u8]| tx.lock().unwrap().send(d.to_vec()).is_ok()), Arc::new(|_: &str| {}), None, false);
            let rec = Recorder::default();
            let host = HostControl::new(&KEY, Grant::Allow, Box::new(rec.clone()));
            let mut pair = Self { link, to_host, host, rec, started: Instant::now() };
            pair.link.session("sid", Some(KEY));
            assert!(pair.carry_until(|p| p.link.state() == "granted"), "control was not taken: {}", pair.link.state());
            pair
        }

        fn mpv(&self, line: &str) {
            self.link.on_ipc_message(&MpvIpcMessage::try_parse_line(line).unwrap());
        }

        fn mouse(&self, x: i32, y: i32, hover: bool) {
            self.mpv(&format!(r#"{{"event":"property-change","id":13,"name":"mouse-pos","data":{{"x":{x},"y":{y},"hover":{hover}}}}}"#));
        }

        /// Carries datagrams both ways until `done` holds (true) or two seconds have passed (false).
        fn carry_until(&mut self, done: impl Fn(&Self) -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                while let Ok(d) = self.to_host.try_recv() {
                    if let Some(reply) = self.host.on_datagram(&d, self.started.elapsed().as_micros() as i64) {
                        self.link.on_datagram(&reply);
                    }
                }
                if done(self) {
                    return true;
                }
                thread::sleep(Duration::from_millis(2));
            }
            false
        }

        /// What the host does with what the viewer sends over the next 100 ms (a dozen sends' worth).
        fn injected(&mut self) -> Vec<String> {
            let until = Instant::now() + Duration::from_millis(100);
            self.carry_until(|_| Instant::now() >= until);
            self.rec.take()
        }
    }

    #[test]
    fn the_pointer_follows_even_when_mpv_has_lost_track_of_hover() {
        let mut p = Pair::new();
        // a 1920x1200 window with the 16:9 picture between bars of 60 at the top and the bottom
        p.mpv(r#"{"event":"property-change","id":14,"name":"osd-dimensions","data":{"w":1920,"h":1200,"par":1.0,"aspect":1.6,"mt":60,"mb":60,"ml":0,"mr":0}}"#);
        p.mouse(960, 600, true);
        assert_eq!(p.injected(), ["move 32768,32768"]);

        // macOS mpv 0.41 after its window has changed size or gone full screen under the pointer: hover is false
        // at the same spot, and stays false while the pointer moves on
        p.mouse(960, 600, false);
        assert!(p.injected().is_empty());
        p.mouse(480, 330, false);
        assert_eq!(p.injected(), ["move 16384,16384"]);
        p.mouse(1440, 870, false);
        assert_eq!(p.injected(), ["move 49151,49151"]);

        // over the black bar: nothing to aim at
        p.mouse(1440, 30, false);
        assert!(p.injected().is_empty());

        // really leaving (no new position): the host's pointer stays, also when the window then changes shape
        p.mouse(1440, 870, false);
        p.mouse(1440, 870, false);
        p.mpv(r#"{"event":"property-change","id":14,"name":"osd-dimensions","data":{"w":1920,"h":1080,"par":1.0,"aspect":1.777778,"mt":0,"mb":0,"ml":0,"mr":0}}"#);
        assert!(p.injected().is_empty());

        // a restarted mpv reports 0,0 before anything has moved: not a move to the corner
        let ipc = MpvIpcClient::start(
            "/nonexistent/hdrcast-test.sock",
            Handlers { log: Box::new(|_| {}), message: Box::new(|_| {}), connected: Box::new(|| {}) },
            || false,
        );
        p.link.ipc_ready(ipc);
        p.mouse(0, 0, false);
        assert!(p.injected().is_empty());
        p.mouse(960, 540, false);
        assert_eq!(p.injected(), ["move 32768,32768"]);
        p.link.stop();
    }

    #[test]
    fn touchpad_steps_reach_the_host_as_fractions_of_a_notch() {
        let mut p = Pair::new();
        // as mpv 0.41 sends them: [key-binding, name, state, key, text, scale, arg]
        p.mpv(r#"{"event":"client-message","args":["key-binding","hdrcast-input","p--","WHEEL_DOWN","","0.250000",""]}"#);
        p.mpv(r#"{"event":"client-message","args":["key-binding","hdrcast-input","p--","WHEEL_UP","","1.000000",""]}"#);
        // an mpv without the scale argument: a whole notch
        p.mpv(r#"{"event":"client-message","args":["key-binding","hdrcast-input","p-","WHEEL_UP",""]}"#);
        p.mpv(r#"{"event":"client-message","args":["key-binding","hdrcast-input","dm-","MBTN_LEFT","","1.000000",""]}"#);
        p.mpv(r#"{"event":"client-message","args":["key-binding","hdrcast-input","um-","MBTN_LEFT","","1.000000",""]}"#);
        assert_eq!(p.injected(), ["wheel 0 -30", "wheel 0 120", "wheel 0 120", "Left down", "Left up"]);
        p.link.stop();
    }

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

    fn output(device_name: &str, friendly_name: &str, width: i32, height: i32, hz: f64, hdr: bool) -> OutputInfo {
        OutputInfo {
            device_name: device_name.to_string(),
            friendly_name: friendly_name.to_string(),
            width,
            height,
            refresh_rate: hz,
            hdr,
            ..OutputInfo::default()
        }
    }

    #[test]
    fn the_screen_is_measured_as_this_computer_lists_it_and_scaled_as_the_player_says() {
        let outputs = [
            output(r"\\.\DISPLAY1", "AW2523HF", 1920, 1080, 360.0, false),
            output(r"\\.\DISPLAY2", "AW3225QF", 3840, 2160, 239.99, true),
        ];
        // a PC: by its GDI name, HDR as listed, 150 %
        let pc = Screen { width: 3840.0, height: 2160.0, fps: 240.0, scale: 1.5, names: vec![r"\\.\DISPLAY2".to_string()] };
        assert_eq!(
            screen_spec(&pc, &outputs),
            Some(VirtualSpec { width: 3840, height: 2160, refresh_mhz: 239_990, scale_percent: 150, hdr: true })
        );
        // a Mac: by its product name, in pixels, Retina
        let mac_outputs = [output("", "Built-in Retina Display", 3024, 1964, 120.0, true)];
        let mac = Screen { width: 1512.0, height: 982.0, fps: 120.0, scale: 2.0, names: vec!["Built-in Retina Display".to_string()] };
        assert_eq!(
            screen_spec(&mac, &mac_outputs),
            Some(VirtualSpec { width: 3024, height: 1964, refresh_mhz: 120_000, scale_percent: 200, hdr: true })
        );
        // a screen the list does not have: as the player measures it, an even size, SDR
        let other = Screen { width: 1365.0, height: 767.0, fps: 59.94, scale: 1.0, names: vec!["elsewhere".to_string()] };
        assert_eq!(
            screen_spec(&other, &outputs),
            Some(VirtualSpec { width: 1364, height: 766, refresh_mhz: 59_940, scale_percent: 100, hdr: false })
        );
        // nothing said yet
        assert_eq!(screen_spec(&Screen::default(), &outputs), None);
        assert_eq!(describe(&screen_spec(&pc, &outputs).unwrap()), "3840x2160 at 239.99 Hz, scaled 150 %, HDR");
    }

    #[test]
    fn a_macs_screen_is_found_by_the_serial_number_mpv_puts_after_its_name() {
        // our list as a Mac in Japanese has it (device names are display ids, two identical displays numbered by
        // macOS), and mpv 0.41's names for them: English, with CGDisplaySerialNumber in brackets
        let outputs = [
            output("1", "内蔵Retinaディスプレイ", 3024, 1964, 120.0, true),
            output("2", "DELL U2720Q (1)", 3840, 2160, 60.0, false),
            output("3", "DELL U2720Q (2)", 3840, 2160, 60.0, true),
        ];
        let serials = |o: &OutputInfo| match o.device_name.as_str() {
            "1" => Some(4_251_086_178),
            "2" => Some(11),
            "3" => Some(12),
            _ => None,
        };
        let screen = |name: &str| Screen { width: 3024.0, height: 1964.0, fps: 120.0, scale: 2.0, names: vec![name.to_string()] };
        let found = |name: &str, outputs: &[OutputInfo]| {
            listed_output(&screen(name), outputs, &serials).map(|o| o.device_name.clone())
        };
        assert_eq!(found("Built-in Retina Display (4251086178)", &outputs).as_deref(), Some("1"));
        assert_eq!(found("DELL U2720Q (12)", &outputs).as_deref(), Some("3"));
        // no serial number (0), or one not listed: by the name without the numbers, if only one display has it
        assert_eq!(found("DELL U2720Q (0)", &outputs), None, "two displays have that name");
        assert_eq!(found("Built-in Retina Display (77)", &outputs), None, "our list has it in another language");
        let one_dell = [outputs[0].clone(), output("5", "DELL U2720Q", 3840, 2160, 60.0, true)];
        assert_eq!(found("DELL U2720Q (0)", &one_dell).as_deref(), Some("5"));
        // as listed (a PC's GDI name, an older mpv's plain name), or not at all
        assert_eq!(found("内蔵Retinaディスプレイ", &outputs).as_deref(), Some("1"));
        assert_eq!(found("Sidecar Display", &outputs), None);
        assert_eq!(numbered("DELL U2720Q (2)"), Some(("DELL U2720Q", "2")));
        assert_eq!(numbered("Display (A)"), None);
        assert_eq!(numbered("Display ()"), None);
    }
}
