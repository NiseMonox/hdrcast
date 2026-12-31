//! What both roles of a link share: the two WAN sockets, the candidate list, the UDP echo and the 20 ms timer.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::thread;
use std::time::Duration;

use hdrcast_core::endpoint;
use hdrcast_core::{messages, GroupKeys};

use crate::cancel::CancelToken;
use crate::control_packet::{self, PeerRole};
use crate::local_addresses;
use crate::peer_session::{Outgoing, PeerSession};
use crate::udp_channel::{mono_clock, PacketFilter};
use crate::util::{lock, Worker};
use crate::wan_socket::{LinkEvents, LinkHandle, WanSocket};

/// Where a peer's WAN sockets bind and what it advertises.
#[derive(Clone)]
pub struct LinkAddresses {
    /// This PC's stable global IPv6 address (bound directly so replies and PUNCHes leave from it); `None` = no IPv6.
    pub ipv6: Option<Ipv6Addr>,
    /// IPv4 bind address (normally 0.0.0.0); `None` = no IPv4 socket.
    pub ipv4_bind: Option<Ipv4Addr>,
    /// IPv4 port to bind: 0 = any free port. One that cannot be had (another program has it, or Windows
    /// reserves it) gives any free port instead, and the link's `ipv4_port_error` says why. A host's link and a
    /// viewer's link in one program may ask for the same port: they use one socket together (not with `filter_v4`,
    /// which belongs to one link).
    pub ipv4_port: u16,
    /// IPv4 address to advertise when bound to 0.0.0.0 (the LAN address); `None` = do not advertise.
    pub ipv4_advertise: Option<Ipv4Addr>,
    /// Test hooks.
    pub filter_v6: Option<Arc<dyn PacketFilter>>,
    pub filter_v4: Option<Arc<dyn PacketFilter>>,
}

impl Default for LinkAddresses {
    fn default() -> Self {
        LinkAddresses { ipv6: None, ipv4_bind: Some(Ipv4Addr::UNSPECIFIED), ipv4_port: 0, ipv4_advertise: None, filter_v6: None, filter_v4: None }
    }
}

impl LinkAddresses {
    /// What this PC offers by default: its stable IPv6 and its LAN IPv4, on any free ports.
    pub fn detect() -> LinkAddresses {
        LinkAddresses {
            ipv6: local_addresses::best_ipv6(),
            ipv4_bind: Some(Ipv4Addr::UNSPECIFIED),
            ipv4_port: 0,
            ipv4_advertise: local_addresses::lan_ipv4(),
            filter_v6: None,
            filter_v4: None,
        }
    }
}

impl std::fmt::Debug for LinkAddresses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkAddresses")
            .field("ipv6", &self.ipv6)
            .field("ipv4_bind", &self.ipv4_bind)
            .field("ipv4_port", &self.ipv4_port)
            .field("ipv4_advertise", &self.ipv4_advertise)
            .field("filter_v6", &self.filter_v6.is_some())
            .field("filter_v4", &self.filter_v4.is_some())
            .finish()
    }
}

/// The candidate the UDP echo vouches for: the public IPv4 mapping it saw.
pub const SOURCE_ECHO: &str = "echo";
/// The candidate the router vouches for: its forward of our port (by UPnP, or set up by hand).
pub const SOURCE_ROUTER: &str = "router";

/// Binding a given IPv4 port that is in use: this many tries, this far apart.
const BIND_TRIES: u32 = 5;
const BIND_RETRY: Duration = Duration::from_millis(100);

/// How many of the numbers after a changed port are named along with it. A peer of this version tries more by
/// itself ([`GUESS_AHEAD`](crate::peer_session::GUESS_AHEAD)), an older one only what it is told.
const NEXT_PORTS: u16 = 3;
/// How long somebody who joins may have to wait for [`LinkCore::coming_ports`]. One round trip to the signaling server
/// is enough, unless packets are lost.
const COMING_PORTS_MS: u64 = 1000;
/// A socket that got its public port this short a while ago is as good as a new one.
const JUST_NOW: Duration = Duration::from_secs(2);

/// `candidates` and then `more`, as many as one message carries.
pub(crate) fn offer(mut candidates: Vec<String>, more: impl IntoIterator<Item = String>) -> Vec<String> {
    for candidate in more {
        if candidates.len() < messages::MAX_CANDIDATES && !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// The two WAN sockets, the candidate list and the 20 ms timer shared by both roles.
pub(crate) struct LinkCore {
    keys: GroupKeys,
    addresses: LinkAddresses,
    v6: Option<Arc<WanSocket>>,
    /// Another one after [`renew_ipv4`](Self::renew_ipv4).
    v4: RwLock<Option<Arc<WanSocket>>>,
    /// Why the IPv4 socket did not get [`LinkAddresses::ipv4_port`].
    ipv4_port_error: Option<String>,
    candidates: Mutex<Candidates>,
    handle: Arc<LinkHandle>,
    ticker: Mutex<Option<Worker>>,
    name: &'static str,
}

#[derive(Default)]
struct Candidates {
    own_v6: Option<String>,
    own_v4: Option<String>,
    /// (source, candidate), in the order the sources first spoke.
    learned: Vec<(String, String)>,
}

/// The IPv4 socket on a port that was asked for.
fn bind_on_port(at: SocketAddr, name: &str, filter: Option<&Arc<dyn PacketFilter>>, link: &Arc<LinkHandle>) -> io::Result<Arc<WanSocket>> {
    let mut tries = 0;
    loop {
        let bound = match filter {
            Some(filter) => WanSocket::own(at, name, Some(filter.clone()), Some(link)),
            None => WanSocket::shared(at, link),
        };
        tries += 1;
        match bound {
            // a socket of ours that was closed a moment ago may take a little longer to let go of the port
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && tries < BIND_TRIES => thread::sleep(BIND_RETRY),
            result => return result,
        }
    }
}

impl LinkCore {
    /// Binds the sockets. Nothing that arrives is acted on before [`start`](Self::start).
    pub fn new(keys: &GroupKeys, addresses: &LinkAddresses, role: PeerRole) -> io::Result<LinkCore> {
        let core = LinkCore {
            keys: keys.clone(),
            addresses: addresses.clone(),
            v6: None,
            v4: RwLock::new(None),
            ipv4_port_error: None,
            candidates: Mutex::default(),
            handle: LinkHandle::new(role),
            ticker: Mutex::new(None),
            name: match role {
                PeerRole::Host => "p2p-host",
                PeerRole::Viewer => "p2p-viewer",
            },
        };
        core.open() // an error drops the core, which closes what was bound
    }

    fn open(mut self) -> io::Result<LinkCore> {
        if let Some(address) = self.addresses.ipv6 {
            let at = SocketAddr::new(IpAddr::V6(address), 0);
            let socket = WanSocket::own(at, &format!("{}-v6", self.name), self.addresses.filter_v6.clone(), Some(&self.handle))?;
            lock(&self.candidates).own_v6 = Some(endpoint::format(&socket.local_addr()));
            self.v6 = Some(socket);
        }
        if let Some(bind) = self.addresses.ipv4_bind {
            let mut socket = None;
            if self.addresses.ipv4_port != 0 {
                let at = SocketAddr::new(IpAddr::V4(bind), self.addresses.ipv4_port);
                match bind_on_port(at, &self.ipv4_name(), self.addresses.filter_v4.as_ref(), &self.handle) {
                    Ok(bound) => socket = Some(bound),
                    Err(e) => self.ipv4_port_error = Some(e.to_string()),
                }
            }
            let socket = match socket {
                Some(socket) => socket,
                None => self.bind_any_ipv4(bind)?,
            };
            lock(&self.candidates).own_v4 = self.lan_candidate(&socket);
            self.v4 = RwLock::new(Some(socket));
        }
        Ok(self)
    }

    fn ipv4_name(&self) -> String {
        format!("{}-v4", self.name)
    }

    fn bind_any_ipv4(&self, bind: Ipv4Addr) -> io::Result<Arc<WanSocket>> {
        WanSocket::own(SocketAddr::new(IpAddr::V4(bind), 0), &self.ipv4_name(), self.addresses.filter_v4.clone(), Some(&self.handle))
    }

    /// Where `socket` is reached inside this PC's own network.
    fn lan_candidate(&self, socket: &WanSocket) -> Option<String> {
        let bind = self.addresses.ipv4_bind?;
        let address = if bind.is_unspecified() { self.addresses.ipv4_advertise? } else { bind };
        Some(endpoint::format(&SocketAddr::new(IpAddr::V4(address), socket.local_addr().port())))
    }

    /// Connects the sockets and the timer to the role's handlers and starts the timer. Call once, when the
    /// role object exists.
    pub fn start(&self, events: Weak<dyn LinkEvents>) -> io::Result<()> {
        self.handle.connect(events);
        let handle = self.handle.clone();
        let ticker = Worker::spawn(&format!("{}-tick", self.name), move || {
            while !handle.is_disposed() {
                if let Some(events) = handle.events() {
                    // keep ticking; a failed send is retried on the next tick
                    let _ = catch_unwind(AssertUnwindSafe(|| events.on_tick(mono_clock::now_us())));
                }
                thread::sleep(Duration::from_millis(20));
            }
        })?;
        *lock(&self.ticker) = Some(ticker);
        Ok(())
    }

    fn v4(&self) -> Option<Arc<WanSocket>> {
        self.v4.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Goes on with a new IPv4 socket on any free port (returned); the old one closes. What was known about the old
    /// port, the echo's and the router's candidates, goes with it. For a link whose session is over.
    pub fn renew_ipv4(&self) -> io::Result<u16> {
        let Some(bind) = self.addresses.ipv4_bind else { return Err(io::ErrorKind::AddrNotAvailable.into()) };
        let next = self.bind_any_ipv4(bind)?;
        let port = next.local_addr().port();
        let old = {
            let mut slot = self.v4.write().unwrap_or_else(|e| e.into_inner());
            if self.handle.is_disposed() {
                return Err(io::ErrorKind::NotConnected.into()); // closed meanwhile: `next` closes with this
            }
            let mut candidates = lock(&self.candidates);
            candidates.own_v4 = self.lan_candidate(&next);
            candidates.learned.clear();
            slot.replace(next)
        };
        if let Some(old) = old {
            old.leave(&self.handle);
        }
        Ok(port)
    }

    pub fn keys(&self) -> &GroupKeys {
        &self.keys
    }

    pub fn has_ipv6(&self) -> bool {
        self.v6.is_some()
    }

    pub fn has_ipv4(&self) -> bool {
        self.addresses.ipv4_bind.is_some()
    }

    pub fn ipv4_port(&self) -> Option<u16> {
        self.v4().map(|socket| socket.local_addr().port())
    }

    /// Why the IPv4 socket is not on [`LinkAddresses::ipv4_port`] (the system's words); `None` when it is, or
    /// when any port would do.
    pub fn ipv4_port_error(&self) -> Option<String> {
        self.ipv4_port_error.clone()
    }

    pub fn ipv6_addr(&self) -> Option<SocketAddr> {
        self.v6.as_ref().map(|socket| socket.local_addr())
    }

    /// "[v6]:port" and "lan4:port", then the ones set with [`set_candidate`](Self::set_candidate) (duplicates once).
    pub fn candidates(&self) -> Vec<String> {
        let candidates = lock(&self.candidates);
        let mut all: Vec<String> = candidates.own_v6.iter().chain(&candidates.own_v4).cloned().collect();
        for (_, candidate) in &candidates.learned {
            if !all.contains(candidate) {
                all.push(candidate.clone());
            }
        }
        all
    }

    /// Sets, replaces or (with `None`) removes the candidate one source vouches for: [`SOURCE_ECHO`] or
    /// [`SOURCE_ROUTER`].
    pub fn set_candidate(&self, source: &str, candidate: Option<String>) {
        let mut candidates = lock(&self.candidates);
        let at = candidates.learned.iter().position(|(s, _)| s == source);
        match (candidate, at) {
            (None, Some(i)) => {
                candidates.learned.remove(i);
            }
            (None, None) => {}
            (Some(candidate), Some(i)) => candidates.learned[i].1 = candidate,
            (Some(candidate), None) => candidates.learned.push((source.to_string(), candidate)),
        }
    }

    /// What arrived on the sockets this link uses (a shared one's other link included).
    pub fn wan_bytes_in(&self) -> u64 {
        self.sockets().map(|socket| socket.bytes_in()).sum()
    }

    pub fn wan_bytes_out(&self) -> u64 {
        self.sockets().map(|socket| socket.bytes_out()).sum()
    }

    fn sockets(&self) -> impl Iterator<Item = Arc<WanSocket>> {
        self.v6.clone().into_iter().chain(self.v4())
    }

    fn socket_for(&self, to: SocketAddr) -> Option<Arc<WanSocket>> {
        if to.is_ipv6() { self.v6.clone() } else { self.v4() }
    }

    pub fn send_wan(&self, datagram: &[u8], to: SocketAddr) -> bool {
        self.socket_for(to).is_some_and(|socket| socket.send(datagram, to))
    }

    /// Only the timer sends PUNCH. A candidate of a family we don't have isn't a failed send.
    pub fn send_tick(&self, session: &PeerSession, now_us: i64) {
        for packet in session.tick(now_us) {
            let Some(socket) = self.socket_for(packet.to) else { continue };
            let sent = socket.send(&packet.data, packet.to);
            if !packet.guess && control_packet::type_of(&packet.data) == Some(control_packet::ControlType::Punch) {
                session.note_punch_sent(sent);
            }
        }
    }

    pub fn send_all(&self, packets: &[Outgoing]) {
        for packet in packets {
            self.send_wan(&packet.data, packet.to);
        }
    }

    /// Asks the signaling server's UDP echo what address and port it saw for the IPv4 socket (the NAT mapping
    /// peers must punch towards; docs/design.md §8.7). `None` without an IPv4 socket, when no answer comes
    /// in time, or once `ct` is cancelled.
    pub fn discover_public_ipv4(&self, echo_server: SocketAddr, timeout_ms: u64, ct: &CancelToken) -> Option<SocketAddr> {
        self.v4()?.ask_echo(echo_server, Duration::from_millis(timeout_ms), || ct.is_cancelled())
    }

    /// What the echo saw last for the IPv4 socket, if that is no longer ago than `within`: on a shared socket the other
    /// link may have asked a moment ago.
    pub fn last_mapping(&self, within: Duration) -> Option<SocketAddr> {
        self.v4()?.mapping().filter(|mapping| mapping.latest.elapsed() <= within).map(|mapping| mapping.seen)
    }

    /// Where this PC's packets to somebody new will come from when its router changes ports: one of these. Empty when
    /// the router keeps the ports its PCs use, and when that is not known. To be asked before the first packet to
    /// them, which takes the next number. May wait for the echo.
    ///
    /// What the echo sees for the socket in use does not tell: the router chose that number when the socket was new,
    /// maybe hours ago, and has counted on with every connection anybody in this house made. So the echo is asked from
    /// a new socket, which closes again.
    pub fn coming_ports(&self, ct: &CancelToken) -> Vec<String> {
        let Some(socket) = self.v4() else { return Vec::new() };
        let Some(mapping) = socket.mapping().filter(|mapping| mapping.seen.port() != socket.local_addr().port()) else { return Vec::new() };
        let latest = if mapping.since.elapsed() < JUST_NOW { Some(mapping.seen) } else { self.next_mapping(mapping.echo, ct) };
        let Some(latest) = latest else { return Vec::new() };
        let ports = (0..=NEXT_PORTS).filter_map(|ahead| latest.port().checked_add(ahead));
        ports.map(|port| endpoint::format(&SocketAddr::new(latest.ip(), port))).collect()
    }

    fn next_mapping(&self, echo: SocketAddr, ct: &CancelToken) -> Option<SocketAddr> {
        let socket = WanSocket::own(SocketAddr::new(IpAddr::V4(self.addresses.ipv4_bind?), 0), &format!("{}-probe", self.name), self.addresses.filter_v4.clone(), None).ok()?;
        let seen = socket.ask_echo(echo, Duration::from_millis(COMING_PORTS_MS), || ct.is_cancelled());
        socket.close();
        seen.filter(|seen| seen.port() != socket.local_addr().port())
    }

    /// Runs `before_closing` (the role's goodbyes, which still need the sockets), then closes the sockets (a shared one
    /// stays open for the other link) and stops the timer. Does nothing the second time.
    pub fn dispose(&self, before_closing: impl FnOnce()) {
        if self.handle.is_disposed() {
            return;
        }
        let _ = catch_unwind(AssertUnwindSafe(before_closing));
        if !self.handle.dispose() {
            return;
        }
        for socket in self.sockets() {
            socket.leave(&self.handle);
        }
        if let Some(ticker) = lock(&self.ticker).take() {
            ticker.join(Duration::from_millis(1000));
        }
    }
}

/// A link that could not be put together after its sockets were bound: a shared one must not stay open for it.
impl Drop for LinkCore {
    fn drop(&mut self) {
        self.dispose(|| {});
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer_session::{PunchStats, PUNCH_INTERVAL_US};
    use hdrcast_core::group::keys;

    #[test]
    fn punch_stats_count_socket_results_and_skip_unsupported_candidates() {
        let keys = GroupKeys::new(&[7; 32]).unwrap();
        let addresses = LinkAddresses { ipv4_bind: Some(Ipv4Addr::LOCALHOST), ..LinkAddresses::default() };
        let core = LinkCore::new(&keys, &addresses, PeerRole::Host).unwrap();
        let session = PeerSession::new(&keys, &keys::new_id(), PeerRole::Host, 0).unwrap();
        let receiver = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        session.add_remote_candidates(&[receiver.local_addr().unwrap().to_string(), "[::1]:12345".to_string()]);
        core.send_tick(&session, 0);
        assert_eq!(session.punch_stats(), PunchStats { sent: 1, ..PunchStats::default() });

        core.dispose(|| {});
        core.send_tick(&session, PUNCH_INTERVAL_US);
        assert_eq!(session.punch_stats().to_string(), "PUNCH sent=1 received=0, PUNCH_ACK received=0, PUNCH send errors=1");
    }
}
