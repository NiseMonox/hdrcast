//! The viewer side: mpv connects to srt://127.0.0.1:[`local_port`](ViewerLink::local_port); its datagrams go to
//! the host over the punched path and the host's come back to mpv. The local port and the WAN sockets survive
//! re-joins ([`start_session`](ViewerLink::start_session) again), so mpv can keep retrying the same URL while
//! the path is rebuilt.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use hdrcast_core::endpoint;
use hdrcast_core::group::keys::InvalidIdError;
use hdrcast_core::GroupKeys;

use crate::cancel::CancelToken;
use crate::control_packet::{self, PeerRole};
use crate::link_base::{LinkAddresses, LinkCore};
use crate::peer_session::{LinkState, PeerSession, PunchStats};
use crate::side_channel;
use crate::srt_monitor::{self, Lateness, SrtMonitor, SrtStats};
use crate::udp_channel::{mono_clock, UdpChannel};
use crate::util::{lock, round_half_even, Callbacks};
use crate::wan_socket::LinkEvents;

/// Receives what the host sends on the side channel. Runs on a network thread.
pub type ViewerSideHandler = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Told when data of the stream has been missing on the way in for longer than SRT needs to get it again
/// twice, with how long that was (docs/design.md §8.12). Runs on a network thread.
pub type LastingLossHandler = Arc<dyn Fn(Duration) + Send + Sync>;

type StateChanged = dyn Fn(LinkState) + Send + Sync;

pub struct ViewerLink {
    inner: Arc<Inner>,
}

struct Inner {
    core: LinkCore,
    local: UdpChannel,
    state: Mutex<State>,
    bytes_from_host: AtomicU64,
    state_changed: Callbacks<StateChanged>,
    side_handler: Mutex<Option<ViewerSideHandler>>,
    lasting_loss: Mutex<Option<LastingLossHandler>>,
}

/// The player's SRT sockets that are remembered: it opens a new one every time it connects.
const SRT_SOCKETS: usize = 8;

struct State {
    session: Option<Arc<PeerSession>>,
    mpv: Option<SocketAddr>,
    /// The numbers of the player's latest SRT sockets, from its handshakes.
    srt_sockets: VecDeque<u32>,
    reported: LinkState,
    /// The current session's SRT packets: the host's remux child is the sender, mpv (or ffmpeg) the receiver.
    srt: Arc<SrtMonitor>,
}

impl ViewerLink {
    /// `local_port`: mpv's port on 127.0.0.1 (0 = any free port).
    pub fn new(keys: &GroupKeys, addresses: &LinkAddresses, local_port: u16) -> io::Result<ViewerLink> {
        let core = LinkCore::new(keys, addresses, PeerRole::Viewer)?;
        let slot: Arc<OnceLock<Weak<Inner>>> = Arc::new(OnceLock::new());
        let ready = slot.clone();
        let local = UdpChannel::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_port),
            "p2p-mpv",
            Box::new(move |_, datagram, from| {
                if let Some(link) = ready.get().and_then(Weak::upgrade) {
                    link.on_local_data(datagram, from);
                }
            }),
        )?;
        let inner = Arc::new(Inner {
            core,
            local,
            state: Mutex::new(State {
                session: None,
                mpv: None,
                srt_sockets: VecDeque::new(),
                reported: LinkState::Punching,
                srt: Arc::new(SrtMonitor::receiving()),
            }),
            bytes_from_host: AtomicU64::new(0),
            state_changed: Callbacks::new(),
            side_handler: Mutex::new(None),
            lasting_loss: Mutex::new(None),
        });
        let _ = slot.set(Arc::downgrade(&inner));
        let events: Weak<dyn LinkEvents> = Arc::downgrade(&(inner.clone() as Arc<dyn LinkEvents>));
        inner.core.start(events)?;
        Ok(ViewerLink { inner })
    }

    /// mpv's URL port on 127.0.0.1.
    pub fn local_port(&self) -> u16 {
        self.inner.local.local_addr().port()
    }

    /// Called (on a network thread) with the new state when the current session connects, closes or fails.
    pub fn on_state_changed(&self, handler: impl Fn(LinkState) + Send + Sync + 'static) {
        self.inner.state_changed.add(Arc::new(handler));
    }

    pub fn has_ipv6(&self) -> bool {
        self.inner.core.has_ipv6()
    }

    pub fn has_ipv4(&self) -> bool {
        self.inner.core.has_ipv4()
    }

    pub fn ipv4_port(&self) -> Option<u16> {
        self.inner.core.ipv4_port()
    }

    /// Why the IPv4 socket is not on the port [`LinkAddresses::ipv4_port`] asked for (the system's words).
    pub fn ipv4_port_error(&self) -> Option<String> {
        self.inner.core.ipv4_port_error()
    }

    pub fn ipv6_addr(&self) -> Option<SocketAddr> {
        self.inner.core.ipv6_addr()
    }

    /// What this side advertises: `[v6]:port` and `lan4:port`, then the candidates set with
    /// [`set_candidate`](Self::set_candidate) (the echo's, the router's; duplicates once).
    pub fn candidates(&self) -> Vec<String> {
        self.inner.core.candidates()
    }

    /// Sets, replaces or (with `None`) removes the candidate one source vouches for:
    /// [`SOURCE_ECHO`](crate::SOURCE_ECHO) or [`SOURCE_ROUTER`](crate::SOURCE_ROUTER).
    pub fn set_candidate(&self, source: &str, candidate: Option<String>) {
        self.inner.core.set_candidate(source, candidate);
    }

    pub fn wan_bytes_in(&self) -> u64 {
        self.inner.core.wan_bytes_in()
    }

    pub fn wan_bytes_out(&self) -> u64 {
        self.inner.core.wan_bytes_out()
    }

    /// Asks the signaling server's UDP echo what address and port it saw for the IPv4 socket: the NAT mapping
    /// peers must punch towards (docs/design.md §8.7). `None` without an IPv4 socket, for an IPv6 server address,
    /// or when no answer comes within `timeout_ms` (the request is repeated until then).
    pub fn discover_public_ipv4(&self, echo_server: SocketAddr, timeout_ms: u64) -> Option<SocketAddr> {
        self.ask_echo(echo_server, timeout_ms, &CancelToken::new())
    }

    /// [`discover_public_ipv4`](Self::discover_public_ipv4), given up once `ct` is cancelled.
    pub(crate) fn ask_echo(&self, echo_server: SocketAddr, timeout_ms: u64, ct: &CancelToken) -> Option<SocketAddr> {
        self.inner.core.discover_public_ipv4(echo_server, timeout_ms, ct)
    }

    /// What the echo saw last for the IPv4 socket, if that is no longer ago than `within` (the host's link may have
    /// asked, on a socket the two share).
    pub(crate) fn last_mapping(&self, within: Duration) -> Option<SocketAddr> {
        self.inner.core.last_mapping(within)
    }

    /// Where the packets to a host will come from when this PC's router changes ports, asked before the first one leaves
    /// (docs/design.md §8.7). May wait a second for the echo.
    pub(crate) fn coming_ports(&self, ct: &CancelToken) -> Vec<String> {
        self.inner.core.coming_ports(ct)
    }

    /// Goes on with a new IPv4 socket on any free port (returned): the next session is a new flow for every router on the
    /// way. The IPv6 socket and mpv's port stay. For between two sessions; the echo's and the router's candidates
    /// belonged to the old port and are gone.
    pub fn renew_ipv4(&self) -> io::Result<u16> {
        self.inner.core.renew_ipv4()
    }

    pub fn session_id(&self) -> Option<String> {
        self.inner.session().map(|s| s.sid().to_string())
    }

    /// The current session's state; `Closed` before the first one.
    pub fn state(&self) -> LinkState {
        self.inner.session().map_or(LinkState::Closed, |s| s.state())
    }

    pub fn reason(&self) -> String {
        self.inner.session().map(|s| s.reason()).unwrap_or_default()
    }

    pub fn punch_stats(&self) -> PunchStats {
        self.inner.session().map(|s| s.punch_stats()).unwrap_or_default()
    }

    pub fn path(&self) -> Option<SocketAddr> {
        self.inner.session().and_then(|s| s.selected())
    }

    /// The path is an address the host never advertised: its router picked a new port for this PC.
    pub fn path_learned(&self) -> bool {
        let Some(session) = self.inner.session() else { return false };
        session.selected().is_some_and(|path| !session.is_advertised(path))
    }

    pub fn rtt_ms(&self) -> f64 {
        self.inner.session().map_or(-1.0, |s| s.rtt_ms())
    }

    /// What the current session's SRT packets say about the path (docs/design.md §8.11).
    pub fn srt_stats(&self) -> SrtStats {
        lock(&self.inner.state).srt.snapshot()
    }

    /// How late the current session's SRT packets arrived (docs/design.md §5.1).
    pub fn srt_lateness(&self) -> Lateness {
        let srt = lock(&self.inner.state).srt.clone();
        srt.lateness().unwrap_or_default()
    }

    /// Measures the lateness afresh from here on (see [`SrtMonitor::restart_lateness`]).
    pub fn restart_srt_lateness(&self) {
        let srt = lock(&self.inner.state).srt.clone();
        srt.restart_lateness();
    }

    pub fn bytes_from_host(&self) -> u64 {
        self.inner.bytes_from_host.load(Ordering::Relaxed)
    }

    /// Begins (or restarts with a new session id) punching towards the host's candidates.
    pub fn start_session<S: AsRef<str>>(&self, sid: &str, host_candidates: &[S]) -> Result<(), InvalidIdError> {
        let mut next = PeerSession::new(self.inner.core.keys(), sid, PeerRole::Viewer, mono_clock::now_us())?;
        next.add_remote_candidates(host_candidates);
        let previous = {
            let mut state = lock(&self.inner.state);
            state.reported = LinkState::Punching;
            if let Some(current) = state.session.as_ref().filter(|s| s.sid() == sid) {
                next.continue_punch_stats(current);
            } else {
                state.srt = Arc::new(SrtMonitor::receiving());
            }
            state.session.replace(Arc::new(next))
        };
        if let Some(previous) = previous.filter(|p| p.sid() != sid) {
            self.inner.core.send_all(&previous.close_with_bye("the viewer re-joined", mono_clock::now_us()));
        }
        Ok(())
    }

    /// The host's candidates as its answer gives them: fresher than the live record's, and complete, so when none of
    /// them works the ports after them are tried too ([`PeerSession::start_guessing`]).
    pub fn add_host_candidates<S: AsRef<str>>(&self, host_candidates: &[S]) {
        if let Some(session) = self.inner.session() {
            session.add_remote_candidates(host_candidates);
            session.start_guessing(mono_clock::now_us());
        }
    }

    /// Ends the current session with a BYE (the sockets stay open for a later re-join).
    pub fn end_session(&self, reason: &str) {
        if let Some(session) = self.inner.session() {
            self.inner.core.send_all(&session.close_with_bye(reason, mono_clock::now_us()));
        }
        self.inner.report();
    }

    /// [`ViewerLink::end_session`], the BYE telling the host this viewer is not coming back
    /// ([`control_packet::BYE_FOR_GOOD`](crate::control_packet::BYE_FOR_GOOD)).
    pub fn end_session_for_good(&self, reason: &str) {
        if let Some(session) = self.inner.session() {
            self.inner.core.send_all(&session.close_for_good(reason, mono_clock::now_us()));
        }
        self.inner.report();
    }

    /// Who gets what the host sends on the side channel (docs/design.md §8.9). Replaces the previous handler.
    pub fn set_side_handler(&self, handler: ViewerSideHandler) {
        *lock(&self.inner.side_handler) = Some(handler);
    }

    /// Who is told when data of the stream stays missing on the way in (see [`LastingLossHandler`]).
    pub fn on_lasting_loss(&self, handler: LastingLossHandler) {
        *lock(&self.inner.lasting_loss) = Some(handler);
    }

    /// Sends `payload` (1..=1200 bytes) to the host on the side channel, on the path the stream uses. False
    /// when the session is not connected or the payload is out of range. Only for hosts that announced it:
    /// an older host would take the datagram for SRT.
    pub fn send_side(&self, payload: &[u8]) -> bool {
        if !side_channel::is_valid_payload(payload) {
            return false;
        }
        let Some(session) = self.inner.session() else { return false };
        if session.state() != LinkState::Connected {
            return false;
        }
        let (Some(to), Some(datagram)) = (session.selected(), side_channel::build(session.sid_bytes(), payload)) else {
            return false;
        };
        if !self.inner.core.send_wan(&datagram, to) {
            return false;
        }
        session.note_sent(mono_clock::now_us());
        true
    }

    /// "IPv6 [2400:…]:51234, ping 38 ms" for the status line (the round trip, not the picture's delay).
    pub fn describe_path(&self) -> String {
        let Some(path) = self.path() else { return String::new() };
        let family = if path.is_ipv6() { "IPv6" } else { "IPv4" };
        let rtt = self.rtt_ms();
        let ping = if rtt >= 0.0 { format!(", ping {} ms", round_half_even(rtt)) } else { String::new() };
        format!("{family} {}{ping}", endpoint::format(&path))
    }

    /// Ends the session with a BYE ("the viewer closed") and closes the sockets. Also done when dropped.
    pub fn dispose(&self) {
        let inner = &self.inner;
        inner.core.dispose(|| {
            if let Some(session) = inner.session() {
                inner.core.send_all(&session.close_with_bye("the viewer closed", mono_clock::now_us()));
            }
            inner.local.dispose();
        });
    }
}

impl Drop for ViewerLink {
    fn drop(&mut self) {
        self.dispose();
    }
}

impl Inner {
    fn session(&self) -> Option<Arc<PeerSession>> {
        lock(&self.state).session.clone()
    }

    fn on_local_data(&self, datagram: &[u8], from: SocketAddr) {
        if from.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return;
        }
        let (session, srt) = {
            let mut state = lock(&self.state);
            state.mpv = Some(from); // a restarted mpv comes from a new port: follow it
            if let Some(id) = srt_monitor::handshake_socket(datagram).filter(|id| !state.srt_sockets.contains(id)) {
                if state.srt_sockets.len() == SRT_SOCKETS {
                    state.srt_sockets.pop_front();
                }
                state.srt_sockets.push_back(id);
            }
            (state.session.clone(), state.srt.clone())
        };
        let Some(session) = session else { return };
        let Some(to) = session.selected() else { return };
        if session.is_over() {
            return;
        }
        srt.from_receiver(datagram);
        if self.core.send_wan(datagram, to) {
            session.note_sent(mono_clock::now_us());
        }
    }

    fn report(&self) {
        let changed = {
            let mut state = lock(&self.state);
            let now = state.session.as_ref().map_or(LinkState::Closed, |s| s.state());
            let changed = now != state.reported;
            state.reported = now;
            changed.then_some(now)
        };
        if let Some(now) = changed {
            for handler in self.state_changed.snapshot() {
                handler(now);
            }
        }
    }
}

impl LinkEvents for Inner {
    fn on_control(&self, packet: &[u8], from: SocketAddr) {
        if control_packet::role_of(packet) != Some(PeerRole::Host) {
            return;
        }
        let Some(session) = self.session() else { return };
        if control_packet::sid_of(packet) != session.sid() || !control_packet::verify_mac(packet, session.punch_key()) {
            return;
        }
        self.core.send_all(&session.on_control(packet, from, mono_clock::now_us()));
        self.report();
    }

    fn on_side(&self, sid: &str, payload: &[u8], from: SocketAddr) {
        let Some(session) = self.session() else { return };
        // the same test and the same bookkeeping as for SRT data: a confirmed address of the live session
        if session.sid() != sid || !session.on_data(from, mono_clock::now_us()) {
            return;
        }
        let handler = lock(&self.side_handler).clone();
        if let Some(handler) = handler {
            handler(payload);
        }
    }

    fn on_wan_data(&self, datagram: &[u8], from: SocketAddr) {
        let (session, mpv, srt) = {
            let state = lock(&self.state);
            (state.session.clone(), state.mpv, state.srt.clone())
        };
        let Some(session) = session else { return };
        if !session.on_data(from, mono_clock::now_us()) {
            return;
        }
        let Some(mpv) = mpv else { return };
        srt.from_sender(datagram);
        if self.local.send(datagram, mpv) {
            self.bytes_from_host.fetch_add(datagram.len() as u64, Ordering::Relaxed);
        }
        if let Some(missing) = srt.take_lasting_loss() {
            let handler = lock(&self.lasting_loss).clone();
            if let Some(handler) = handler {
                handler(missing);
            }
        }
    }

    fn talks_to(&self, from: SocketAddr) -> bool {
        self.session().is_some_and(|session| !session.is_over() && session.is_confirmed(from))
    }

    fn has_srt_socket(&self, id: u32) -> bool {
        lock(&self.state).srt_sockets.contains(&id)
    }

    fn on_tick(&self, now_us: i64) {
        let Some(session) = self.session() else { return };
        self.core.send_tick(&session, now_us);
        self.report();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_packet::ControlType;
    use hdrcast_core::group::keys;

    #[test]
    fn punch_stats_follow_the_session_id_and_count_only_authenticated_handshakes() {
        let keys = GroupKeys::new(&[7; 32]).unwrap();
        let addresses = LinkAddresses { ipv4_bind: None, ..LinkAddresses::default() };
        let link = ViewerLink::new(&keys, &addresses, 0).unwrap();
        let sid = keys::new_id();
        let candidate = "[::1]:12345";
        let from = candidate.parse().unwrap();
        let packet = |kind| control_packet::build(kind, PeerRole::Host, &keys::id_bytes_of(&sid).unwrap(), 2, 1, &keys.punch_key(&sid));

        link.start_session(&sid, &[candidate]).unwrap();
        let mut invalid = packet(ControlType::Punch);
        invalid[control_packet::MAC_OFFSET] ^= 1;
        link.inner.on_control(&invalid, from);
        link.inner.on_control(&packet(ControlType::Keepalive), from);
        link.inner.on_control(&packet(ControlType::Punch), from);
        link.start_session(&sid, &[candidate]).unwrap(); // after a late answer
        link.inner.on_control(&packet(ControlType::PunchAck), from);
        assert_eq!(link.state(), LinkState::Connected);
        link.inner.on_control(&packet(ControlType::PunchAck), from);
        assert_eq!(link.punch_stats().to_string(), "PUNCH sent=0 received=1, PUNCH_ACK received=1");

        link.start_session(&keys::new_id(), &[candidate]).unwrap();
        assert_eq!(link.punch_stats(), PunchStats::default());
    }
}
