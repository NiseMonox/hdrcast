//! The viewer's half: mpv's pointer position and key messages in, sealed datagrams out.

use std::collections::VecDeque;

use crate::keys::{parse_mpv_key, Input, Key, Mods, CAPS_LOCK_CODE};
use crate::wire::{Channel, Event, EventKind, GrantState, HostMessage, ViewerMessage, MAX_EVENTS_PER_PACKET, RELEASED_UNUSED};

/// Pointer moves are sent at most this often (125 Hz); the newest position wins.
const MOVE_INTERVAL_US: i64 = 8_000;
/// Unacknowledged keys and buttons are resent this often until the host confirms them.
const RESEND_INTERVAL_US: i64 = 40_000;
/// With nothing to say, still tell the host we want control (and learn its answer) this often.
const HEARTBEAT_US: i64 = 500_000;
/// The host has not answered for this long: it does not speak this protocol (an older version).
const UNSUPPORTED_AFTER_US: i64 = 5_000_000;
/// Events kept while waiting for acknowledgement; beyond this the oldest are dropped and the host resynchronises.
const MAX_PENDING: usize = 256;
/// The modifier keys a Mac reports held for as long as they are ([`ViewerControl::modifiers`]). Shift is not held on
/// the host: mpv folds it into the character it reports ("A", not "Shift+a"), so a key could never say whether it was
/// still held. A Shift pressed by itself reaches the host as one tap instead, from either kind of viewer.
const OWN_MODIFIERS: [u8; 3] = [Mods::CTRL, Mods::ALT, Mods::META];
/// After a key showed a modifier going down or up, the system's own reading of it may lag behind for this long.
const MODIFIER_GRACE_US: i64 = 30_000;
/// A Shift let go of by itself is sent this long after the reading showed it let go, or before the next thing that
/// comes: mpv's message about a key pressed together with it can arrive after the reading (and before it).
const LONE_SHIFT_GRACE_US: i64 = 40_000;

/// Where a press of Shift stands, in the system's reading ([`ViewerControl::modifiers`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShiftPress {
    Up,
    /// Held, with nothing else since it went down.
    Alone,
    /// Held, and used with something else (or already down when the player got the keyboard): no tap.
    Spoiled,
    /// Let go of by itself at this time: a tap, sent after [`LONE_SHIFT_GRACE_US`] or before the next thing.
    Released(i64),
}

/// What to show the viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlState {
    /// Not asked for, and the host has not said yet what it would do.
    Off,
    /// Not asked for; the host would ask its user.
    Offered,
    /// Not asked for; the host would allow it at once (this device may control it).
    Allowed,
    /// Asked; the host's user has not answered (or no answer has arrived yet).
    Requested,
    Granted,
    Denied,
    /// The host never answered: it runs a version without remote control.
    Unsupported,
}

pub struct ViewerControl {
    channel: Channel,
    wants: bool,
    /// The keys come from a Mac's keyboard (see [`ViewerControl::with_mac_keyboard`]).
    mac_keyboard: bool,
    grant: Option<GrantState>,
    pointer: (u16, u16, bool),
    dirty: bool,
    next_seq: u32,
    pending: VecDeque<(u32, Event)>,
    started_us: i64,
    last_send_us: i64,
    /// The latest time any call was given: what a key from mpv is stamped with.
    now_us: i64,
    /// The keyboard's own modifier keys are reported ([`ViewerControl::modifiers`]): the system has been seen to show
    /// one held down, so its readings can be trusted.
    modifiers_live: bool,
    /// Modifier keys the host was told are held down (by themselves or by a key that came with them).
    modifiers_held: u8,
    /// Modifiers that were already down when the player got the keyboard: not reported until they are let go.
    modifiers_ignored: u8,
    /// The player has the keyboard (as of the last [`ViewerControl::modifiers`]).
    keyboard: bool,
    /// When a key from mpv last changed a modifier in `modifiers_held` (by its bit's position).
    modifier_set_by_key: [Option<i64>; 4],
    shift: ShiftPress,
    /// When a key that came with Shift last arrived while the reading did not show Shift held (yet).
    shifted_input_us: Option<i64>,
    /// Shift taps sent so far.
    shift_taps: u32,
    /// The keyboard's Caps Lock (on or off) as last read while the player had the keyboard; `None` until the first
    /// reading since the player got it ([`ViewerControl::caps_lock`]).
    caps: Option<bool>,
    /// Presses of Caps Lock sent so far.
    caps_presses: u32,
}

impl ViewerControl {
    /// `key` is the session's control key; `now_us` any monotonic clock (the same one for every later call).
    /// Without `wants_control` the viewer still says it is there (every half second), so the host's answer
    /// tells it whether control would be allowed, asked about, or refused.
    pub fn new(key: &[u8; 32], wants_control: bool, now_us: i64) -> Self {
        Self {
            channel: Channel::viewer(key),
            wants: wants_control,
            mac_keyboard: false,
            grant: None,
            pointer: (0, 0, false),
            dirty: false,
            next_seq: 1,
            pending: VecDeque::new(),
            started_us: now_us,
            last_send_us: i64::MIN / 2,
            now_us,
            modifiers_live: false,
            modifiers_held: 0,
            modifiers_ignored: 0,
            keyboard: false,
            modifier_set_by_key: [None; 4],
            shift: ShiftPress::Up,
            shifted_input_us: None,
            shift_taps: 0,
            caps: None,
            caps_presses: 0,
        }
    }

    /// The keys come from a Mac's keyboard, where Command is the key for Ctrl's shortcuts: the host is told, and
    /// one that is not a Mac takes Command as Ctrl and Control as the Windows key (docs/design.md §9).
    pub fn with_mac_keyboard(mut self, mac: bool) -> Self {
        self.mac_keyboard = mac;
        self
    }

    pub fn state(&self, now_us: i64) -> ControlState {
        let silent = now_us - self.started_us > UNSUPPORTED_AFTER_US;
        match (self.wants, self.grant) {
            (_, Some(GrantState::Denied)) => ControlState::Denied,
            (true, Some(GrantState::Granted)) => ControlState::Granted,
            (true, Some(GrantState::Pending)) => ControlState::Requested,
            (false, Some(GrantState::Granted)) => ControlState::Allowed,
            (false, Some(GrantState::Pending)) => ControlState::Offered,
            (_, None) if silent => ControlState::Unsupported,
            (true, None) => ControlState::Requested,
            (false, None) => ControlState::Off,
        }
    }

    pub fn granted(&self) -> bool {
        self.wants && self.grant == Some(GrantState::Granted)
    }

    pub fn wants(&self) -> bool {
        self.wants
    }

    /// Asks for control (true) or gives it back (false), from the next datagram on. Giving it back drops what
    /// was not sent yet; the host lets go of anything still held down.
    pub fn set_wants(&mut self, wants: bool) {
        if wants == self.wants {
            return;
        }
        self.wants = wants;
        if !wants {
            self.pending.clear();
            self.forget_modifiers();
        }
        self.dirty = true;
    }

    /// The pointer, as fractions of the picture (0,0 = top left). `inside` is false over the black bars or
    /// outside the window; the host then leaves its pointer where it is.
    pub fn pointer(&mut self, x: f64, y: f64, inside: bool) {
        let to_u16 = |v: f64| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
        let next = (to_u16(x), to_u16(y), inside);
        if next != self.pointer {
            self.pointer = next;
            self.dirty = true;
        }
    }

    /// One `key-binding` client message from mpv: `state` is its second argument ("d-", "u-", "r-", "p-", with
    /// "m" in place of "-" for mouse buttons), `key_name` the third ("Ctrl+a", "MBTN_LEFT"). A wheel step is taken
    /// as a whole notch; [`Self::key_binding_scaled`] says how much of one it is.
    pub fn key_binding(&mut self, state: &str, key_name: &str) {
        self.key_binding_scaled(state, key_name, 1.0);
    }

    /// [`Self::key_binding`] with mpv's fifth argument, `scale`: how many notches a wheel step is worth. A mouse
    /// wheel says 1; a touchpad sends many steps of a fraction each, and the host gets each as that fraction of a
    /// notch (a whole notch per step made a touchpad scroll the host many times too far).
    pub fn key_binding_scaled(&mut self, state: &str, key_name: &str, scale: f64) {
        if !self.granted() {
            return;
        }
        let Some((mods, input)) = parse_mpv_key(key_name) else { return };
        let phase = state.as_bytes().first().copied().unwrap_or(b'p');
        // Anything that goes down (a repeat too) or turns the wheel: a Shift held now was not pressed by itself.
        let goes_down = match input {
            Input::Button(_) => matches!(phase, b'd' | b'p'),
            Input::Key(_) | Input::Wheel { .. } => phase != b'u',
        };
        if goes_down {
            // mpv folds Shift into a character ("A"); other keys, buttons and the wheel keep it as a prefix
            let shifted = mods.has(Mods::SHIFT) || matches!(input, Input::Key(Key::Char(c)) if c.is_uppercase());
            self.shift_saw_input(shifted);
        }
        // What goes down (or turns the wheel) comes with the modifiers held at that moment; an up or a repeat only
        // says again what its down said.
        if matches!(phase, b'd' | b'p') {
            self.modifiers_from_key(mods.0);
        }
        match input {
            Input::Wheel { axis, direction } => {
                let arg = (f64::from(direction) * 120.0 * scale).round() as i16; // `as` saturates
                if phase != b'u' && arg != 0 {
                    self.push(Event { kind: EventKind::Wheel, mods: mods.0, code: axis as u32, arg });
                }
            }
            Input::Button(button) => match phase {
                b'd' => self.push(Event { kind: EventKind::ButtonDown, mods: mods.0, code: button as u32, arg: 0 }),
                b'u' => self.push(Event { kind: EventKind::ButtonUp, mods: mods.0, code: button as u32, arg: 0 }),
                b'p' => {
                    self.push(Event { kind: EventKind::ButtonDown, mods: mods.0, code: button as u32, arg: 0 });
                    self.push(Event { kind: EventKind::ButtonUp, mods: mods.0, code: button as u32, arg: 0 });
                }
                _ => {}
            },
            Input::Key(key) => match phase {
                // A repeat is another key-down: injected keys do not auto-repeat on the host by themselves.
                b'd' | b'r' => self.push(Event { kind: EventKind::KeyDown, mods: mods.0, code: key.code(), arg: 0 }),
                b'u' => self.push(Event { kind: EventKind::KeyUp, mods: mods.0, code: key.code(), arg: 0 }),
                _ => {
                    self.push(Event { kind: EventKind::KeyDown, mods: mods.0, code: key.code(), arg: 0 });
                    self.push(Event { kind: EventKind::KeyUp, mods: mods.0, code: key.code(), arg: 0 });
                }
            },
        }
    }

    /// The keyboard's modifier keys as the system has them now ([`Mods`] bits), while the player has the keyboard;
    /// `None` while another window has it. Call every few milliseconds while watching. mpv reports a modifier only
    /// together with another key ("Meta+c"), so on its own the host never heard of one.
    ///
    /// A Shift pressed and let go of with nothing else in between reaches the host as one tap, from any viewer (a
    /// PC's input method switches between Chinese and English on it).
    ///
    /// A Mac's Command, Option and Control (Meta, Alt, Ctrl) are held on the host for as long as they are held, and a
    /// press on its own reaches it too (Control alone opens the Start menu of a PC, Option held over several Tabs
    /// keeps Alt+Tab's switcher open). Nothing of these is reported until the system has shown one held down: where
    /// it never says (no permission), keys stay as they were. A PC's own are left to the keys they come with.
    pub fn modifiers(&mut self, held: Option<u8>, now_us: i64) {
        self.now_us = now_us;
        if !self.granted() {
            // the host lets go of everything by itself when control ends
            self.forget_modifiers();
            return;
        }
        let Some(held) = held else {
            // the keyboard went to another window: the host lets go, without the press counting on its own
            if self.keyboard {
                self.keyboard = false;
                // a Shift let go of by itself just before still counts; one held now was not let go of here
                if let ShiftPress::Released(_) = self.shift {
                    self.push_shift_tap();
                }
                self.shift = ShiftPress::Up;
                for bit in OWN_MODIFIERS {
                    if self.modifiers_held & bit != 0 {
                        self.push_modifier(bit, false, true);
                    }
                }
            }
            return;
        };
        let gained = !self.keyboard;
        self.keyboard = true;
        self.track_shift(held, gained, now_us);
        if !self.mac_keyboard {
            return;
        }
        let held = held & (Mods::CTRL | Mods::ALT | Mods::META);
        if gained {
            // already down when the keyboard came (a Command+Tab back, a Control+arrow from another Space): those
            // belong to whatever happened elsewhere, and count again from their next press
            self.modifiers_ignored = held;
        }
        self.modifiers_ignored &= held;
        if held != 0 {
            self.modifiers_live = true;
        }
        if !self.modifiers_live {
            return;
        }
        let wanted = held & !self.modifiers_ignored;
        for bit in OWN_MODIFIERS {
            let slot = bit.trailing_zeros() as usize;
            let want = wanted & bit != 0;
            if want == (self.modifiers_held & bit != 0) {
                self.modifier_set_by_key[slot] = None;
                continue;
            }
            // a key from mpv said otherwise a moment ago: the system's reading may not have caught up yet
            if self.modifier_set_by_key[slot].is_some_and(|at| now_us - at < MODIFIER_GRACE_US) {
                continue;
            }
            self.modifier_set_by_key[slot] = None;
            self.push_modifier(bit, want, false);
        }
    }

    /// Whether the keyboard's Caps Lock is on (`Some`) as the system has it now, while the player has the keyboard;
    /// `None` while another window has it. Call before [`ViewerControl::modifiers`], with the same reading.
    ///
    /// mpv never reports Caps Lock. A Mac's switches on and off with each press, so a change while the player has the
    /// keyboard is one press, and the host gets a press of its own (0.3.14): its Caps Lock does whatever it does there
    /// (an input method may switch language on it). The two are not kept the same, and a change made elsewhere (the
    /// state the player finds when it gets the keyboard) is no press. A PC's is left alone: Windows hands mpv the
    /// characters with it applied already, and the host's own would apply it a second time.
    pub fn caps_lock(&mut self, on: Option<bool>) {
        if !self.granted() || !self.mac_keyboard {
            self.caps = None;
            return;
        }
        let Some(on) = on else {
            self.caps = None;
            return;
        };
        if self.caps.replace(on).is_none_or(|was| was == on) {
            return;
        }
        // pressed while Shift was held: that Shift was not pressed by itself (one let go of just before goes first)
        self.shift_saw_input(false);
        self.push(Event { kind: EventKind::KeyDown, mods: self.modifiers_held, code: CAPS_LOCK_CODE, arg: 0 });
        self.push(Event { kind: EventKind::KeyUp, mods: self.modifiers_held, code: CAPS_LOCK_CODE, arg: 0 });
        self.caps_presses = self.caps_presses.saturating_add(1);
    }

    /// How many presses of Caps Lock were sent ([`ViewerControl::caps_lock`]).
    pub fn caps_presses(&self) -> u32 {
        self.caps_presses
    }

    /// The keyboard's own modifiers are being reported ([`ViewerControl::modifiers`]).
    pub fn modifiers_live(&self) -> bool {
        self.modifiers_live
    }

    /// How many times a Shift pressed by itself was sent ([`ViewerControl::modifiers`]).
    pub fn shift_taps(&self) -> u32 {
        self.shift_taps
    }

    /// Follows Shift in the system's reading (`held`: Shift and the other modifiers; `gained`: the player has just got
    /// the keyboard). A press that nothing went with becomes a tap once it is let go.
    fn track_shift(&mut self, held: u8, gained: bool, now_us: i64) {
        let shift = held & Mods::SHIFT != 0;
        let others = held & !Mods::SHIFT != 0;
        if let ShiftPress::Released(at) = self.shift {
            // before whatever comes next (Shift again, another modifier), or once no key from mpv has said that it
            // went down with Shift still held
            if shift || others || now_us - at >= LONE_SHIFT_GRACE_US {
                self.push_shift_tap();
                self.shift = ShiftPress::Up;
            }
        }
        // a key that came with Shift arrived just before the reading showed Shift: the press is not one by itself
        let shifted_key = self.shifted_input_us.is_some_and(|at| now_us - at < LONE_SHIFT_GRACE_US);
        if shift {
            self.shifted_input_us = None;
        }
        self.shift = match self.shift {
            // not by itself: already down when the keyboard came (a Shift+click into the window), down together with
            // another modifier, or just after a key that came with it
            ShiftPress::Up if shift => {
                if gained || others || shifted_key {
                    ShiftPress::Spoiled
                } else {
                    ShiftPress::Alone
                }
            }
            // let go in the same moment as another modifier went down: which came first cannot be told, so no tap
            ShiftPress::Alone if !shift && others => ShiftPress::Up,
            ShiftPress::Alone if !shift => ShiftPress::Released(now_us),
            ShiftPress::Alone if others => ShiftPress::Spoiled,
            ShiftPress::Spoiled if !shift => ShiftPress::Up,
            state => state,
        };
    }

    /// A key, a button or the wheel came from mpv (`shifted`: it says Shift was held with it). A Shift held now was
    /// used with it; one let go of by itself a moment ago goes to the host first, unless the key says it went down
    /// while Shift was still held (mpv's message came after the reading showed Shift let go).
    fn shift_saw_input(&mut self, shifted: bool) {
        match self.shift {
            ShiftPress::Alone => self.shift = ShiftPress::Spoiled,
            ShiftPress::Released(_) => {
                if !shifted {
                    self.push_shift_tap();
                }
                self.shift = ShiftPress::Up;
            }
            ShiftPress::Up if shifted => self.shifted_input_us = Some(self.now_us),
            ShiftPress::Up | ShiftPress::Spoiled => {}
        }
    }

    /// Shift pressed and let go of with nothing in between: its down and up together, so the host never holds a Shift
    /// of its own ([`OWN_MODIFIERS`] says why) and it acts only as a press on its own does.
    fn push_shift_tap(&mut self) {
        let code = Mods::key_code(Mods::SHIFT);
        self.push(Event { kind: EventKind::KeyDown, mods: self.modifiers_held | Mods::SHIFT, code, arg: 0 });
        self.push(Event { kind: EventKind::KeyUp, mods: self.modifiers_held, code, arg: 0 });
        self.shift_taps = self.shift_taps.saturating_add(1);
    }

    /// A key from mpv went down with `mods` held: the host hears of a modifier the system's reading has not shown
    /// yet (or still shows after it was let go) before that key, so the two never disagree on the host.
    fn modifiers_from_key(&mut self, mods: u8) {
        if !self.modifiers_live {
            return;
        }
        // used now, so no longer one that was already down when the keyboard came
        self.modifiers_ignored &= !mods;
        for bit in OWN_MODIFIERS {
            let want = mods & bit != 0;
            if want != (self.modifiers_held & bit != 0) {
                self.push_modifier(bit, want, false);
                self.modifier_set_by_key[bit.trailing_zeros() as usize] = Some(self.now_us);
            }
        }
    }

    fn push_modifier(&mut self, bit: u8, down: bool, unused: bool) {
        if down {
            self.modifiers_held |= bit;
        } else {
            self.modifiers_held &= !bit;
        }
        let kind = if down { EventKind::KeyDown } else { EventKind::KeyUp };
        let arg = if unused { RELEASED_UNUSED } else { 0 };
        self.push(Event { kind, mods: self.modifiers_held, code: Mods::key_code(bit), arg });
    }

    /// Control ended (the host lets go of everything by itself): the next time, modifiers held then are not ours.
    fn forget_modifiers(&mut self) {
        self.modifiers_held = 0;
        self.keyboard = false;
        self.modifier_set_by_key = [None; 4];
        self.shift = ShiftPress::Up;
        self.shifted_input_us = None;
        self.caps = None;
    }

    fn push(&mut self, event: Event) {
        if self.pending.len() >= MAX_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back((self.next_seq, event));
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        self.dirty = true;
    }

    /// A datagram from the host's side of the channel.
    pub fn on_datagram(&mut self, datagram: &[u8]) {
        let Some(plain) = self.channel.open(datagram) else { return };
        let Some(msg) = HostMessage::decode(&plain) else { return };
        let was_granted = self.granted();
        self.grant = Some(msg.state);
        while self.pending.front().is_some_and(|(seq, _)| *seq <= msg.acked_seq) {
            self.pending.pop_front();
        }
        if was_granted && !self.granted() {
            self.pending.clear();
            self.forget_modifiers();
        }
    }

    /// The datagram to send now, if one is due. Call every few milliseconds.
    pub fn poll(&mut self, now_us: i64) -> Option<Vec<u8>> {
        self.now_us = now_us;
        let since = now_us - self.last_send_us;
        let due = (self.dirty && since >= MOVE_INTERVAL_US)
            || (!self.pending.is_empty() && since >= RESEND_INTERVAL_US)
            || since >= HEARTBEAT_US;
        if !due {
            return None;
        }
        self.dirty = false;
        self.last_send_us = now_us;
        let events: Vec<Event> = self.pending.iter().take(MAX_EVENTS_PER_PACKET).map(|(_, e)| *e).collect();
        let msg = ViewerMessage {
            wants_control: self.wants,
            mac_keyboard: self.mac_keyboard,
            pointer_x: self.pointer.0,
            pointer_y: self.pointer.1,
            pointer_inside: self.pointer.2 && self.granted(),
            first_seq: self.pending.front().map_or(self.next_seq, |(seq, _)| *seq),
            events,
        };
        Some(self.channel.seal(&msg.encode()))
    }
}
