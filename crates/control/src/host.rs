//! The host's half: opens a viewer's datagrams and, once allowed, replays them through an [`Injector`].

use std::collections::HashSet;

use crate::inject::{Injector, ScreenRect};
use crate::keys::{Button, Key, Mods, CAPS_LOCK_CODE};
use crate::wire::{Channel, EventKind, GrantState, HostMessage, ViewerMessage, RELEASED_UNUSED};

/// The host's standing rule for viewers who ask for control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    /// Nobody controls this computer.
    Off,
    /// Each viewer who asks waits for the user's answer.
    Ask,
    /// Everyone in the group who asks is allowed.
    Allow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Undecided,
    Allowed,
    Refused,
}

/// Answers are sent at most this often (plus at once when the grant changes).
const REPLY_INTERVAL_US: i64 = 10_000;
/// A Mac's Command key is the one its user presses for the shortcuts a PC has on Ctrl (Command+C, Command+V...):
/// on a host that is not a Mac it acts as Ctrl, and Control as the Windows key, the way Parsec's "Swap Command and
/// Ctrl for macOS" has it. A Mac host keeps them as they are.
const SWAPS_COMMAND_AND_CONTROL: bool = !cfg!(target_os = "macos");
/// On a PC the Windows key and Alt do something when they go up without another key having gone down meanwhile (the
/// Start menu, a window's menu bar). One the viewer lets go of for it ([`RELEASED_UNUSED`], or everything let go at
/// once) is kept from that by a tap of Ctrl while it is still down, as AutoHotkey does. A Mac's modifiers do nothing
/// on their own.
const MASKS_LONE_MODIFIERS: bool = !cfg!(target_os = "macos");
/// A press of the viewer's Caps Lock comes with the modifiers held on its keyboard, Shift too (0.4.1), and they are held
/// around it as around any other key: Windows' keyboard layout gives the key in that place its meaning with them
/// (Japanese input with an English keyboard: Shift+Caps Lock is 英数, Ctrl+ ひらがな, Alt+ カタカナ). A Mac presses no
/// Caps Lock for a program, and a Shift held there around nothing would be one pressed by itself (an input method's
/// switch between languages).
const HOLDS_MODIFIERS_FOR_CAPS_LOCK: bool = !cfg!(target_os = "macos");
/// Nothing heard from the viewer for this long: let go of everything it was holding down.
const RELEASE_AFTER_US: i64 = 1_500_000;

/// One viewer's control session on the host.
pub struct HostControl {
    channel: Channel,
    injector: Box<dyn Injector>,
    policy: Grant,
    decision: Decision,
    wants: bool,
    /// The viewer types on a Mac's keyboard (it says so in every datagram).
    mac_keyboard: bool,
    applied_seq: u32,
    pointer: (u16, u16),
    held_keys: HashSet<u32>,
    held_buttons: HashSet<u32>,
    mods_down: u8,
    /// Modifier keys the viewer holds down by themselves (it reports its keyboard's, 0.3.12 on), as this computer's
    /// keys: they stay down between the keys that come with them.
    mods_held: u8,
    /// Modifiers in `mods_down` that another key, button or wheel step went down with since they went down.
    mods_used: u8,
    /// The viewer's Caps Lock is down on this computer (between the down and the up of one press of it).
    caps_down: bool,
    last_heard_us: i64,
    last_reply_us: i64,
    announce: u8,
    /// What the injector was last told about whether this viewer controls.
    active: bool,
    /// Pointer moves and events handed to the injector so far.
    input_events: u64,
}

impl HostControl {
    pub fn new(key: &[u8; 32], policy: Grant, injector: Box<dyn Injector>) -> Self {
        Self {
            channel: Channel::host(key),
            injector,
            policy,
            decision: Decision::Undecided,
            wants: false,
            mac_keyboard: false,
            applied_seq: 0,
            pointer: (u16::MAX, u16::MAX),
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
            mods_down: 0,
            mods_held: 0,
            mods_used: 0,
            caps_down: false,
            last_heard_us: 0,
            last_reply_us: i64::MIN / 2,
            announce: 0,
            active: false,
            input_events: 0,
        }
    }

    /// How many pointer moves and key, button, wheel and text events this viewer has had applied. Nothing is logged
    /// of what they are (it could be a password), but "any arrived at all" tells a viewer that sends nothing from a
    /// host that drops what it gets.
    pub fn input_events(&self) -> u64 {
        self.input_events
    }

    fn grant_state(&self) -> GrantState {
        match (self.policy, self.decision) {
            (Grant::Off, _) | (_, Decision::Refused) => GrantState::Denied,
            (_, Decision::Allowed) | (Grant::Allow, Decision::Undecided) => GrantState::Granted,
            (Grant::Ask, Decision::Undecided) => GrantState::Pending,
        }
    }

    /// The viewer asked and the user has not answered yet: show the request.
    pub fn requested(&self) -> bool {
        self.wants && self.grant_state() == GrantState::Pending
    }

    /// The viewer is controlling this computer right now.
    pub fn granted(&self) -> bool {
        self.wants && self.grant_state() == GrantState::Granted
    }

    /// The user's answer to this viewer (also how control is taken back).
    pub fn decide(&mut self, allow: bool) {
        self.decision = if allow { Decision::Allowed } else { Decision::Refused };
        self.after_change();
    }

    /// The shared display is somewhere else now: this viewer's pointer follows it ([`Injector::set_display`]).
    pub fn set_display(&mut self, display: ScreenRect) {
        self.injector.set_display(display);
    }

    /// The standing rule changed in the settings. Turning it off takes control back from everyone.
    pub fn set_policy(&mut self, policy: Grant) {
        if policy == self.policy {
            return;
        }
        self.policy = policy;
        self.after_change();
    }

    fn after_change(&mut self) {
        if !self.granted() {
            self.release_all();
        }
        self.sync_active();
        // UDP: say it a few times so the viewer's side follows promptly even if one answer is lost.
        self.announce = 3;
    }

    /// Tells the injector when this viewer starts and stops controlling, so that it can get ready before the first
    /// key (and, after the last one has been let go of, close whatever it opened).
    fn sync_active(&mut self) {
        let granted = self.granted();
        if granted != self.active {
            self.active = granted;
            self.injector.activate(granted);
        }
    }

    /// A datagram from the viewer's side of the channel. Returns the answer to send back, if one is due.
    pub fn on_datagram(&mut self, datagram: &[u8], now_us: i64) -> Option<Vec<u8>> {
        let plain = self.channel.open(datagram)?;
        let msg = ViewerMessage::decode(&plain)?;
        self.last_heard_us = now_us;
        self.mac_keyboard = msg.mac_keyboard;
        if msg.wants_control != self.wants {
            self.wants = msg.wants_control;
            if !self.wants {
                self.release_all();
            }
            self.sync_active();
        }
        if self.granted() {
            self.apply(&msg);
        } else {
            // Not allowed (yet): acknowledge so the viewer's queue does not grow, but do nothing.
            let last = msg.first_seq.wrapping_add(msg.events.len() as u32).wrapping_sub(1);
            if !msg.events.is_empty() {
                self.applied_seq = last;
            }
        }
        if now_us - self.last_reply_us >= REPLY_INTERVAL_US || !msg.events.is_empty() {
            return Some(self.reply(now_us));
        }
        None
    }

    fn apply(&mut self, msg: &ViewerMessage) {
        if msg.pointer_inside && (msg.pointer_x, msg.pointer_y) != self.pointer {
            self.pointer = (msg.pointer_x, msg.pointer_y);
            self.input_events += 1;
            self.injector.pointer(msg.pointer_x, msg.pointer_y);
        }
        if msg.events.is_empty() {
            return;
        }
        let expected = self.applied_seq.wrapping_add(1);
        // The viewer dropped events we never saw (its queue overflowed while the path was down): whatever was
        // held then may never get its release, so let go of everything and continue from what it sends now.
        let gap = self.applied_seq != 0 && msg.first_seq.wrapping_sub(expected) < u32::MAX / 2 && msg.first_seq != expected;
        if gap {
            self.release_all();
        }
        for (i, event) in msg.events.iter().enumerate() {
            let seq = msg.first_seq.wrapping_add(i as u32);
            let fresh = if gap || self.applied_seq == 0 {
                true
            } else {
                // newer than the last one applied, allowing for wrap-around
                seq.wrapping_sub(self.applied_seq).wrapping_sub(1) < u32::MAX / 2
            };
            if !fresh {
                continue;
            }
            self.applied_seq = seq;
            self.input_events += 1;
            let mods = self.host_mods(event.mods);
            if event.code == CAPS_LOCK_CODE && matches!(event.kind, EventKind::KeyDown | EventKind::KeyUp) {
                self.caps_lock_press(event.kind == EventKind::KeyDown, mods);
                continue;
            }
            if let (EventKind::KeyDown | EventKind::KeyUp, Some(bit)) = (event.kind, Mods::of_key_code(event.code)) {
                let down = event.kind == EventKind::KeyDown;
                self.modifier_key(self.host_mods(bit), down, event.arg == RELEASED_UNUSED);
                continue;
            }
            match event.kind {
                EventKind::KeyDown => {
                    let Some(key) = Key::from_code(event.code) else { continue };
                    self.sync_mods(mods);
                    self.held_keys.insert(event.code);
                    self.injector.key(key, true);
                    self.mods_used |= self.mods_down;
                }
                EventKind::KeyUp => {
                    let Some(key) = Key::from_code(event.code) else { continue };
                    if self.held_keys.remove(&event.code) {
                        self.injector.key(key, false);
                    }
                    self.release_mods_if_idle();
                }
                EventKind::ButtonDown => {
                    let Some(button) = Button::from_code(event.code) else { continue };
                    self.sync_mods(mods);
                    self.held_buttons.insert(event.code);
                    self.injector.button(button, true);
                    self.mods_used |= self.mods_down;
                }
                EventKind::ButtonUp => {
                    let Some(button) = Button::from_code(event.code) else { continue };
                    if self.held_buttons.remove(&event.code) {
                        self.injector.button(button, false);
                    }
                    self.release_mods_if_idle();
                }
                EventKind::Wheel => {
                    self.sync_mods(mods);
                    self.injector.wheel(event.code as u8, event.arg);
                    self.mods_used |= self.mods_down;
                    self.release_mods_if_idle();
                }
                EventKind::Text => {
                    if let Some(c) = char::from_u32(event.code).filter(|c| !c.is_control()) {
                        self.injector.key(Key::Char(c), true);
                        self.injector.key(Key::Char(c), false);
                        self.mods_used |= self.mods_down;
                    }
                }
            }
        }
    }

    /// An event's modifiers as this computer's keys: a Mac's Command and Control trade places on a host that is not a
    /// Mac ([`SWAPS_COMMAND_AND_CONTROL`]).
    fn host_mods(&self, mods: u8) -> u8 {
        if !(self.mac_keyboard && SWAPS_COMMAND_AND_CONTROL) {
            return mods;
        }
        let mut swapped = mods & !(Mods::CTRL | Mods::META);
        if mods & Mods::META != 0 {
            swapped |= Mods::CTRL;
        }
        if mods & Mods::CTRL != 0 {
            swapped |= Mods::META;
        }
        swapped
    }

    /// Presses and releases modifier keys until exactly `wanted` are down. mpv reports modifiers only as part of
    /// another key ("Ctrl+c"), never on their own, so they are held for as long as such a key or button is (and
    /// those the viewer holds by themselves for as long as it does, [`HostControl::release_mods_if_idle`]).
    fn sync_mods(&mut self, wanted: u8) {
        for (bit, _) in Mods::ALL {
            let is = self.mods_down & bit != 0;
            let should = wanted & bit != 0;
            if is != should {
                self.injector.modifier(bit, should);
                if should {
                    self.mods_used &= !bit;
                }
            }
        }
        self.mods_down = wanted & 0x0f;
    }

    /// When no key or button is down any more, only the modifiers the viewer holds by themselves stay down.
    fn release_mods_if_idle(&mut self) {
        if self.held_keys.is_empty() && self.held_buttons.is_empty() {
            self.sync_mods(self.mods_held);
        }
    }

    /// A modifier key by itself (`bit` as this computer's key), pressed or let go of on the viewer's keyboard.
    /// `unused`: the viewer let go of it for its user (its player lost the keyboard).
    fn modifier_key(&mut self, bit: u8, down: bool, unused: bool) {
        if down {
            self.mods_held |= bit;
        } else {
            self.mods_held &= !bit;
        }
        let is_down = self.mods_down & bit != 0;
        if down == is_down {
            return;
        }
        if !down && unused {
            self.mask_lone(bit);
        }
        self.injector.modifier(bit, down);
        if down {
            self.mods_down |= bit;
            self.mods_used &= !bit;
        } else {
            self.mods_down &= !bit;
        }
    }

    /// The viewer's Caps Lock went down or up with `mods` held on its keyboard (as this computer's keys): held here
    /// around it too ([`HOLDS_MODIFIERS_FOR_CAPS_LOCK`]), as for any other key.
    fn caps_lock_press(&mut self, down: bool, mods: u8) {
        if down == self.caps_down {
            return;
        }
        if down && HOLDS_MODIFIERS_FOR_CAPS_LOCK {
            self.sync_mods(mods);
        }
        self.caps_lock_key(down);
        if !down && HOLDS_MODIFIERS_FOR_CAPS_LOCK {
            self.release_mods_if_idle();
        }
    }

    /// This computer's key in Caps Lock's place goes down or up, as the viewer's did: it does what it does here
    /// ([`Injector::caps_lock`]). Nothing keeps the two Caps Locks the same (the viewer only says it was pressed).
    fn caps_lock_key(&mut self, down: bool) {
        if down == self.caps_down {
            return;
        }
        self.caps_down = down;
        self.injector.caps_lock(down);
        if down {
            self.mods_used |= self.mods_down;
        }
    }

    /// Keeps the Windows key or Alt (in `bits`, about to go up) from acting on its own ([`MASKS_LONE_MODIFIERS`]),
    /// unless another key went down with it already (then it does nothing on its own anyway).
    fn mask_lone(&mut self, bits: u8) {
        let lone = bits & self.mods_down & !self.mods_used & (Mods::META | Mods::ALT);
        if MASKS_LONE_MODIFIERS && lone != 0 && self.mods_down & Mods::CTRL == 0 {
            self.injector.modifier(Mods::CTRL, true);
            self.injector.modifier(Mods::CTRL, false);
        }
    }

    /// Lets go of every key, button and modifier this session holds down.
    pub fn release_all(&mut self) {
        for code in std::mem::take(&mut self.held_keys) {
            if let Some(key) = Key::from_code(code) {
                self.injector.key(key, false);
            }
        }
        for code in std::mem::take(&mut self.held_buttons) {
            if let Some(button) = Button::from_code(code) {
                self.injector.button(button, false);
            }
        }
        self.caps_lock_key(false);
        self.mods_held = 0;
        // nobody let go of these: no Start menu for them
        self.mask_lone(self.mods_down);
        self.sync_mods(0);
    }

    fn reply(&mut self, now_us: i64) -> Vec<u8> {
        self.last_reply_us = now_us;
        let msg = HostMessage { state: self.grant_state(), acked_seq: self.applied_seq };
        self.channel.seal(&msg.encode())
    }

    /// Timers. Returns a datagram to send, if one is due. Call every few tens of milliseconds.
    pub fn tick(&mut self, now_us: i64) -> Option<Vec<u8>> {
        let holding = !self.held_keys.is_empty() || !self.held_buttons.is_empty() || self.mods_down != 0 || self.caps_down;
        if holding && now_us - self.last_heard_us > RELEASE_AFTER_US {
            self.release_all();
        }
        if self.announce > 0 && self.wants {
            self.announce -= 1;
            return Some(self.reply(now_us));
        }
        None
    }
}

impl Drop for HostControl {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::NamedKey;
    use crate::viewer::{ControlState, ViewerControl};
    use std::sync::{Arc, Mutex};

    #[derive(Default, Clone)]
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
        fn modifier(&mut self, bit: u8, down: bool) {
            self.0.lock().unwrap().push(format!("mod{bit} {}", if down { "down" } else { "up" }));
        }
        fn key(&mut self, key: Key, down: bool) {
            let name = match key {
                Key::Char(c) => c.to_string(),
                Key::Named(n) => format!("{n:?}"),
            };
            self.0.lock().unwrap().push(format!("{name} {}", if down { "down" } else { "up" }));
        }
        fn caps_lock(&mut self, down: bool) {
            self.0.lock().unwrap().push(format!("CapsLock {}", if down { "down" } else { "up" }));
        }
    }

    const KEY: [u8; 32] = [3; 32];

    fn pair(policy: Grant) -> (ViewerControl, HostControl, Recorder) {
        let rec = Recorder::default();
        (ViewerControl::new(&KEY, true, 0), HostControl::new(&KEY, policy, Box::new(rec.clone())), rec)
    }

    /// Carries what each side has to say to the other, `rounds` times, 10 ms apart.
    fn exchange(viewer: &mut ViewerControl, host: &mut HostControl, now: &mut i64, rounds: usize) {
        for _ in 0..rounds {
            *now += 10_000;
            if let Some(d) = viewer.poll(*now) {
                if let Some(r) = host.on_datagram(&d, *now) {
                    viewer.on_datagram(&r);
                }
            }
            if let Some(r) = host.tick(*now) {
                viewer.on_datagram(&r);
            }
        }
    }

    #[test]
    fn nothing_is_injected_until_the_host_allows_it() {
        let (mut viewer, mut host, rec) = pair(Grant::Ask);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert!(host.requested());
        assert_eq!(viewer.state(now), ControlState::Requested);
        viewer.key_binding("d-", "a");          // dropped on the viewer: not granted
        viewer.pointer(0.5, 0.5, true);
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert!(rec.take().is_empty());

        host.decide(true);
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(viewer.state(now), ControlState::Granted);
        viewer.pointer(0.25, 0.75, true);
        viewer.key_binding("d-", "Ctrl+c");
        viewer.key_binding("u-", "Ctrl+c");
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(rec.take(), ["move 16384,49151", "mod2 down", "c down", "c up", "mod2 up"]);
    }

    #[test]
    fn the_host_counts_what_it_handed_to_the_injector() {
        let (mut viewer, mut host, rec) = pair(Grant::Allow);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(host.input_events(), 0, "a viewer that only listens has sent nothing");
        viewer.pointer(0.25, 0.75, true);
        viewer.key_binding("d-", "a");
        viewer.key_binding("u-", "a");
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(rec.take(), ["move 16384,49151", "a down", "a up"]);
        assert_eq!(host.input_events(), 3);
    }

    #[test]
    fn a_host_that_refuses_or_has_it_off_says_so() {
        let (mut viewer, mut host, rec) = pair(Grant::Off);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(viewer.state(now), ControlState::Denied);
        assert!(!host.requested());

        let (mut viewer, mut host, _) = pair(Grant::Ask);
        exchange(&mut viewer, &mut host, &mut now, 3);
        host.decide(false);
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(viewer.state(now), ControlState::Denied);
        assert!(rec.take().is_empty());
    }

    #[test]
    fn a_viewer_that_has_not_asked_learns_what_the_host_would_do_without_bothering_it() {
        for (policy, expected) in [(Grant::Allow, ControlState::Allowed), (Grant::Ask, ControlState::Offered), (Grant::Off, ControlState::Denied)] {
            let rec = Recorder::default();
            let mut host = HostControl::new(&KEY, policy, Box::new(rec.clone()));
            let mut viewer = ViewerControl::new(&KEY, false, 0);
            assert_eq!(viewer.state(0), ControlState::Off);
            let mut now = 0;
            exchange(&mut viewer, &mut host, &mut now, 3);
            assert_eq!(viewer.state(now), expected, "{policy:?}");
            assert!(!host.requested(), "nobody asked: {policy:?}");
            assert!(!host.granted());
            viewer.pointer(0.5, 0.5, true);
            viewer.key_binding("d-", "a");
            exchange(&mut viewer, &mut host, &mut now, 3);
            assert!(rec.take().is_empty(), "nothing reaches the host before the viewer takes control: {policy:?}");
        }
    }

    #[test]
    fn control_can_be_asked_for_during_the_session_and_given_back() {
        let (_, mut host, rec) = pair(Grant::Ask);
        let mut viewer = ViewerControl::new(&KEY, false, 0);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(viewer.state(now), ControlState::Offered);
        viewer.set_wants(true);
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert!(host.requested());
        assert_eq!(viewer.state(now), ControlState::Requested);
        host.decide(true);
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(viewer.state(now), ControlState::Granted);
        viewer.key_binding("d-", "x");
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(rec.take(), ["x down"]);

        // giving it back lets go of the key, and the host's yes stands for when it is wanted again
        viewer.set_wants(false);
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(rec.take(), ["x up"]);
        assert!(!host.granted());
        assert_eq!(viewer.state(now), ControlState::Allowed);
        viewer.key_binding("d-", "y");
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert!(rec.take().is_empty());
        viewer.set_wants(true);
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert!(host.granted(), "no second question for the same session");
        assert_eq!(viewer.state(now), ControlState::Granted);
    }

    #[test]
    fn lost_datagrams_do_not_lose_or_repeat_keys() {
        let (mut viewer, mut host, rec) = pair(Grant::Allow);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        viewer.key_binding("d-", "a");
        now += 10_000;
        let _lost = viewer.poll(now).unwrap();
        viewer.key_binding("u-", "a");
        viewer.key_binding("d-", "ENTER");
        now += 50_000;
        let d = viewer.poll(now).unwrap();
        // the answer is lost too, so the viewer sends all three again
        let _lost_reply = host.on_datagram(&d, now);
        assert_eq!(rec.take(), ["a down", "a up", "Enter down"]);
        exchange(&mut viewer, &mut host, &mut now, 8);
        assert!(rec.take().is_empty(), "already applied events must not be applied twice");
        viewer.key_binding("u-", "ENTER");
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(rec.take(), ["Enter up"]);
    }

    #[test]
    fn taking_control_back_releases_what_was_held() {
        let (mut viewer, mut host, rec) = pair(Grant::Allow);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        viewer.key_binding("d-", "Shift+MBTN_LEFT");
        viewer.key_binding("d-", "w");
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(rec.take(), ["mod1 down", "Left down", "mod1 up", "w down"]);
        host.decide(false);
        let mut released = rec.take();
        released.sort();
        assert_eq!(released, ["Left up", "w up"]);
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(viewer.state(now), ControlState::Denied);
        viewer.key_binding("d-", "x");
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert!(rec.take().is_empty());
    }

    #[test]
    fn a_viewer_that_goes_silent_lets_go_of_its_keys() {
        let (mut viewer, mut host, rec) = pair(Grant::Allow);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        viewer.key_binding("d-", "Alt+TAB");
        exchange(&mut viewer, &mut host, &mut now, 2);
        assert_eq!(rec.take(), ["mod4 down", "Tab down"]);
        now += 2_000_000;
        host.tick(now);
        assert_eq!(rec.take(), ["Tab up", "mod4 up"]);
        let _ = NamedKey::Tab;
    }

    #[test]
    fn a_macs_command_key_acts_as_ctrl_and_its_control_key_as_the_windows_key() {
        let rec = Recorder::default();
        let mut host = HostControl::new(&KEY, Grant::Allow, Box::new(rec.clone()));
        let mut viewer = ViewerControl::new(&KEY, true, 0).with_mac_keyboard(true);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        // mpv on a Mac: Command is Meta, Control is Ctrl, Option is Alt
        for name in ["Meta+c", "Ctrl+RIGHT", "Alt+Meta+z", "Meta+MBTN_LEFT"] {
            viewer.key_binding("d-", name);
            viewer.key_binding("u-", name);
        }
        exchange(&mut viewer, &mut host, &mut now, 3);
        // Ctrl is 2 and Meta (the Windows key, or Command on a Mac host) 8
        let (command, control) = if cfg!(target_os = "macos") { (8, 2) } else { (2, 8) };
        assert_eq!(
            rec.take(),
            [
                format!("mod{command} down"),
                "c down".into(),
                "c up".into(),
                format!("mod{command} up"),
                format!("mod{control} down"),
                "Right down".into(),
                "Right up".into(),
                format!("mod{control} up"),
                format!("mod{} down", command.min(4)),
                format!("mod{} down", command.max(4)),
                "z down".into(),
                "z up".into(),
                format!("mod{} up", command.min(4)),
                format!("mod{} up", command.max(4)),
                format!("mod{command} down"),
                "Left down".into(),
                "Left up".into(),
                format!("mod{command} up"),
            ]
        );

        // a PC's keyboard is taken as it is
        let (mut pc, mut host, rec) = pair(Grant::Allow);
        exchange(&mut pc, &mut host, &mut now, 3);
        pc.key_binding("d-", "Meta+e");
        pc.key_binding("u-", "Meta+e");
        exchange(&mut pc, &mut host, &mut now, 3);
        assert_eq!(rec.take(), ["mod8 down", "e down", "e up", "mod8 up"]);
    }

    /// A Mac viewer in control, with its keyboard's modifiers seen once (so its readings count) and that over.
    fn mac_pair() -> (ViewerControl, HostControl, Recorder, i64) {
        let rec = Recorder::default();
        let mut host = HostControl::new(&KEY, Grant::Allow, Box::new(rec.clone()));
        let mut viewer = ViewerControl::new(&KEY, true, 0).with_mac_keyboard(true);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert!(viewer.granted());
        assert!(!viewer.modifiers_live(), "nothing seen yet");
        // the player gets the keyboard with Shift held (not one of the three): nothing to say
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
        assert!(!viewer.modifiers_live());
        assert!(rec.take().is_empty());
        (viewer, host, rec, now)
    }

    /// The system's reading of the Mac's modifiers (`None`: another window has the keyboard), then 20 ms of traffic.
    fn keyboard(viewer: &mut ViewerControl, host: &mut HostControl, now: &mut i64, held: Option<u8>) {
        *now += 1_000;
        viewer.modifiers(held, *now);
        exchange(viewer, host, now, 2);
    }

    /// What a Mac's Command and Control are on this host (Ctrl is 2, Meta 8: the Windows key, or Command on a Mac).
    fn command_and_control() -> (u8, u8) {
        if cfg!(target_os = "macos") {
            (8, 2)
        } else {
            (2, 8)
        }
    }

    #[test]
    fn a_macs_command_option_and_control_reach_the_host_by_themselves_and_stay_held() {
        let (mut viewer, mut host, rec, mut now) = mac_pair();
        let (command, control) = command_and_control();
        // Control alone: the Windows key alone (the Start menu); mpv never reports it
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::CTRL));
        assert!(viewer.modifiers_live());
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        assert_eq!(rec.take(), [format!("mod{control} down"), format!("mod{control} up")]);

        // Option held over two Tabs: Alt stays down between them, so Alt+Tab's switcher stays open
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::ALT));
        for _ in 0..2 {
            viewer.key_binding("d-", "Alt+TAB");
            viewer.key_binding("u-", "Alt+TAB");
            exchange(&mut viewer, &mut host, &mut now, 1);
        }
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        assert_eq!(rec.take(), ["mod4 down", "Tab down", "Tab up", "Tab down", "Tab up", "mod4 up"]);

        // Command held over two keys: Ctrl on a PC, down until Command goes up
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::META));
        for name in ["Meta+c", "Meta+v"] {
            viewer.key_binding("d-", name);
            viewer.key_binding("u-", name);
        }
        exchange(&mut viewer, &mut host, &mut now, 2);
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        assert_eq!(
            rec.take(),
            [format!("mod{command} down"), "c down".into(), "c up".into(), "v down".into(), "v up".into(), format!("mod{command} up")]
        );
        assert!(!host.granted() || host.mods_down == 0);
    }

    #[test]
    fn a_key_quicker_than_the_systems_reading_of_its_modifier_is_neither_doubled_nor_late() {
        let (mut viewer, mut host, rec, mut now) = mac_pair();
        let (command, control) = command_and_control();
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::META));
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        rec.take();

        // Control and k at once: mpv's key arrives while the reading does not show Control yet
        viewer.key_binding("d-", "Ctrl+k");
        viewer.key_binding("u-", "Ctrl+k");
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::CTRL));
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        assert_eq!(rec.take(), [format!("mod{control} down"), "k down".into(), "k up".into(), format!("mod{control} up")]);

        // Command let go and v pressed at once: the reading still shows Command when mpv's v arrives
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::META));
        viewer.key_binding("d-", "Meta+c");
        viewer.key_binding("u-", "Meta+c");
        viewer.key_binding("d-", "v");
        viewer.key_binding("u-", "v");
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::META));
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        assert_eq!(
            rec.take(),
            [format!("mod{command} down"), "c down".into(), "c up".into(), format!("mod{command} up"), "v down".into(), "v up".into()],
            "v must not become a paste"
        );
    }

    #[test]
    fn modifiers_the_player_did_not_see_go_down_are_not_the_viewers() {
        let (mut viewer, mut host, rec, mut now) = mac_pair();
        let (_, control) = command_and_control();
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::META));
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        rec.take();

        // the keyboard goes elsewhere and comes back with Control held (a Control+arrow from another Space)
        keyboard(&mut viewer, &mut host, &mut now, None);
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::CTRL));
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        assert!(rec.take().is_empty(), "no Start menu for a key pressed for another window");
        // pressed again in the player: the viewer's
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::CTRL));
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        assert_eq!(rec.take(), [format!("mod{control} down"), format!("mod{control} up")]);
    }

    #[test]
    fn a_modifier_let_go_of_for_the_viewer_does_not_act_on_its_own() {
        let (mut viewer, mut host, rec, mut now) = mac_pair();
        let (_, control) = command_and_control();
        // Control held, then the player loses the keyboard (the user went to another window)
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::CTRL));
        keyboard(&mut viewer, &mut host, &mut now, None);
        if cfg!(target_os = "macos") {
            assert_eq!(rec.take(), ["mod2 down", "mod2 up"], "a Mac's Control does nothing alone");
        } else {
            // a tap of Ctrl while the Windows key is down keeps the Start menu shut
            assert_eq!(rec.take(), [format!("mod{control} down"), "mod2 down".into(), "mod2 up".into(), format!("mod{control} up")]);
        }

        // back in the player, Option used with a key first: nothing to keep shut
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::ALT));
        viewer.key_binding("d-", "Alt+TAB");
        viewer.key_binding("u-", "Alt+TAB");
        exchange(&mut viewer, &mut host, &mut now, 1);
        keyboard(&mut viewer, &mut host, &mut now, None);
        assert_eq!(rec.take(), ["mod4 down", "Tab down", "Tab up", "mod4 up"]);

        // the viewer goes silent while holding Control: let go, without a Start menu either
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        keyboard(&mut viewer, &mut host, &mut now, Some(Mods::CTRL));
        assert_eq!(rec.take(), [format!("mod{control} down")]);
        now += 2_000_000;
        host.tick(now);
        if cfg!(target_os = "macos") {
            assert_eq!(rec.take(), ["mod2 up"]);
        } else {
            assert_eq!(rec.take(), ["mod2 down", "mod2 up", "mod8 up"]);
        }
    }

    #[test]
    fn a_pc_viewers_keys_are_as_they_were() {
        // a viewer that never reports its modifiers (a PC, or a Mac whose system does not say): only with keys
        let (mut viewer, mut host, rec) = pair(Grant::Allow);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        viewer.key_binding("d-", "Alt+TAB");
        viewer.key_binding("u-", "Alt+TAB");
        exchange(&mut viewer, &mut host, &mut now, 2);
        assert_eq!(rec.take(), ["mod4 down", "Tab down", "Tab up", "mod4 up"]);
    }

    /// A viewer in control, a Mac (`mac`) or a PC, whose player has the keyboard with nothing held.
    fn keyboard_pair(mac: bool) -> (ViewerControl, HostControl, Recorder, i64) {
        let rec = Recorder::default();
        let mut host = HostControl::new(&KEY, Grant::Allow, Box::new(rec.clone()));
        let mut viewer = ViewerControl::new(&KEY, true, 0).with_mac_keyboard(mac);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        keyboard(&mut viewer, &mut host, &mut now, Some(0));
        assert!(rec.take().is_empty());
        (viewer, host, rec, now)
    }

    /// The reading shows nothing held any more, three times (63 ms): long enough for a Shift let go of to be sent.
    fn let_go(viewer: &mut ViewerControl, host: &mut HostControl, now: &mut i64) {
        for _ in 0..3 {
            keyboard(viewer, host, now, Some(0));
        }
    }

    #[test]
    fn a_shift_pressed_by_itself_reaches_the_host_as_one_tap() {
        for mac in [false, true] {
            let (mut viewer, mut host, rec, mut now) = keyboard_pair(mac);
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            assert!(rec.take().is_empty(), "mac {mac}: nothing while it is held");
            keyboard(&mut viewer, &mut host, &mut now, Some(0));
            assert!(rec.take().is_empty(), "mac {mac}: a key pressed with it may still be on its way from mpv");
            let_go(&mut viewer, &mut host, &mut now);
            assert_eq!(rec.take(), ["mod1 down", "mod1 up"], "mac {mac}");
            assert_eq!(viewer.shift_taps(), 1);
            assert!(!viewer.modifiers_live(), "mac {mac}: Shift is not one of a Mac's three");

            // twice in a row: the first goes as soon as the second comes
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            keyboard(&mut viewer, &mut host, &mut now, Some(0));
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            assert_eq!(rec.take(), ["mod1 down", "mod1 up"], "mac {mac}");
            let_go(&mut viewer, &mut host, &mut now);
            assert_eq!(rec.take(), ["mod1 down", "mod1 up"], "mac {mac}");

            // a key typed right after it: the tap first (an input method switched, then the letter)
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            keyboard(&mut viewer, &mut host, &mut now, Some(0));
            viewer.key_binding("d-", "h");
            viewer.key_binding("u-", "h");
            exchange(&mut viewer, &mut host, &mut now, 2);
            assert_eq!(rec.take(), ["mod1 down", "mod1 up", "h down", "h up"], "mac {mac}");
            let_go(&mut viewer, &mut host, &mut now);
            assert!(rec.take().is_empty(), "mac {mac}: sent once");
            assert_eq!(viewer.shift_taps(), 4);
        }
    }

    #[test]
    fn a_shift_used_with_something_else_does_not_act_by_itself() {
        for mac in [false, true] {
            let (mut viewer, mut host, rec, mut now) = keyboard_pair(mac);
            // a capital letter
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            viewer.key_binding("d-", "A");
            viewer.key_binding("u-", "A");
            let_go(&mut viewer, &mut host, &mut now);
            assert_eq!(rec.take(), ["A down", "A up"], "mac {mac}");
            // a click and a wheel step with it (selecting, scrolling sideways)
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            viewer.key_binding("d-", "Shift+MBTN_LEFT");
            viewer.key_binding("u-", "Shift+MBTN_LEFT");
            let_go(&mut viewer, &mut host, &mut now);
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            viewer.key_binding("p-", "Shift+WHEEL_UP");
            let_go(&mut viewer, &mut host, &mut now);
            assert_eq!(
                rec.take(),
                ["mod1 down", "Left down", "Left up", "mod1 up", "mod1 down", "wheel 0 120", "mod1 up"],
                "mac {mac}"
            );

            // with another modifier, held first or pressed while Shift is (a PC's Ctrl+Shift, a Mac's Command+Shift)
            let other = if mac { Mods::META } else { Mods::CTRL };
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT | other));
            keyboard(&mut viewer, &mut host, &mut now, Some(other));
            let_go(&mut viewer, &mut host, &mut now);
            keyboard(&mut viewer, &mut host, &mut now, Some(other));
            keyboard(&mut viewer, &mut host, &mut now, Some(other | Mods::SHIFT));
            keyboard(&mut viewer, &mut host, &mut now, Some(other));
            let_go(&mut viewer, &mut host, &mut now);
            let seen = rec.take();
            assert!(!seen.iter().any(|e| e.starts_with("mod1")), "mac {mac}: {seen:?}");

            // already held when the player got the keyboard (a Shift+click into its window)
            keyboard(&mut viewer, &mut host, &mut now, None);
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            let_go(&mut viewer, &mut host, &mut now);
            // still held when the keyboard went to another window
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            keyboard(&mut viewer, &mut host, &mut now, None);
            let_go(&mut viewer, &mut host, &mut now);
            assert!(rec.take().is_empty(), "mac {mac}");
            assert_eq!(viewer.shift_taps(), 0);
        }
    }

    #[test]
    fn a_key_typed_with_shift_counts_whether_mpv_or_the_reading_is_first() {
        for mac in [false, true] {
            let (mut viewer, mut host, rec, mut now) = keyboard_pair(mac);
            // mpv's capital letter arrives before the reading shows Shift down
            viewer.key_binding("d-", "A");
            viewer.key_binding("u-", "A");
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            let_go(&mut viewer, &mut host, &mut now);
            assert_eq!(rec.take(), ["A down", "A up"], "mac {mac}");

            // the reading shows Shift let go before mpv's key arrives
            keyboard(&mut viewer, &mut host, &mut now, Some(Mods::SHIFT));
            keyboard(&mut viewer, &mut host, &mut now, Some(0));
            viewer.key_binding("d-", "Shift+ENTER");
            viewer.key_binding("u-", "Shift+ENTER");
            let_go(&mut viewer, &mut host, &mut now);
            assert_eq!(rec.take(), ["mod1 down", "Enter down", "Enter up", "mod1 up"], "mac {mac}");
            assert_eq!(viewer.shift_taps(), 0);
        }
    }

    /// The system's reading of a Mac's Caps Lock and modifier keys, as the viewer app passes it on: Caps Lock first.
    fn caps(viewer: &mut ViewerControl, host: &mut HostControl, now: &mut i64, on: Option<bool>, held: Option<u8>) {
        *now += 1_000;
        viewer.caps_lock(on, held.is_some_and(|held| held & Mods::SHIFT != 0));
        viewer.modifiers(held, *now);
        exchange(viewer, host, now, 2);
    }

    /// What the host does for one press of Caps Lock with `held` (as its keys) already down: Windows holds them around
    /// it, and lets go of those it pressed for it.
    fn caps_press_with(held: u8, pressed: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        if HOLDS_MODIFIERS_FOR_CAPS_LOCK {
            out.extend(pressed.iter().map(|bit| format!("mod{bit} down")));
        }
        out.extend(["CapsLock down".to_string(), "CapsLock up".to_string()]);
        if HOLDS_MODIFIERS_FOR_CAPS_LOCK {
            out.extend(pressed.iter().filter(|bit| held & **bit == 0).map(|bit| format!("mod{bit} up")));
        }
        out
    }

    #[test]
    fn a_macs_caps_lock_reaches_the_host_as_a_press_each_time_it_switches() {
        let (mut viewer, mut host, rec, mut now) = keyboard_pair(true);
        // what the player finds when it gets the keyboard is no press
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(0));
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(0));
        assert!(rec.take().is_empty());
        // each switch, off or on, is one press on the host, whatever the host's own Caps Lock says
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(0));
        assert_eq!(rec.take(), ["CapsLock down", "CapsLock up"]);
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(0));
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(0));
        assert_eq!(rec.take(), ["CapsLock down", "CapsLock up"]);
        assert_eq!(viewer.caps_presses(), 2);
        // letters still go as mpv reports them: the host's Caps Lock does to them what it does there
        viewer.key_binding("d-", "a");
        viewer.key_binding("u-", "a");
        exchange(&mut viewer, &mut host, &mut now, 2);
        assert_eq!(rec.take(), ["a down", "a up"]);

        // switched while another window had the keyboard, or while control was given back: no press here
        caps(&mut viewer, &mut host, &mut now, None, None);
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(0));
        viewer.set_wants(false);
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(0));
        viewer.set_wants(true);
        exchange(&mut viewer, &mut host, &mut now, 3);
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(0));
        assert!(rec.take().is_empty());
        assert_eq!(viewer.caps_presses(), 2);

        // with Command held: the press comes with it (Ctrl on a host that is not a Mac)
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(Mods::META));
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(Mods::META));
        let_go(&mut viewer, &mut host, &mut now);
        let (command, _) = command_and_control();
        assert_eq!(
            rec.take(),
            [format!("mod{command} down"), "CapsLock down".into(), "CapsLock up".into(), format!("mod{command} up")]
        );
    }

    #[test]
    fn a_pcs_caps_lock_stays_on_the_pc() {
        let (mut viewer, mut host, rec, mut now) = keyboard_pair(false);
        for on in [false, true, false, true] {
            caps(&mut viewer, &mut host, &mut now, Some(on), Some(0));
        }
        assert!(rec.take().is_empty());
        assert_eq!(viewer.caps_presses(), 0);
    }

    #[test]
    fn caps_lock_pressed_with_shift_is_no_lone_shift_and_a_lone_shift_before_it_goes_first() {
        let (mut viewer, mut host, rec, mut now) = keyboard_pair(true);
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(0));
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(Mods::SHIFT));
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(Mods::SHIFT));
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(0));
        let_go(&mut viewer, &mut host, &mut now);
        // Shift is held around the press (Japanese input with an English keyboard: 英数), and is no Shift by itself
        assert_eq!(rec.take(), caps_press_with(0, &[Mods::SHIFT]));
        assert_eq!(viewer.shift_taps(), 0);

        // Shift seen down for the first time in the same reading as the switch: still no Shift by itself; then a press
        // without it
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(Mods::SHIFT));
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(0));
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(0));
        let_go(&mut viewer, &mut host, &mut now);
        let mut both = caps_press_with(0, &[Mods::SHIFT]);
        both.extend(caps_press_with(0, &[]));
        assert_eq!(rec.take(), both);
        assert_eq!(viewer.shift_taps(), 0);

        // Shift tapped by itself, then Caps Lock before the tap went out
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(Mods::SHIFT));
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(0));
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(0));
        let_go(&mut viewer, &mut host, &mut now);
        assert_eq!(rec.take(), ["mod1 down", "mod1 up", "CapsLock down", "CapsLock up"]);
        assert_eq!(viewer.shift_taps(), 1);
    }

    #[test]
    fn caps_lock_with_shift_and_command_held_goes_with_both_and_command_stays_held() {
        let (mut viewer, mut host, rec, mut now) = keyboard_pair(true);
        let (command, _) = command_and_control();
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(0));
        caps(&mut viewer, &mut host, &mut now, Some(false), Some(Mods::META));
        assert_eq!(rec.take(), [format!("mod{command} down")]);
        // Command+Shift+Caps Lock (Japanese input with an English keyboard: Ctrl+Shift+Caps Lock, カナ): Shift goes
        // down and up around the press, Command stays held for as long as it is held on the Mac
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(Mods::META | Mods::SHIFT));
        caps(&mut viewer, &mut host, &mut now, Some(true), Some(Mods::META));
        assert_eq!(rec.take(), caps_press_with(command, &[Mods::SHIFT]));
        let_go(&mut viewer, &mut host, &mut now);
        assert_eq!(rec.take(), [format!("mod{command} up")]);
        assert_eq!(viewer.shift_taps(), 0);
    }

    #[test]
    fn a_caps_lock_left_down_is_let_go_of_with_everything_else() {
        use crate::wire::Event;
        let rec = Recorder::default();
        let mut host = HostControl::new(&KEY, Grant::Allow, Box::new(rec.clone()));
        let mut channel = Channel::viewer(&KEY);
        let down = Event { kind: EventKind::KeyDown, mods: 0, code: CAPS_LOCK_CODE, arg: 0 };
        let msg = |first_seq: u32| ViewerMessage {
            wants_control: true,
            mac_keyboard: true,
            pointer_x: 0,
            pointer_y: 0,
            pointer_inside: false,
            first_seq,
            events: vec![down],
        };
        host.on_datagram(&channel.seal(&msg(1).encode()), 10_000);
        // a second down without an up in between presses nothing more
        host.on_datagram(&channel.seal(&msg(2).encode()), 20_000);
        assert_eq!(rec.take(), ["CapsLock down"]);
        host.decide(false);
        assert_eq!(rec.take(), ["CapsLock up"]);
    }

    #[test]
    fn repeats_wheel_and_text_reach_the_host() {
        let (mut viewer, mut host, rec) = pair(Grant::Allow);
        let mut now = 0;
        exchange(&mut viewer, &mut host, &mut now, 3);
        viewer.key_binding("d-", "BS");
        viewer.key_binding("r-", "BS");
        viewer.key_binding("u-", "BS");
        viewer.key_binding("p-", "WHEEL_DOWN");
        viewer.key_binding("d-", "中");
        viewer.key_binding("u-", "中");
        viewer.key_binding("d-", "VOLUME_UP");      // not forwarded
        exchange(&mut viewer, &mut host, &mut now, 3);
        assert_eq!(rec.take(), ["Backspace down", "Backspace down", "Backspace up", "wheel 0 -120", "中 down", "中 up"]);
    }

    #[derive(Clone, Default)]
    struct Activations(Arc<Mutex<Vec<bool>>>);

    impl Activations {
        fn seen(&self) -> Vec<bool> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Injector for Activations {
        fn pointer(&mut self, _x: u16, _y: u16) {}
        fn button(&mut self, _button: Button, _down: bool) {}
        fn wheel(&mut self, _axis: u8, _delta: i16) {}
        fn modifier(&mut self, _bit: u8, _down: bool) {}
        fn key(&mut self, _key: Key, _down: bool) {}
        fn activate(&mut self, on: bool) {
            self.0.lock().unwrap().push(on);
        }
    }

    #[test]
    fn the_injector_hears_when_control_starts_and_stops() {
        for policy in [Grant::Ask, Grant::Allow] {
            let activations = Activations::default();
            let mut host = HostControl::new(&KEY, policy, Box::new(activations.clone()));
            let mut viewer = ViewerControl::new(&KEY, false, 0);
            let mut now = 0;
            exchange(&mut viewer, &mut host, &mut now, 3);
            assert!(activations.seen().is_empty(), "{policy:?}: nobody asked");
            viewer.set_wants(true);
            exchange(&mut viewer, &mut host, &mut now, 3);
            if policy == Grant::Ask {
                assert!(activations.seen().is_empty(), "waiting for the user's answer");
                host.decide(true);
            }
            assert_eq!(activations.seen(), [true], "{policy:?}");
            exchange(&mut viewer, &mut host, &mut now, 3);
            assert_eq!(activations.seen(), [true], "said once, not with every datagram");
            viewer.set_wants(false);
            exchange(&mut viewer, &mut host, &mut now, 3);
            assert_eq!(activations.seen(), [true, false], "{policy:?}: given back");
            viewer.set_wants(true);
            exchange(&mut viewer, &mut host, &mut now, 3);
            host.decide(false);
            assert_eq!(activations.seen(), [true, false, true, false], "{policy:?}: taken back");
        }
    }

    #[test]
    fn strangers_and_old_hosts_are_handled() {
        let rec = Recorder::default();
        let mut host = HostControl::new(&KEY, Grant::Allow, Box::new(rec.clone()));
        let mut stranger = ViewerControl::new(&[9; 32], true, 0);
        let d = stranger.poll(1_000_000).unwrap();
        assert!(host.on_datagram(&d, 1_000_000).is_none());
        assert!(!host.granted());

        // a host that never answers (0.2.4): after a while the viewer stops waiting
        let mut viewer = ViewerControl::new(&KEY, true, 0);
        assert_eq!(viewer.state(1_000_000), ControlState::Requested);
        assert_eq!(viewer.state(6_000_000), ControlState::Unsupported);
        viewer.key_binding("d-", "a");
        assert!(rec.take().is_empty());
    }
}
