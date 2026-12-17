//! The sound of control mode: the capture engine's 48 kHz stereo, as 16-bit PCM in 5 ms packets (sealed 'A'
//! datagrams), played by the viewer from a small buffer of its own.
//!
//! ```text
//!  0  4  seq      the packet's number, one more for every packet (big-endian)
//!  4  960         240 frames of two channels, 16-bit little-endian, left first
//! ```
//!
//! [`AudioJitter`] keeps sequence-numbered slots so reordered packets can still play. At playout, crossfade
//! across a missing packet and fade to silence on longer gaps. Interpolate between stereo frames to track
//! clock drift without hard skips. All of this uses the existing [`TARGET_MS`] buffer.

use std::collections::VecDeque;

pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// 5 ms.
pub const PACKET_FRAMES: usize = 240;
pub const PACKET_BYTES: usize = 4 + PACKET_FRAMES * CHANNELS * 2;
/// What the viewer keeps buffered, in ms.
pub const TARGET_MS: usize = 30;
/// A gap of more packets than this is a new start, not a loss to fill with silence.
const MAX_GAP: u32 = 40;

/// Cuts the engine's samples (f32, interleaved stereo) into packets, host side.
#[derive(Default)]
pub struct AudioPacketizer {
    pending: Vec<i16>,
    seq: u32,
    packet: Vec<u8>,
}

impl AudioPacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes interleaved stereo samples; hands each complete packet to `send`.
    pub fn push(&mut self, samples: &[f32], mut send: impl FnMut(&[u8])) {
        self.pending.extend(samples.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16));
        let per_packet = PACKET_FRAMES * CHANNELS;
        let mut used = 0;
        while self.pending.len() - used >= per_packet {
            self.packet.clear();
            self.packet.extend_from_slice(&self.seq.to_be_bytes());
            for sample in &self.pending[used..used + per_packet] {
                self.packet.extend_from_slice(&sample.to_le_bytes());
            }
            send(&self.packet);
            self.seq = self.seq.wrapping_add(1);
            used += per_packet;
        }
        self.pending.drain(..used);
    }
}

/// The packet's number and its samples (interleaved stereo); `None` for anything that is not a packet.
pub fn parse(message: &[u8]) -> Option<(u32, Vec<i16>)> {
    if message.len() != PACKET_BYTES {
        return None;
    }
    let seq = u32::from_be_bytes(message[0..4].try_into().ok()?);
    Some((seq, message[4..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect()))
}

/// Counts since the viewer joined this session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitterStats {
    pub packets: u64,
    /// Still missing when playback reached them.
    pub lost: u64,
    /// Already played or a duplicate.
    pub late: u64,
    /// Arrived out of order, but in time to use.
    pub reordered: u64,
    pub underruns: u64,
    /// Bursts that exceeded the queue limit.
    pub trims: u64,
}

type Packet = [i16; PACKET_FRAMES * CHANNELS];
type Stereo = [i16; CHANNELS];
/// Position within the front packet, in thousandths of a frame.
const UNIT: usize = 1000;
/// Two milliseconds for starts, stops and skips after a burst.
const FADE: usize = RATE as usize / 500;

/// The viewer's buffer between the network and the sound card. There is a slot for every packet
/// from head through the newest arrival, including the ones still on the way.
pub struct AudioJitter {
    slots: VecDeque<Option<Packet>>,
    head: Option<u32>,
    position: usize,
    target_frames: usize,
    playing: bool,
    started: bool,
    previous: Packet,
    concealed: bool,
    last: Stereo,
    fade_from: Stereo,
    fade_left: usize,
    stats: JitterStats,
}

impl Default for AudioJitter {
    fn default() -> Self {
        Self::new(TARGET_MS)
    }
}

impl AudioJitter {
    pub fn new(target_ms: usize) -> Self {
        Self {
            slots: VecDeque::new(),
            head: None,
            position: 0,
            target_frames: (target_ms * RATE as usize / 1000).max(PACKET_FRAMES),
            playing: false,
            started: false,
            previous: [0; PACKET_FRAMES * CHANNELS],
            concealed: false,
            last: [0; CHANNELS],
            fade_from: [0; CHANNELS],
            fade_left: 0,
            stats: JitterStats::default(),
        }
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    pub fn buffered_frames(&self) -> usize {
        (self.slots.len() * PACKET_FRAMES).saturating_sub(self.position / UNIT)
    }

    /// A new session can start at any sequence number, including zero.
    pub fn reset(&mut self) {
        self.flush();
        self.stats = JitterStats::default();
    }

    fn flush(&mut self) {
        self.slots.clear();
        self.head = None;
        self.position = 0;
        self.playing = false;
        self.started = false;
        self.previous.fill(0);
        self.concealed = false;
        self.fade();
    }

    fn fade(&mut self) {
        self.fade_from = self.last;
        self.fade_left = FADE;
    }

    /// Accept out-of-order audio up to its playout deadline. A wrapping sequence number is normal.
    pub fn push(&mut self, seq: u32, samples: &[i16]) {
        let Ok(packet) = <&Packet>::try_from(samples) else { return };
        let head = *self.head.get_or_insert(seq);
        let distance = seq.wrapping_sub(head) as i32;
        let mut slot = distance.max(0) as usize;
        if distance < 0 {
            // Even the first two packets can arrive in reverse order.
            let before = distance.unsigned_abs() as usize;
            if self.started || before > self.target_frames / PACKET_FRAMES {
                self.stats.late += 1;
                return;
            }
            for _ in 0..before {
                self.slots.push_front(None);
            }
            self.head = Some(seq);
        } else if slot > self.slots.len() + MAX_GAP as usize || (self.started && !self.playing && self.slots.is_empty()) {
            // After a long interruption the elapsed silence has already played.
            self.flush();
            self.head = Some(seq);
            slot = 0;
        }
        if slot < self.slots.len() {
            if self.slots[slot].is_some() {
                self.stats.late += 1;
                return;
            }
            self.stats.reordered += 1;
        } else {
            self.slots.resize(slot + 1, None);
        }
        self.slots[slot] = Some(*packet);
        self.stats.packets += 1;
        if self.concealed && slot == 1 {
            // The gap currently playing already fades to zero. Its right neighbour arrived just
            // in time to play, too late to blend into the gap. Ramp up from that silent boundary.
            let next = self.slots[1].as_mut().unwrap();
            for (i, frame) in next.chunks_exact_mut(CHANNELS).take(FADE).enumerate() {
                for sample in frame {
                    *sample = blend(0, *sample, i + 1, FADE);
                }
            }
        }

        // Bound latency even after a burst. Keep whole slots so late arrivals still index correctly.
        if self.buffered_frames() > 2 * self.target_frames + PACKET_FRAMES {
            let excess = self.slots.len() - self.target_frames.div_ceil(PACKET_FRAMES);
            self.slots.drain(..excess);
            self.head = self.head.map(|n| n.wrapping_add(excess as u32));
            self.position = 0;
            self.previous.fill(0);
            self.concealed = false;
            self.stats.trims += 1;
            self.fade();
        }
    }

    /// Mirror the two edges into the hole, crossfading over 5 ms. This preserves both boundary samples
    /// without guessing the phase. For a longer outage the unsupported side is silence. Never feed a
    /// synthesized packet back into the next one.
    fn conceal(&mut self) {
        let mut replacement = [0; PACKET_FRAMES * CHANNELS];
        let next = self.slots.get(1).and_then(Option::as_ref);
        for i in 0..PACKET_FRAMES {
            for ch in 0..CHANNELS {
                let src = (PACKET_FRAMES - 1 - i) * CHANNELS + ch;
                let a = self.previous[src];
                let b = next.map_or(0, |p| p[src]);
                replacement[i * CHANNELS + ch] = blend(a, b, i, PACKET_FRAMES - 1);
            }
        }
        self.slots[0] = Some(replacement);
        self.concealed = true;
        self.stats.lost += 1;
    }

    fn read_frame(&mut self, step: usize) -> Stereo {
        if self.slots[0].is_none() {
            self.conceal();
        }
        let packet = self.slots[0].as_ref().unwrap();
        let at = self.position / UNIT;
        let fraction = self.position % UNIT;
        let mut frame = [0; CHANNELS];
        for ch in 0..CHANNELS {
            let a = packet[at * CHANNELS + ch];
            let b = if at + 1 < PACKET_FRAMES {
                packet[(at + 1) * CHANNELS + ch]
            } else {
                self.slots.get(1).and_then(Option::as_ref).map_or(a, |p| p[ch])
            };
            frame[ch] = blend(a, b, fraction, UNIT);
        }
        self.position += step;
        if self.position >= PACKET_FRAMES * UNIT {
            if self.concealed {
                self.previous.fill(0);
                self.concealed = false;
                if self.slots.get(1).is_some_and(Option::is_none) {
                    // If the next slot arrives between callbacks it also needs a soft start.
                    self.fade_from = frame;
                    self.fade_left = FADE;
                }
            } else {
                self.previous.copy_from_slice(packet);
            }
            self.slots.pop_front();
            self.head = self.head.map(|n| n.wrapping_add(1));
            self.position -= PACKET_FRAMES * UNIT;
        }
        frame
    }

    /// Clock correction is continuous across output callbacks, with one fractional position for both channels.
    pub fn pull(&mut self, out: &mut [i16]) {
        let level = self.buffered_frames();
        if !self.playing && level >= self.target_frames {
            self.playing = true;
            self.started = true;
            self.fade();
        }
        let step = if level > self.target_frames + PACKET_FRAMES {
            UNIT + 5
        } else if level < self.target_frames / 2 {
            UNIT - 5
        } else {
            UNIT
        };
        for frame in out.chunks_exact_mut(CHANNELS) {
            if self.playing && self.slots.is_empty() {
                self.stats.underruns += 1;
                self.playing = false;
                self.fade();
            }
            let mut sample = if self.playing { self.read_frame(step) } else { [0; CHANNELS] };
            if self.fade_left > 0 {
                self.fade_left -= 1;
                for (ch, value) in sample.iter_mut().enumerate() {
                    *value = blend(self.fade_from[ch], *value, FADE - self.fade_left, FADE);
                }
            }
            frame.copy_from_slice(&sample);
            self.last = sample;
        }
    }
}

fn blend(a: i16, b: i16, weight: usize, scale: usize) -> i16 {
    ((i32::from(a) * (scale - weight) as i32 + i32::from(b) * weight as i32) / scale as i32) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packets(count: usize) -> Vec<Vec<u8>> {
        let mut packetizer = AudioPacketizer::new();
        let mut out = Vec::new();
        // 1.5 packets per push, so the packetizer has to carry samples over
        let samples: Vec<f32> = (0..count * PACKET_FRAMES * CHANNELS).map(|i| ((i % 1000) as f32 / 1000.0) - 0.5).collect();
        for chunk in samples.chunks(PACKET_FRAMES * CHANNELS * 3 / 2) {
            packetizer.push(chunk, |p| out.push(p.to_vec()));
        }
        out
    }

    #[test]
    fn samples_go_out_in_numbered_5_ms_packets() {
        let out = packets(4);
        assert_eq!(out.len(), 4);
        for (n, packet) in out.iter().enumerate() {
            assert_eq!(packet.len(), PACKET_BYTES);
            let (seq, samples) = parse(packet).unwrap();
            assert_eq!(seq as usize, n);
            assert_eq!(samples.len(), PACKET_FRAMES * CHANNELS);
        }
        let (_, first) = parse(&out[0]).unwrap();
        assert_eq!(first[0], (-0.5f32 * 32767.0).round() as i16);
        assert_eq!(parse(&out[0][..10]), None);
    }

    #[test]
    fn packets_can_fill_holes_until_playback_reaches_them_even_at_sequence_wrap() {
        let mut jitter = AudioJitter::new(15);
        let packet = |n: i16| [n, -n].repeat(PACKET_FRAMES);
        let mut out = vec![9i16; PACKET_FRAMES * CHANNELS];
        jitter.push(u32::MAX - 1, &packet(1000));
        jitter.pull(&mut out);
        assert!(out.iter().all(|&s| s == 0), "not yet at the target");
        jitter.push(0, &packet(3000));
        jitter.pull(&mut out);
        assert_eq!(&out[out.len() - 2..], &[1000, -1000]);
        jitter.push(u32::MAX, &packet(2000));
        jitter.pull(&mut out);
        assert_eq!(out, packet(2000));
        jitter.pull(&mut out);
        assert_eq!(out, packet(3000));
        assert_eq!(jitter.stats().lost, 0);
        assert_eq!(jitter.stats().reordered, 1);
        jitter.push(u32::MAX, &packet(2000));
        assert_eq!(jitter.stats().late, 1);
    }

    #[test]
    fn a_missing_packet_blends_both_edges_and_a_longer_outage_goes_quiet() {
        for gap in [1usize, 3] {
            let mut jitter = AudioJitter::new(30);
            let block = [24000, -24000].repeat(PACKET_FRAMES);
            let next = [-24000, 24000].repeat(PACKET_FRAMES);
            jitter.push(0, &block);
            for seq in (1 + gap)..6 {
                jitter.push(seq as u32, &next);
            }
            assert_eq!(jitter.stats().lost, 0, "the missing packets could still arrive");
            let mut out = vec![0; 7 * PACKET_FRAMES * CHANNELS];
            jitter.pull(&mut out);
            assert_eq!(jitter.stats().lost, gap as u64);
            assert_eq!(jitter.stats().underruns, 1);
            jitter.push(1, &block);
            assert_eq!(jitter.stats().late, 1);
            assert_eq!(out[2 * (PACKET_FRAMES - 1)], 24000);
            assert_eq!(out[2 * (gap + 1) * PACKET_FRAMES], -24000);
            if gap == 3 {
                assert!(out[4 * PACKET_FRAMES..6 * PACKET_FRAMES].iter().all(|&x| x == 0));
            }
            assert_eq!(*out.last().unwrap(), 0);
            for pair in out.chunks_exact(2) {
                assert_eq!(pair[0], -pair[1], "preserve the stereo image");
            }
            let max_jump = out.windows(3).map(|w| w[0].abs_diff(w[2])).max().unwrap();
            assert!(max_jump <= 251, "hard cut across a gap or underrun: {max_jump}");
        }
    }

    #[test]
    fn a_packet_reordered_during_a_gap_fades_back_in() {
        let mut jitter = AudioJitter::new(20);
        let block = [24000; PACKET_FRAMES * CHANNELS];
        jitter.push(0, &block);
        jitter.push(3, &block);
        let mut out = vec![0; 4 * PACKET_FRAMES * CHANNELS];
        let split = 3 * PACKET_FRAMES;
        jitter.pull(&mut out[..split]);
        jitter.push(2, &block);
        jitter.pull(&mut out[split..]);
        assert_eq!(jitter.stats().lost, 1);
        assert_eq!(jitter.stats().reordered, 1);
        assert!(out.windows(3).all(|w| w[0].abs_diff(w[2]) <= 251));
    }

    #[test]
    fn clock_correction_does_not_skip_a_sample_of_a_continuous_tone() {
        let mut jitter = AudioJitter::default();
        for seq in 0..10 {
            let packet: Vec<i16> = (0..PACKET_FRAMES).flat_map(|i| {
                let t = (seq * PACKET_FRAMES + i) as f32 / RATE as f32;
                let v = (20000.0 * (t * 440.0 * std::f32::consts::TAU).sin()) as i16;
                [v, -v]
            }).collect();
            jitter.push(seq as u32, &packet);
        }
        let mut out = vec![0; PACKET_FRAMES * CHANNELS * 4];
        for part in out.chunks_mut(126) {
            jitter.pull(part);
        }
        let max_jump = out[FADE * CHANNELS..].windows(3).map(|w| w[0].abs_diff(w[2])).max().unwrap();
        assert!(max_jump < 1200, "a skipped sample nearly doubles this jump: {max_jump}");
        assert!(jitter.buffered_frames() < 6 * PACKET_FRAMES);
    }

    #[test]
    fn a_new_session_can_restart_from_zero_without_old_samples() {
        let mut jitter = AudioJitter::new(10);
        let mut out = [0; PACKET_FRAMES * CHANNELS];
        jitter.push(800, &[10000; PACKET_FRAMES * CHANNELS]);
        jitter.push(801, &[10000; PACKET_FRAMES * CHANNELS]);
        jitter.pull(&mut out);
        jitter.reset();
        jitter.push(1, &[-7000; PACKET_FRAMES * CHANNELS]);
        jitter.push(0, &[-6000; PACKET_FRAMES * CHANNELS]);
        jitter.pull(&mut out);
        assert_eq!(out[200], -6000);
        assert_eq!(jitter.stats().late, 0);
        assert_eq!(jitter.stats().packets, 2);
    }

    #[test]
    fn a_burst_is_cut_back_and_a_long_gap_starts_over() {
        let mut jitter = AudioJitter::new(30);
        let block = vec![5i16; PACKET_FRAMES * CHANNELS];
        for seq in 0..40 {
            jitter.push(seq, &block);
        }
        assert!(jitter.buffered_frames() <= 2 * jitter.target_frames + PACKET_FRAMES, "{}", jitter.buffered_frames());
        jitter.push(1000, &block);
        assert_eq!(jitter.buffered_frames(), PACKET_FRAMES, "started over");
        assert_eq!(jitter.stats().lost, 0);
    }

    #[test]
    fn the_level_drifts_back_to_the_target() {
        let mut jitter = AudioJitter::new(30);
        let block = vec![3i16; PACKET_FRAMES * CHANNELS];
        let mut seq = 0;
        for _ in 0..15 {
            jitter.push(seq, &block);
            seq += 1;
        }
        // the host's clock runs fast: a packet more now and then, the level must not climb
        let mut out = vec![0i16; PACKET_FRAMES * CHANNELS];
        for round in 0..2000 {
            jitter.push(seq, &block);
            seq += 1;
            if round % 200 == 0 {
                jitter.push(seq, &block);
                seq += 1;
            }
            jitter.pull(&mut out);
        }
        let level = jitter.buffered_frames();
        assert!(level <= jitter.target_frames + 2 * PACKET_FRAMES, "{level}");
        assert_eq!(jitter.stats().underruns, 0);
    }
}
