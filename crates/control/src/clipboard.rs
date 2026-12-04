//! The clipboard while a viewer controls the host: what is copied on one side can be pasted on the other.
//!
//! Each side's app watches its own clipboard (docs/design.md §9.3); this is what carries a clip across: text (UTF-8)
//! or a picture (PNG), up to [`MAX_CLIP_BYTES`], cut into chunks that are resent until the other side has them all.
//! It goes over the side channel with remote control's key, but with kinds of its own (`'C'` host to viewer, `'c'`
//! viewer to host), which versions before 0.3.12 drop unopened; and as a side sends nothing but hellos until it has
//! heard one, such a version is never sent a clip. Only the newest clip matters: a newer one replaces one still on
//! its way.
//!
//! Plaintext, sealed by [`Channel`] with a replay window (a clip's chunks may overtake each other):
//!
//! ```text
//! hello  1 | 1 | flags u8 (bit 0: this side syncs its clipboard)
//! chunk  1 | 2 | serial u32 | format u8 (1 text, 2 PNG) | total length u32 | index u32 | CHUNK bytes (the last fewer)
//! ack    1 | 3 | serial u32 | chunks before which all are here u32 | the 64 after that one, bit k = it + 1 + k u64
//! ```

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use crate::wire::Channel;

/// The kind (first byte) of what the host sends, and of what the viewer sends.
pub const FROM_HOST: u8 = b'C';
pub const FROM_VIEWER: u8 = b'c';
const VERSION: u8 = 1;
const HELLO: u8 = 1;
const CHUNK_MESSAGE: u8 = 2;
const ACK: u8 = 3;
const FORMAT_TEXT: u8 = 1;
const FORMAT_PNG: u8 = 2;
const CHUNK_HEADER: usize = 15;
/// The largest clip that is carried.
pub const MAX_CLIP_BYTES: usize = 16 << 20;
/// Bytes of a clip per datagram: the side channel takes 1200, of which the seal takes 25 and the chunk's header 15.
pub const CHUNK: usize = 1152;
/// Chunks sent and not acknowledged yet, at most.
const WINDOW: u32 = 32;
/// At most one chunk this often (2000 a second, 2.3 MB/s: a large picture does not crowd out the stream).
const PACE_US: i64 = 500;
/// A hello this often, so that each side knows the other syncs (and whether it is switched on).
const HELLO_US: i64 = 1_000_000;
/// No chunk acknowledged for this long: the clip is given up.
const GIVE_UP_US: i64 = 10_000_000;
const RTO_START_US: i64 = 250_000;
const RTO_MIN_US: i64 = 40_000;
const RTO_MAX_US: i64 = 1_000_000;

pub fn is_clipboard_datagram(datagram: &[u8]) -> bool {
    matches!(datagram.first(), Some(&FROM_HOST | &FROM_VIEWER))
}

/// What the clipboard holds, as it is carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clip {
    Text(String),
    /// A picture, as a PNG file.
    Png(Vec<u8>),
}

impl Clip {
    pub fn bytes(&self) -> &[u8] {
        match self {
            Clip::Text(text) => text.as_bytes(),
            Clip::Png(png) => png,
        }
    }

    fn format(&self) -> u8 {
        match self {
            Clip::Text(_) => FORMAT_TEXT,
            Clip::Png(_) => FORMAT_PNG,
        }
    }

    /// Tells two clips apart (within this run of the program).
    pub fn fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.format().hash(&mut hasher);
        self.bytes().hash(&mut hasher);
        hasher.finish()
    }

    /// "text (12 bytes)", "a picture (1.3 MB)": for the log, which never shows what was copied.
    pub fn describe(&self) -> String {
        let n = self.bytes().len();
        let size = if n < 10_000 { format!("{n} bytes") } else { format!("{:.1} MB", n as f64 / 1e6) };
        match self {
            Clip::Text(_) => format!("text ({size})"),
            Clip::Png(_) => format!("a picture ({size})"),
        }
    }
}

/// What became of a clip that went out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sent {
    /// All of it arrived, after this long.
    Arrived { bytes: usize, took_us: i64 },
    /// The other side stopped acknowledging it.
    GaveUp { bytes: usize },
}

struct Outgoing {
    serial: u32,
    clip: Arc<Clip>,
    chunks: u32,
    /// First chunk not acknowledged.
    base: u32,
    acked: Vec<bool>,
    acked_count: u32,
    /// When each chunk last went out (0 = not yet), and whether it went more than once (its round trip says nothing).
    sent_at: Vec<i64>,
    resent: Vec<bool>,
    started_us: i64,
    progress_us: i64,
}

struct Incoming {
    serial: u32,
    format: u8,
    data: Vec<u8>,
    have: Vec<bool>,
    count: u32,
    /// First chunk not here yet.
    next: u32,
}

/// One side's end of the clipboard for one session: the host has one per viewer in control, the viewer one.
pub struct ClipPeer {
    channel: Channel,
    enabled: bool,
    /// The other side's hello: whether it syncs (None until one is heard).
    remote: Option<bool>,
    next_hello_us: i64,
    out: Option<Outgoing>,
    next_serial: u32,
    credit_us: i64,
    credit_at_us: Option<i64>,
    srtt_us: Option<i64>,
    rto_us: i64,
    sent: Option<Sent>,
    incoming: Option<Incoming>,
    /// Serials up to this one are done with (arrived, or given up by a reset).
    floor: u32,
    /// The last clip that arrived whole, with its number of chunks: a chunk of it again is answered as complete.
    done: Option<(u32, u32)>,
    /// A serial to acknowledge at the next [`ClipPeer::poll`].
    ack_due: Option<u32>,
}

fn chunks_of(total: usize) -> u32 {
    total.div_ceil(CHUNK) as u32
}

impl ClipPeer {
    /// `key` is the session's control key (`GroupKeys::sub("ctl/" + sid)`).
    pub fn host(key: &[u8; 32]) -> Self {
        Self::new(Channel::clipboard_host(key))
    }

    pub fn viewer(key: &[u8; 32]) -> Self {
        Self::new(Channel::clipboard_viewer(key))
    }

    fn new(channel: Channel) -> Self {
        Self {
            channel,
            enabled: true,
            remote: None,
            next_hello_us: i64::MIN,
            out: None,
            next_serial: 1,
            credit_us: 0,
            credit_at_us: None,
            srtt_us: None,
            rto_us: RTO_START_US,
            sent: None,
            incoming: None,
            floor: 0,
            done: None,
            ack_due: None,
        }
    }

    /// This side syncs its clipboard (the setting): said in every hello. Switched off, nothing is sent or taken.
    pub fn set_enabled(&mut self, on: bool) {
        if on != self.enabled {
            self.enabled = on;
            self.next_hello_us = i64::MIN;
            if !on {
                self.drop_transfers();
            }
        }
    }

    /// Whether the other side has said it syncs (`None`: nothing heard from it, which an older version never says).
    pub fn remote(&self) -> Option<bool> {
        self.remote
    }

    /// Both sides sync: a clip may be sent.
    pub fn ready(&self) -> bool {
        self.enabled && self.remote == Some(true)
    }

    /// Starts sending `clip`, which replaces one still on its way. Nothing happens unless [`ClipPeer::ready`] or
    /// for an empty clip, or one over [`MAX_CLIP_BYTES`].
    pub fn send(&mut self, clip: Arc<Clip>, now_us: i64) -> bool {
        let total = clip.bytes().len();
        if !self.ready() || total == 0 || total > MAX_CLIP_BYTES {
            return false;
        }
        let chunks = chunks_of(total);
        let serial = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        self.out = Some(Outgoing {
            serial,
            clip,
            chunks,
            base: 0,
            acked: vec![false; chunks as usize],
            acked_count: 0,
            sent_at: vec![0; chunks as usize],
            resent: vec![false; chunks as usize],
            started_us: now_us,
            progress_us: now_us,
        });
        true
    }

    /// A clip is on its way out.
    pub fn sending(&self) -> bool {
        self.out.is_some()
    }

    /// What became of the last clip sent, once (when it arrived or was given up).
    pub fn take_sent(&mut self) -> Option<Sent> {
        self.sent.take()
    }

    /// Control ended: what is on its way in either direction is dropped (the other side does the same), and the
    /// other side says hello again before anything is sent.
    pub fn reset(&mut self) {
        self.drop_transfers();
        self.remote = None;
        self.next_hello_us = i64::MIN;
    }

    fn drop_transfers(&mut self) {
        self.out = None;
        if let Some(incoming) = self.incoming.take() {
            self.floor = self.floor.max(incoming.serial);
        }
        self.ack_due = None;
    }

    /// A datagram from the other side: the clip it completes, if it does.
    pub fn on_datagram(&mut self, datagram: &[u8], now_us: i64) -> Option<Clip> {
        let plain = self.channel.open(datagram)?;
        if plain.len() < 3 || plain[0] != VERSION {
            return None;
        }
        match plain[1] {
            HELLO => {
                let on = plain[2] & 1 != 0;
                if self.remote != Some(on) {
                    self.remote = Some(on);
                    // answered at once, so that a side that just started does not wait a second for ours
                    self.next_hello_us = i64::MIN;
                }
                if !on {
                    self.drop_transfers();
                }
                None
            }
            CHUNK_MESSAGE if plain.len() > CHUNK_HEADER => {
                // a side that sends chunks syncs, even if its hello was lost
                if self.remote.is_none() {
                    self.remote = Some(true);
                }
                let u32_at = |at: usize| u32::from_be_bytes([plain[at], plain[at + 1], plain[at + 2], plain[at + 3]]);
                let (serial, format, total, index) = (u32_at(2), plain[6], u32_at(7) as usize, u32_at(11));
                self.on_chunk(serial, format, total, index, &plain[CHUNK_HEADER..])
            }
            ACK if plain.len() == 18 => {
                let serial = u32::from_be_bytes([plain[2], plain[3], plain[4], plain[5]]);
                let next = u32::from_be_bytes([plain[6], plain[7], plain[8], plain[9]]);
                let bits = u64::from_be_bytes(plain[10..18].try_into().ok()?);
                self.on_ack(serial, next, bits, now_us);
                None
            }
            _ => None,
        }
    }

    fn on_chunk(&mut self, serial: u32, format: u8, total: usize, index: u32, data: &[u8]) -> Option<Clip> {
        if !self.enabled || serial == 0 {
            return None;
        }
        if let Some((done, _)) = self.done.filter(|(done, _)| *done == serial) {
            // its last acknowledgement was lost
            self.ack_due = Some(done);
            return None;
        }
        if serial <= self.floor {
            return None;
        }
        let chunks = chunks_of(total);
        if total == 0 || total > MAX_CLIP_BYTES || index >= chunks {
            return None;
        }
        let start = index as usize * CHUNK;
        if data.len() != CHUNK.min(total - start) {
            return None;
        }
        match &self.incoming {
            Some(incoming) if incoming.serial == serial => {
                if incoming.format != format || incoming.data.len() != total {
                    return None;
                }
            }
            Some(incoming) if incoming.serial > serial => return None,
            _ => {
                // a newer clip: the one before it is not wanted any more
                self.incoming = Some(Incoming {
                    serial,
                    format,
                    data: vec![0; total],
                    have: vec![false; chunks as usize],
                    count: 0,
                    next: 0,
                });
            }
        }
        let incoming = self.incoming.as_mut()?;
        self.ack_due = Some(serial);
        if !incoming.have[index as usize] {
            incoming.have[index as usize] = true;
            incoming.count += 1;
            incoming.data[start..start + data.len()].copy_from_slice(data);
            while incoming.next < chunks && incoming.have[incoming.next as usize] {
                incoming.next += 1;
            }
        }
        if incoming.count < chunks {
            return None;
        }
        let incoming = self.incoming.take()?;
        self.floor = self.floor.max(serial);
        self.done = Some((serial, chunks));
        match incoming.format {
            FORMAT_TEXT => String::from_utf8(incoming.data).ok().map(Clip::Text),
            FORMAT_PNG => Some(Clip::Png(incoming.data)),
            // a kind of clip a later version carries: acknowledged, and left
            _ => None,
        }
    }

    fn on_ack(&mut self, serial: u32, next: u32, bits: u64, now_us: i64) {
        let Some(out) = self.out.as_mut().filter(|out| out.serial == serial) else { return };
        let next = next.min(out.chunks);
        let newly: Vec<u32> = (out.base..next)
            .chain((0..64).map(|k| next + 1 + k).filter(|&i| i < out.chunks && bits & (1u64 << (i - next - 1)) != 0))
            .filter(|&i| !out.acked[i as usize])
            .collect();
        // when the newest of the chunks that arrived went out
        let mut arrived_sent_at = 0;
        for i in newly {
            out.acked[i as usize] = true;
            out.acked_count += 1;
            out.progress_us = now_us;
            arrived_sent_at = arrived_sent_at.max(out.sent_at[i as usize]);
            if !out.resent[i as usize] && out.sent_at[i as usize] > 0 {
                let sample = (now_us - out.sent_at[i as usize]).max(0);
                let srtt = self.srtt_us.map_or(sample, |s| s + (sample - s) / 8);
                self.srtt_us = Some(srtt);
                self.rto_us = (2 * srtt + 10_000).clamp(RTO_MIN_US, RTO_MAX_US);
            }
        }
        while out.base < out.chunks && out.acked[out.base as usize] {
            out.base += 1;
        }
        // A chunk that went out well before one that arrived is lost (unless it is only overtaken, by less than a
        // quarter of a round trip): it goes again at the next poll, without waiting for its timeout.
        let overtaken_by = self.srtt_us.map_or(10_000, |srtt| (srtt / 4).max(5_000));
        for i in out.base..out.chunks.min(out.base + WINDOW) {
            let at = out.sent_at[i as usize];
            if !out.acked[i as usize] && at > 0 && at + overtaken_by < arrived_sent_at {
                out.sent_at[i as usize] = 0;
                out.resent[i as usize] = true;
            }
        }
        if out.acked_count == out.chunks {
            self.sent = Some(Sent::Arrived { bytes: out.clip.bytes().len(), took_us: now_us - out.started_us });
            self.out = None;
        }
    }

    /// The datagrams to send now: a hello when one is due, the acknowledgement of what arrived, and chunks (new
    /// ones, and those not acknowledged in time). Call every few milliseconds while the viewer controls the host.
    pub fn poll(&mut self, now_us: i64) -> Vec<Vec<u8>> {
        let mut datagrams = Vec::new();
        if now_us >= self.next_hello_us {
            self.next_hello_us = now_us + HELLO_US;
            datagrams.push(self.channel.seal(&[VERSION, HELLO, self.enabled as u8]));
        }
        if let Some(serial) = self.ack_due.take() {
            let (next, bits) = match (&self.incoming, self.done) {
                (Some(incoming), _) if incoming.serial == serial => {
                    let chunks = incoming.have.len() as u32;
                    let bits = (0..64u32)
                        .filter(|k| incoming.next + 1 + k < chunks && incoming.have[(incoming.next + 1 + k) as usize])
                        .fold(0u64, |bits, k| bits | 1 << k);
                    (incoming.next, bits)
                }
                (_, Some((done, chunks))) if done == serial => (chunks, 0),
                _ => (0, 0),
            };
            let mut ack = vec![VERSION, ACK];
            ack.extend_from_slice(&serial.to_be_bytes());
            ack.extend_from_slice(&next.to_be_bytes());
            ack.extend_from_slice(&bits.to_be_bytes());
            datagrams.push(self.channel.seal(&ack));
        }
        // chunks, at most one per PACE_US on average, and only WINDOW of them unacknowledged
        let elapsed = self.credit_at_us.map_or(i64::from(WINDOW) * PACE_US, |at| (now_us - at).max(0));
        self.credit_at_us = Some(now_us);
        self.credit_us = (self.credit_us + elapsed).min(i64::from(WINDOW) * PACE_US);
        let Some(out) = self.out.as_mut() else { return datagrams };
        if now_us - out.progress_us > GIVE_UP_US {
            self.sent = Some(Sent::GaveUp { bytes: out.clip.bytes().len() });
            self.out = None;
            return datagrams;
        }
        let end = out.chunks.min(out.base + WINDOW);
        let mut timed_out = false;
        for i in out.base..end {
            if self.credit_us < PACE_US {
                break;
            }
            let at = out.sent_at[i as usize];
            if out.acked[i as usize] || (at > 0 && now_us - at < self.rto_us) {
                continue;
            }
            if at > 0 {
                out.resent[i as usize] = true;
                timed_out = true;
            }
            out.sent_at[i as usize] = now_us.max(1);
            self.credit_us -= PACE_US;
            let bytes = out.clip.bytes();
            let start = i as usize * CHUNK;
            let data = &bytes[start..bytes.len().min(start + CHUNK)];
            let mut chunk = Vec::with_capacity(CHUNK_HEADER + data.len());
            chunk.extend_from_slice(&[VERSION, CHUNK_MESSAGE]);
            chunk.extend_from_slice(&out.serial.to_be_bytes());
            chunk.push(out.clip.format());
            chunk.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            chunk.extend_from_slice(&i.to_be_bytes());
            chunk.extend_from_slice(data);
            datagrams.push(self.channel.seal(&chunk));
        }
        // nothing came back in time: wait longer before the next resend (until a round trip is measured again)
        if timed_out {
            self.rto_us = (self.rto_us * 2).min(RTO_MAX_US);
        }
        datagrams
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [9; 32];

    /// A path between a host's and a viewer's peer that loses, delays and reorders what it is given.
    struct Path {
        host: ClipPeer,
        viewer: ClipPeer,
        now: i64,
        /// Datagrams on their way: (when they arrive, to the viewer?, bytes).
        flight: Vec<(i64, bool, Vec<u8>)>,
        /// One in this many is lost (0 = none).
        lose_one_in: u64,
        seed: u64,
        to_viewer: Vec<Clip>,
        to_host: Vec<Clip>,
        sent_datagrams: usize,
    }

    impl Path {
        fn new() -> Self {
            Path {
                host: ClipPeer::host(&KEY),
                viewer: ClipPeer::viewer(&KEY),
                now: 1_000,
                flight: Vec::new(),
                lose_one_in: 0,
                seed: 1,
                to_viewer: Vec::new(),
                to_host: Vec::new(),
                sent_datagrams: 0,
            }
        }

        fn random(&mut self) -> u64 {
            self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            self.seed >> 33
        }

        /// Runs both sides for `ms` milliseconds, a poll every millisecond; a datagram takes 10 to 30 ms.
        fn run(&mut self, ms: i64) {
            for _ in 0..ms {
                self.now += 1_000;
                for to_viewer in [true, false] {
                    let datagrams = if to_viewer { self.host.poll(self.now) } else { self.viewer.poll(self.now) };
                    for d in datagrams {
                        assert!(d.len() <= 1200, "a side-channel payload is at most 1200 bytes");
                        self.sent_datagrams += 1;
                        if self.lose_one_in > 0 && self.random() % self.lose_one_in == 0 {
                            continue;
                        }
                        let delay = 10_000 + (self.random() % 20_000) as i64;
                        self.flight.push((self.now + delay, to_viewer, d));
                    }
                }
                let now = self.now;
                let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.flight).into_iter().partition(|(at, _, _)| *at <= now);
                self.flight = later;
                for (_, to_viewer, d) in due {
                    if to_viewer {
                        self.to_viewer.extend(self.viewer.on_datagram(&d, now));
                    } else {
                        self.to_host.extend(self.host.on_datagram(&d, now));
                    }
                }
            }
        }
    }

    fn text(s: &str) -> Arc<Clip> {
        Arc::new(Clip::Text(s.to_string()))
    }

    fn picture(n: usize, seed: u8) -> Arc<Clip> {
        Arc::new(Clip::Png((0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()))
    }

    #[test]
    fn nothing_is_sent_until_the_other_side_said_it_syncs() {
        let mut path = Path::new();
        assert!(!path.host.send(text("too early"), path.now), "nobody heard yet");
        path.run(50);
        assert!(path.host.ready() && path.viewer.ready());
        assert!(path.host.send(text("copied on the host"), path.now));
        path.run(100);
        assert_eq!(path.to_viewer, [Clip::Text("copied on the host".into())]);
        assert!(matches!(path.host.take_sent(), Some(Sent::Arrived { bytes: 18, .. })));
        assert!(!path.host.sending());
        assert!(path.viewer.send(text("copied on the Mac"), path.now));
        path.run(100);
        assert_eq!(path.to_host, [Clip::Text("copied on the Mac".into())]);
        assert_eq!(path.to_viewer.len(), 1, "each clip arrives once");
    }

    #[test]
    fn a_large_picture_arrives_whole_through_loss_and_reordering() {
        let mut path = Path::new();
        path.lose_one_in = 5;
        path.run(200);
        let clip = picture(300_000, 7);
        assert!(path.host.send(clip.clone(), path.now));
        path.run(5_000);
        assert_eq!(path.to_viewer, [(*clip).clone()]);
        match path.host.take_sent() {
            Some(Sent::Arrived { bytes, took_us }) => assert!(bytes == 300_000 && took_us < 3_000_000, "{took_us}"),
            other => panic!("{other:?}"),
        }
        // 261 chunks plus their resends, acknowledgements and hellos: nowhere near a datagram per millisecond each way
        assert!(path.sent_datagrams < 1_500, "{}", path.sent_datagrams);
    }

    #[test]
    fn a_newer_clip_replaces_one_still_on_its_way() {
        let mut path = Path::new();
        path.run(50);
        path.viewer.send(picture(200_000, 1), path.now);
        path.run(15);
        path.viewer.send(text("newer"), path.now);
        path.run(1_000);
        assert_eq!(path.to_host, [Clip::Text("newer".into())], "the picture before it never completes");
        assert!(!path.viewer.sending());
    }

    #[test]
    fn a_side_with_the_sync_off_takes_nothing_and_is_sent_nothing() {
        let mut path = Path::new();
        path.viewer.set_enabled(false);
        path.run(50);
        assert_eq!(path.host.remote(), Some(false));
        assert!(!path.host.ready() && !path.viewer.ready());
        assert!(!path.host.send(text("secret"), path.now));
        // switched on again: the hello says so at once
        path.viewer.set_enabled(true);
        path.run(50);
        assert!(path.host.ready());
        assert!(path.host.send(text("now"), path.now));
        // and off while a clip is on its way: dropped on both sides
        path.run(5);
        path.viewer.set_enabled(false);
        path.run(500);
        assert!(path.to_viewer.is_empty());
        assert!(!path.host.sending());
    }

    #[test]
    fn an_older_version_that_never_says_hello_gets_only_hellos() {
        let mut host = ClipPeer::host(&KEY);
        let mut sent = 0;
        for ms in 0..5_000 {
            sent += host.poll(ms * 1_000).len();
        }
        assert_eq!(sent, 5, "one hello a second");
        assert!(!host.send(text("x"), 5_000_000));
        assert_eq!(host.remote(), None);
    }

    #[test]
    fn a_clip_nobody_acknowledges_is_given_up() {
        let mut path = Path::new();
        path.run(50);
        path.host.send(text("into the void"), path.now);
        let mut lost = 0;
        for ms in 0..11_000 {
            lost += path.host.poll(path.now + ms * 1_000).len();
        }
        assert!(matches!(path.host.take_sent(), Some(Sent::GaveUp { bytes: 13 })));
        assert!(!path.host.sending());
        assert!(lost < 80, "resent with growing patience, not every millisecond: {lost}");
    }

    #[test]
    fn control_ending_drops_what_is_on_its_way_and_says_hello_again() {
        let mut path = Path::new();
        path.run(50);
        path.host.send(picture(100_000, 3), path.now);
        path.run(20);
        path.host.reset();
        path.viewer.reset();
        assert!(!path.host.ready(), "the other side says hello again first");
        path.run(1_000);
        assert!(path.to_viewer.is_empty(), "chunks still on the way after the reset do not complete anything");
        assert!(path.host.ready());
        path.host.send(text("after"), path.now);
        path.run(200);
        assert_eq!(path.to_viewer, [Clip::Text("after".into())]);
    }

    #[test]
    fn chunks_that_do_not_add_up_are_ignored() {
        let mut viewer = ClipPeer::viewer(&KEY);
        let mut host_side = Channel::clipboard_host(&KEY);
        let chunk = |serial: u32, format: u8, total: u32, index: u32, data: &[u8]| {
            let mut c = vec![VERSION, CHUNK_MESSAGE];
            c.extend_from_slice(&serial.to_be_bytes());
            c.push(format);
            c.extend_from_slice(&total.to_be_bytes());
            c.extend_from_slice(&index.to_be_bytes());
            c.extend_from_slice(data);
            c
        };
        let bad = [
            chunk(1, FORMAT_TEXT, (MAX_CLIP_BYTES + 1) as u32, 0, &[b'a'; CHUNK]),
            chunk(1, FORMAT_TEXT, 10, 1, b"aaaaaaaaaa"),
            chunk(1, FORMAT_TEXT, 10, 0, b"short"),
            chunk(0, FORMAT_TEXT, 2, 0, b"hi"),
            chunk(2, FORMAT_TEXT, 2, 0, &[0xff, 0xfe]),
        ];
        for plain in bad {
            assert!(viewer.on_datagram(&host_side.seal(&plain), 0).is_none());
        }
        // a format a later version carries: taken (and acknowledged), not handed on
        assert!(viewer.on_datagram(&host_side.seal(&chunk(3, 9, 2, 0, b"hi")), 0).is_none());
        assert!(viewer.poll(1).len() == 2, "a hello and the acknowledgement");
        assert_eq!(viewer.on_datagram(&host_side.seal(&chunk(4, FORMAT_TEXT, 2, 0, b"ok")), 0), Some(Clip::Text("ok".into())));
        // an older clip after a newer one completed: too late
        assert!(viewer.on_datagram(&host_side.seal(&chunk(3, FORMAT_TEXT, 2, 0, b"no")), 0).is_none());
    }

    #[test]
    fn the_log_says_what_kind_and_how_big_never_what() {
        assert_eq!(Clip::Text("password".into()).describe(), "text (8 bytes)");
        assert_eq!(Clip::Png(vec![0; 1_300_000]).describe(), "a picture (1.3 MB)");
        assert_ne!(Clip::Text("a".into()).fingerprint(), Clip::Png(b"a".to_vec()).fingerprint());
        assert_eq!(Clip::Text("a".into()).fingerprint(), Clip::Text("a".into()).fingerprint());
    }
}
