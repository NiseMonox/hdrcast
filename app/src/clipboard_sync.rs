//! The clipboard shared while a viewer controls the host (docs/design.md §9.3): what is copied on either computer can
//! be pasted on the other. One [`ClipboardSync`] per app watches this computer's clipboard on a thread of its own and
//! puts on it what arrives; each session's [`ClipLink`] (on the host one per viewer, on the viewer one) carries clips
//! over the side channel (`hdrcast_control::clipboard`).
//!
//! What is read, and when: while a viewer controls, the clipboard's change counter is looked at a few times a second,
//! and what the clipboard holds is read only when the counter moved and a side may have it. On the host that is the
//! viewer in control, with what was copied there before control began staying there; on the viewer it is the host,
//! and only while the player has the keyboard, so that what the user copies in other programs leaves only when they
//! go back to the player (macOS also asks the user before an app reads what another app copied).

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use hdrcast_control::clipboard::{Clip, ClipPeer, Sent};

use crate::clipboard;

type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// How often the change counter is looked at while a viewer controls.
const CHECK_EVERY: Duration = if cfg!(test) { Duration::from_millis(5) } else { Duration::from_millis(150) };

/// A clipboard: this computer's ([`SystemBoard`]), or a test's.
pub trait Board: Send + Sync {
    /// Moves whenever anything is copied; looking at it reads nothing.
    fn change_count(&self) -> Option<u64>;
    fn read(&self) -> Result<Option<Clip>, String>;
    fn write(&self, clip: &Clip) -> Result<(), String>;
}

pub struct SystemBoard;

impl Board for SystemBoard {
    fn change_count(&self) -> Option<u64> {
        clipboard::change_count()
    }
    fn read(&self) -> Result<Option<Clip>, String> {
        clipboard::read_clip()
    }
    fn write(&self, clip: &Clip) -> Result<(), String> {
        clipboard::write_clip(clip)
    }
}
/// Nothing heard from the other side for this long after control began: it does not share its clipboard.
const SILENT_AFTER_US: i64 = 5_000_000;

/// What this computer's clipboard holds, as last read here or put there from the other side.
pub struct Local {
    /// Counts up with every new content.
    pub version: u64,
    pub clip: Arc<Clip>,
    fingerprint: u64,
    /// The link it came from (None: copied on this computer).
    pub origin: Option<u64>,
    /// The clipboard's change counter when it was read or put there.
    pub counter: Option<u64>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Use {
    /// A viewer controls the host over this link.
    active: bool,
    /// This computer's clipboard may be read for it.
    may_read: bool,
}

struct State {
    enabled: bool,
    uses: HashMap<u64, Use>,
    next_link: u64,
    latest: Option<Arc<Local>>,
    version: u64,
    /// The change counter at the last look (None: not looked at since a link became active).
    counter: Option<u64>,
    /// A clip from the other side, waiting to be put on the clipboard (the newest wins), and the link it came over.
    write: Option<(Arc<Clip>, u64)>,
    stopped: bool,
}

pub struct ClipboardSync {
    board: Arc<dyn Board>,
    state: Mutex<State>,
    wake: Condvar,
    log: LogFn,
}

impl ClipboardSync {
    /// `enabled` is the setting (Settings > General); the thread only works while a viewer controls.
    pub fn start(enabled: bool, log: LogFn) -> Arc<Self> {
        Self::start_with(Arc::new(SystemBoard), enabled, log)
    }

    fn start_with(board: Arc<dyn Board>, enabled: bool, log: LogFn) -> Arc<Self> {
        let sync = Arc::new(Self {
            board,
            state: Mutex::new(State {
                enabled,
                uses: HashMap::new(),
                next_link: 1,
                latest: None,
                version: 0,
                counter: None,
                write: None,
                stopped: false,
            }),
            wake: Condvar::new(),
            log,
        });
        let me = sync.clone();
        thread::Builder::new().name("clipboard".into()).spawn(move || me.run()).ok();
        sync
    }

    pub fn enabled(&self) -> bool {
        self.state.lock().unwrap().enabled
    }

    pub fn set_enabled(&self, on: bool) {
        let mut state = self.state.lock().unwrap();
        if state.enabled != on {
            state.enabled = on;
            if !on {
                state.write = None;
            }
            self.wake.notify_all();
        }
    }

    /// A number for a new link, which says where a clip came from.
    pub fn new_link(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.next_link += 1;
        state.next_link
    }

    fn set_use(&self, link: u64, active: bool, may_read: bool) {
        let mut state = self.state.lock().unwrap();
        let next = Use { active, may_read };
        let before = state.uses.insert(link, next).unwrap_or_default();
        if before != next {
            if active && !state.uses.iter().any(|(id, u)| *id != link && u.active) && !before.active {
                // nobody looked for a while: what was read then may not be there any more
                state.counter = None;
            }
            self.wake.notify_all();
        }
    }

    fn leave(&self, link: u64) {
        self.state.lock().unwrap().uses.remove(&link);
    }

    /// What the clipboard holds now, if that is known (it was read since it last changed).
    fn current(&self) -> Option<Arc<Local>> {
        let state = self.state.lock().unwrap();
        state.latest.clone().filter(|local| local.counter.is_some() && local.counter == state.counter)
    }

    /// A clip that came over `link`, for this computer's clipboard.
    fn received(&self, link: u64, clip: Clip) {
        let mut state = self.state.lock().unwrap();
        if state.enabled {
            state.write = Some((Arc::new(clip), link));
            self.wake.notify_all();
        }
    }

    /// Ends the thread (the app's lives as long as the app; a test's ends with the test).
    #[cfg(test)]
    fn stop(&self) {
        self.state.lock().unwrap().stopped = true;
        self.wake.notify_all();
    }

    fn run(self: Arc<Self>) {
        // the counter of what was last read or put on the clipboard here
        let mut read_at: Option<u64> = None;
        loop {
            let (write, watch, may_read) = {
                let mut state = self.state.lock().unwrap();
                loop {
                    if state.stopped {
                        return;
                    }
                    let watch = state.enabled && state.uses.values().any(|u| u.active);
                    if state.write.is_some() || watch {
                        break;
                    }
                    state = self.wake.wait(state).unwrap();
                }
                let watch = state.enabled && state.uses.values().any(|u| u.active);
                let may_read = state.uses.values().any(|u| u.active && u.may_read);
                (state.write.take(), watch, may_read)
            };
            if let Some((clip, link)) = write {
                match self.board.write(&clip) {
                    Ok(()) => {
                        read_at = self.board.change_count();
                        self.state.lock().unwrap().counter = read_at;
                        self.publish(clip, Some(link), read_at);
                    }
                    Err(e) => (self.log)(&format!("[clipboard] could not put {} on this computer's clipboard: {e}", clip.describe())),
                }
            }
            if watch {
                let counter = self.board.change_count();
                self.state.lock().unwrap().counter = counter;
                if counter.is_some() && counter != read_at && may_read {
                    read_at = counter;
                    match self.board.read() {
                        Ok(Some(clip)) => self.publish(Arc::new(clip), None, counter),
                        // files, or nothing: the other side keeps what it has
                        Ok(None) => {}
                        Err(e) => (self.log)(&format!("[clipboard] what was copied on this computer is not shared: {e}")),
                    }
                }
            }
            let state = self.state.lock().unwrap();
            if state.stopped {
                return;
            }
            if state.write.is_none() {
                drop(self.wake.wait_timeout(state, CHECK_EVERY).unwrap());
            }
        }
    }

    /// The clipboard holds `clip` now (as of `counter`). The same content again keeps its version: it is not sent again.
    fn publish(&self, clip: Arc<Clip>, origin: Option<u64>, counter: Option<u64>) {
        let fingerprint = clip.fingerprint();
        let mut state = self.state.lock().unwrap();
        let local = match state.latest.as_deref() {
            Some(same) if same.fingerprint == fingerprint => {
                Local { version: same.version, clip: same.clip.clone(), fingerprint, origin: same.origin, counter }
            }
            _ => {
                state.version += 1;
                Local { version: state.version, clip, fingerprint, origin, counter }
            }
        };
        state.latest = Some(Arc::new(local));
    }
}

/// One session's share of the clipboard: on the host one per viewer, on the viewer the one to the host.
pub struct ClipLink {
    sync: Arc<ClipboardSync>,
    link: u64,
    peer: ClipPeer,
    /// The other side, for the log.
    name: String,
    host: bool,
    active: bool,
    may_read: bool,
    /// On the host: the change counter when control began (what was copied before stays here).
    since: Option<u64>,
    sent_version: u64,
    active_since_us: i64,
    /// Whether the log has said how the other side is about the clipboard, since control began.
    said_remote: bool,
}

impl ClipLink {
    /// The host's link to the viewer `name`, sealed with that session's control key.
    pub fn host(sync: &Arc<ClipboardSync>, key: &[u8; 32], name: &str) -> Self {
        Self::new(sync, sync.new_link(), ClipPeer::host(key), name, true)
    }

    /// The viewer's link to the host. `link` stays the same from one session to the next (a reconnect), so that what
    /// came from the host is not sent back to it.
    pub fn viewer(sync: &Arc<ClipboardSync>, link: u64, key: &[u8; 32]) -> Self {
        Self::new(sync, link, ClipPeer::viewer(key), "the host", false)
    }

    fn new(sync: &Arc<ClipboardSync>, link: u64, peer: ClipPeer, name: &str, host: bool) -> Self {
        Self {
            sync: sync.clone(),
            link,
            peer,
            name: name.to_string(),
            host,
            active: false,
            may_read: false,
            since: None,
            sent_version: 0,
            active_since_us: 0,
            said_remote: false,
        }
    }

    /// The datagrams to send now. `active`: the viewer controls the host; `may_read`: this computer's clipboard may be
    /// sent (always on the host; on the viewer while the player has the keyboard). Call every few milliseconds.
    pub fn poll(&mut self, active: bool, may_read: bool, now_us: i64, notes: &mut Vec<String>) -> Vec<Vec<u8>> {
        if active != self.active || may_read != self.may_read {
            if active && !self.active {
                self.since = if self.host { self.sync.board.change_count() } else { None };
                self.sent_version = 0;
                self.active_since_us = now_us;
                self.said_remote = false;
            }
            if !active && self.active {
                self.peer.reset();
            }
            self.active = active;
            self.may_read = may_read;
            self.sync.set_use(self.link, active, may_read);
        }
        if !active {
            return Vec::new();
        }
        self.peer.set_enabled(self.sync.enabled());
        if !self.said_remote {
            let note = match self.peer.remote() {
                Some(true) => Some(format!("[clipboard] shared with {}", self.name)),
                Some(false) => Some(format!("[clipboard] not shared: {} has it switched off", self.name)),
                None if now_us - self.active_since_us > SILENT_AFTER_US => {
                    Some(format!("[clipboard] not shared: {} runs a version without it", self.name))
                }
                None => None,
            };
            if let Some(note) = note {
                self.said_remote = true;
                if self.sync.enabled() {
                    notes.push(note);
                }
            }
        }
        if self.peer.ready() && may_read {
            if let Some(local) = self.sync.current().filter(|local| local.version > self.sent_version) {
                self.sent_version = local.version;
                // not back where it came from, and on the host nothing copied before control began
                let fresh = local.origin != Some(self.link) && self.since.is_none_or(|since| local.counter != Some(since));
                if fresh && self.peer.send(local.clip.clone(), now_us) {
                    notes.push(format!("[clipboard] {} to {}", local.clip.describe(), self.name));
                }
            }
        }
        let datagrams = self.peer.poll(now_us);
        if let Some(Sent::GaveUp { bytes }) = self.peer.take_sent() {
            notes.push(format!("[clipboard] {} stopped taking a clip of {bytes} bytes: given up", self.name));
        }
        datagrams
    }

    /// A clipboard datagram from the other side.
    pub fn on_datagram(&mut self, datagram: &[u8], now_us: i64, notes: &mut Vec<String>) {
        if !self.active {
            return;
        }
        if let Some(clip) = self.peer.on_datagram(datagram, now_us) {
            notes.push(format!("[clipboard] {} from {}", clip.describe(), self.name));
            self.sync.received(self.link, clip);
        }
    }
}

impl Drop for ClipLink {
    fn drop(&mut self) {
        self.sync.leave(self.link);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const KEY: [u8; 32] = [4; 32];

    /// A clipboard of a test's own: the real one is the user's.
    #[derive(Default)]
    struct FakeBoard {
        holds: Mutex<(u64, Option<Clip>)>,
        reads: AtomicUsize,
    }

    impl FakeBoard {
        fn copy(&self, text: &str) {
            let mut holds = self.holds.lock().unwrap();
            holds.0 += 1;
            holds.1 = Some(Clip::Text(text.to_string()));
        }

        fn text(&self) -> Option<String> {
            match &self.holds.lock().unwrap().1 {
                Some(Clip::Text(text)) => Some(text.clone()),
                _ => None,
            }
        }

        fn changes(&self) -> u64 {
            self.holds.lock().unwrap().0
        }
    }

    impl Board for FakeBoard {
        fn change_count(&self) -> Option<u64> {
            Some(self.changes())
        }
        fn read(&self) -> Result<Option<Clip>, String> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(self.holds.lock().unwrap().1.clone())
        }
        fn write(&self, clip: &Clip) -> Result<(), String> {
            let mut holds = self.holds.lock().unwrap();
            holds.0 += 1;
            holds.1 = Some(clip.clone());
            Ok(())
        }
    }

    /// A host and a viewer, each with its clipboard and its sync, their links passing datagrams to each other.
    struct Pair {
        host_board: Arc<FakeBoard>,
        viewer_board: Arc<FakeBoard>,
        host_sync: Arc<ClipboardSync>,
        viewer_sync: Arc<ClipboardSync>,
        host: ClipLink,
        viewer: ClipLink,
        /// The viewer controls the host, and the player has the keyboard.
        control: bool,
        focused: bool,
        notes: Vec<String>,
        now: i64,
    }

    impl Pair {
        fn new() -> Pair {
            let (host_board, viewer_board) = (Arc::new(FakeBoard::default()), Arc::new(FakeBoard::default()));
            let log: LogFn = Arc::new(|_: &str| {});
            let host_sync = ClipboardSync::start_with(host_board.clone(), true, log.clone());
            let viewer_sync = ClipboardSync::start_with(viewer_board.clone(), true, log);
            let host = ClipLink::host(&host_sync, &KEY, "Mac");
            let viewer = ClipLink::viewer(&viewer_sync, viewer_sync.new_link(), &KEY);
            Pair { host_board, viewer_board, host_sync, viewer_sync, host, viewer, control: true, focused: true, notes: Vec::new(), now: 0 }
        }

        /// Runs both sides until `done` (true) or for two seconds (false).
        fn run_until(&mut self, done: impl Fn(&Pair) -> bool) -> bool {
            self.run(1_000, done)
        }

        /// Runs both sides for a while, long enough for anything that would happen (the clipboards are looked at
        /// every 5 ms in tests).
        fn settle(&mut self) {
            self.run(150, |_| false);
        }

        fn run(&mut self, rounds: usize, done: impl Fn(&Pair) -> bool) -> bool {
            for _ in 0..rounds {
                self.now += 2_000;
                for d in self.host.poll(self.control, true, self.now, &mut self.notes) {
                    self.viewer.on_datagram(&d, self.now, &mut self.notes);
                }
                for d in self.viewer.poll(self.control, self.focused, self.now, &mut self.notes) {
                    self.host.on_datagram(&d, self.now, &mut self.notes);
                }
                if done(self) {
                    return true;
                }
                thread::sleep(Duration::from_millis(2));
            }
            false
        }

        fn sent(&self, what: &str) -> usize {
            self.notes.iter().filter(|n| n.contains(what)).count()
        }
    }

    impl Drop for Pair {
        fn drop(&mut self) {
            self.host_sync.stop();
            self.viewer_sync.stop();
        }
    }

    #[test]
    fn what_is_copied_on_either_side_can_be_pasted_on_the_other() {
        let mut pair = Pair::new();
        pair.host_board.copy("copied on the host before");
        pair.viewer_board.copy("a link copied on the Mac");
        // the viewer goes into the player: what it copied goes to the host, but not the other way
        assert!(pair.run_until(|p| p.host_board.text().as_deref() == Some("a link copied on the Mac")));
        assert!(pair.notes.iter().any(|n| n == "[clipboard] shared with the host"), "{:?}", pair.notes);
        pair.settle();
        assert_eq!(pair.viewer_board.text().as_deref(), Some("a link copied on the Mac"), "the host's older clip stays");
        // copied on the host while controlling: the viewer has it, and nothing goes back and forth after that
        pair.host_board.copy("copied on the host");
        assert!(pair.run_until(|p| p.viewer_board.text().as_deref() == Some("copied on the host")));
        let changes = (pair.host_board.changes(), pair.viewer_board.changes());
        pair.settle();
        assert_eq!((pair.host_board.changes(), pair.viewer_board.changes()), changes, "no echo");
        assert_eq!((pair.sent("text (24 bytes) to the host"), pair.sent("text (18 bytes) to Mac")), (1, 1), "{:?}", pair.notes);
    }

    #[test]
    fn the_viewer_reads_its_clipboard_only_while_the_player_has_the_keyboard() {
        let mut pair = Pair::new();
        pair.focused = false;
        pair.viewer_board.copy("copied in another program");
        pair.settle();
        assert_eq!(pair.host_board.text(), None);
        assert_eq!(pair.viewer_board.reads.load(Ordering::SeqCst), 0, "not even read");
        // back in the player
        pair.focused = true;
        assert!(pair.run_until(|p| p.host_board.text().as_deref() == Some("copied in another program")));
        assert_eq!(pair.viewer_board.reads.load(Ordering::SeqCst), 1);
        // what the host sends is put on the viewer's clipboard whether or not the player has the keyboard
        pair.focused = false;
        pair.host_board.copy("for the Mac");
        assert!(pair.run_until(|p| p.viewer_board.text().as_deref() == Some("for the Mac")));
    }

    #[test]
    fn nothing_moves_without_control_or_with_the_setting_off() {
        let mut pair = Pair::new();
        pair.control = false;
        pair.viewer_board.copy("from the Mac");
        pair.host_board.copy("from the host");
        pair.settle();
        assert_eq!((pair.host_board.text().as_deref(), pair.viewer_board.text().as_deref()), (Some("from the host"), Some("from the Mac")));
        assert_eq!(pair.viewer_board.reads.load(Ordering::SeqCst) + pair.host_board.reads.load(Ordering::SeqCst), 0);

        // control, with the host's setting off
        pair.host_sync.set_enabled(false);
        pair.control = true;
        pair.settle();
        assert_eq!(pair.host_board.text().as_deref(), Some("from the host"));
        assert!(pair.notes.iter().any(|n| n == "[clipboard] not shared: the host has it switched off"), "{:?}", pair.notes);
        assert_eq!(pair.host_board.reads.load(Ordering::SeqCst), 0);

        // switched on: the Mac's clipboard goes over (it is in the player), the host's from before stays
        pair.host_sync.set_enabled(true);
        assert!(pair.run_until(|p| p.host_board.text().as_deref() == Some("from the Mac")));
    }
}
