//! Remote control, viewer side: mpv's window is where the stream plays, so mpv tells us (over its JSON IPC)
//! where the pointer is and which keys and buttons go down; those go to the host over the P2P side channel.
//!
//! While the host allows control, an input section is switched on in mpv that sends every key to this IPC
//! client instead of acting on it (see `hdrcast_control::keys`); Ctrl+Alt+Enter stays with the player and
//! toggles full screen. On a Mac the host is told that the keys come from a Mac's keyboard (Command where a PC
//! has Ctrl). While this viewer controls the host, the host also says which displays it has, and the panel over
//! the player can have it share another one (`hdrcast_control::displays`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use hdrcast_control::displays::{self, ViewerDisplays};
use hdrcast_control::{keys, ControlState, ViewerControl};
use hdrcast_media::receiver::mpv_ipc::{observed, MpvIpcMessage, MpvIpcMessageKind};
use serde_json::{json, Value};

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
    last_state: Option<ControlState>,
}

pub struct ViewerControlLink {
    inner: Mutex<Inner>,
    send: SendFn,
    log: LogFn,
    started: Instant,
    stopped: AtomicBool,
}

impl ViewerControlLink {
    pub fn start(send: SendFn, log: LogFn) -> Arc<Self> {
        let link = Arc::new(Self {
            inner: Mutex::new(Inner::default()),
            send,
            log,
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
        inner.last_state = None;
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
        let mut inner = self.inner.lock().unwrap();
        if displays::is_display_datagram(payload) {
            if let Some(displays) = inner.displays.as_mut() {
                displays.on_datagram(payload, now);
            }
        } else if let Some(control) = inner.control.as_mut() {
            control.on_datagram(payload);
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
        // the new mpv starts again from 0,0: that is not a move
        inner.mouse = (0.0, 0.0, false);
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
                        if let Some(control) = inner.control.as_mut() {
                            control.key_binding_scaled(args[2], args[3], scale);
                        }
                    }
                }
                Some("property-change") => {
                    let number = |v: &Value, key: &str| v.get(key).and_then(Value::as_f64).unwrap_or(0.0);
                    match msg.name.as_deref() {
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
        let (datagram, pick) = {
            let mut guard = self.inner.lock().unwrap();
            let inner = &mut *guard;
            let released = inner.released;
            let Some(control) = inner.control.as_mut() else { return };
            // This computer may control the host as soon as it connects: take it, unless the user gave it back.
            if control.state(now) == ControlState::Allowed && !released {
                control.set_wants(true);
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
            (datagram, pick)
        };
        if let Some(line) = note {
            (self.log)(line);
        }
        for datagram in [datagram, pick].into_iter().flatten() {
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
        inner.sid.clear();
        let _ = &inner.last_state;
        Self::sync_section(&mut inner, false);
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let mut inner = self.inner.lock().unwrap();
        inner.control = None;
        inner.displays = None;
        Self::sync_section(&mut inner, false);
        inner.ipc = None;
    }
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
            let link = ViewerControlLink::start(Arc::new(move |d: &[u8]| tx.lock().unwrap().send(d.to_vec()).is_ok()), Arc::new(|_: &str| {}));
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
}
