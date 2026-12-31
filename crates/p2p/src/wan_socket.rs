//! The sockets a link uses towards the internet, and what is done with each datagram that arrives there.
//!
//! A link normally has its own. The port forwarded by hand on the router is different: this program has one such
//! port, and sharing and watching both need it, because a peer whose router changes ports gets in nowhere else
//! (docs/design.md §8.7). There the host's link and the viewer's link use one socket together: whichever comes first
//! binds it, whichever leaves last closes it. What arrives is told apart by what it says: a control packet and a side
//! datagram name their session, an echo reply repeats the number it was asked with, and SRT goes to the link that
//! talks to the address it came from.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use hdrcast_core::group::keys;

use crate::control_packet::{self, PeerRole};
use crate::udp_channel::{PacketFilter, UdpChannel, DEFAULT_BUFFER_BYTES};
use crate::util::lock;
use crate::{echo_protocol, side_channel, srt_monitor};

type Nonce = [u8; echo_protocol::NONCE_LENGTH];

/// An unanswered echo request is repeated this often. The way to the signaling server and back can lose a third of
/// the packets each way; the server takes twenty at once and five a second from one address.
const ECHO_EVERY: Duration = Duration::from_millis(200);

/// What a role does with what arrives on the WAN sockets and with the timer. Everything is called on a network
/// thread (the IPv6 socket's, the IPv4 socket's or the timer's).
pub(crate) trait LinkEvents: Send + Sync {
    /// A datagram that looks like a control packet (authenticity not yet checked).
    fn on_control(&self, packet: &[u8], from: SocketAddr);
    /// A well-formed side-channel datagram (nothing about its session or source checked yet).
    fn on_side(&self, sid: &str, payload: &[u8], from: SocketAddr);
    /// Any other datagram (SRT, or garbage).
    fn on_wan_data(&self, datagram: &[u8], from: SocketAddr);
    fn on_tick(&self, now_us: i64);
    /// A live session of this link is with somebody at `from`. This and the next one are only asked when two links
    /// use the socket.
    fn talks_to(&self, from: SocketAddr) -> bool;
    /// `id` is the SRT socket of this link's own player.
    fn has_srt_socket(&self, id: u32) -> bool;
}

/// A link as its sockets and its timer see it: they keep nothing else of it alive.
pub(crate) struct LinkHandle {
    role: PeerRole,
    disposed: AtomicBool,
    events: OnceLock<Weak<dyn LinkEvents>>,
}

impl LinkHandle {
    pub fn new(role: PeerRole) -> Arc<LinkHandle> {
        Arc::new(LinkHandle { role, disposed: AtomicBool::new(false), events: OnceLock::new() })
    }

    /// Whose handlers get what arrives. Until this is called, nothing that arrives is acted on.
    pub fn connect(&self, events: Weak<dyn LinkEvents>) {
        let _ = self.events.set(events);
    }

    pub fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::Acquire)
    }

    /// From now on nothing is handed to the link any more. True the first time.
    pub fn dispose(&self) -> bool {
        !self.disposed.swap(true, Ordering::AcqRel)
    }

    pub fn events(&self) -> Option<Arc<dyn LinkEvents>> {
        if self.is_disposed() {
            return None;
        }
        self.events.get()?.upgrade()
    }
}

/// The links that use a socket, and the echo requests that wait for their answer on it.
#[derive(Default)]
struct Board {
    links: Mutex<Arc<Vec<Arc<LinkHandle>>>>,
    echoes: Mutex<Echoes>,
    echo_answered: Condvar,
}

#[derive(Default)]
struct Echoes {
    /// Whom each request asked, and the answer once it is there.
    asked: HashMap<Nonce, (SocketAddr, Option<SocketAddr>)>,
    mapping: Option<Mapping>,
}

/// What the echo saw for a socket: the public address and port its packets come from.
#[derive(Clone, Copy)]
pub(crate) struct Mapping {
    pub echo: SocketAddr,
    pub seen: SocketAddr,
    /// When it was seen like this for the first time, and for the last time.
    pub since: Instant,
    pub latest: Instant,
}

impl Board {
    fn links(&self) -> Arc<Vec<Arc<LinkHandle>>> {
        lock(&self.links).clone()
    }

    /// False when a link of the same role is there already: two viewers would look like one to their host.
    fn add(&self, link: &Arc<LinkHandle>) -> bool {
        let mut links = lock(&self.links);
        if links.iter().any(|other| other.role == link.role) {
            return false;
        }
        let mut next = links.to_vec();
        next.push(link.clone());
        *links = Arc::new(next);
        true
    }

    /// True when nobody is left.
    fn remove(&self, link: &Arc<LinkHandle>) -> bool {
        let mut links = lock(&self.links);
        *links = Arc::new(links.iter().filter(|other| !Arc::ptr_eq(other, link)).cloned().collect());
        links.is_empty()
    }

    fn on_receive(&self, datagram: &[u8], from: SocketAddr) {
        let links = self.links();
        let each = || links.iter().filter_map(|link| link.events());
        if control_packet::looks_like_control(datagram) {
            each().for_each(|events| events.on_control(datagram, from));
        } else if echo_protocol::looks_like_reply(datagram) {
            self.on_echo_reply(datagram, from);
        } else if side_channel::has_magic(datagram) {
            // Never SRT, even when malformed: an old or confused peer's ffmpeg / mpv must not see it.
            if let Some((sid, payload)) = side_channel::parse(datagram) {
                each().for_each(|events| events.on_side(&sid, payload, from));
            }
        } else if let Some(events) = data_goes_to(&links, datagram, from) {
            events.on_wan_data(datagram, from);
        }
    }

    fn on_echo_reply(&self, datagram: &[u8], from: SocketAddr) {
        let Some(nonce) = echo_protocol::nonce_of(datagram) else { return };
        let mut echoes = lock(&self.echoes);
        let Some((server, answer)) = echoes.asked.get_mut(&nonce) else { return };
        if from != *server {
            return;
        }
        if let Some(seen) = echo_protocol::parse_reply(datagram, &nonce) {
            *answer = Some(seen);
            let latest = Instant::now();
            let since = echoes.mapping.filter(|known| known.seen == seen).map_or(latest, |known| known.since);
            echoes.mapping = Some(Mapping { echo: from, seen, since, latest });
            self.echo_answered.notify_all();
        }
    }
}

/// Which link gets an SRT packet. It does not name its session, so on a shared socket the link that talks to the
/// address it came from gets it. Both do when two PCs watch each other through one port each: then the SRT socket the
/// packet is for decides. The viewer's link knows its player's; everything else is for the host's.
fn data_goes_to(links: &[Arc<LinkHandle>], datagram: &[u8], from: SocketAddr) -> Option<Arc<dyn LinkEvents>> {
    if let [only] = links {
        return only.events();
    }
    let talking = |role| links.iter().find(|link| link.role == role).and_then(|link| link.events()).filter(|events| events.talks_to(from));
    match (talking(PeerRole::Host), talking(PeerRole::Viewer)) {
        (Some(host), Some(viewer)) => {
            let for_player = srt_monitor::destination(datagram).is_some_and(|id| viewer.has_srt_socket(id));
            Some(if for_player { viewer } else { host })
        }
        (host, viewer) => host.or(viewer),
    }
}

pub(crate) struct WanSocket {
    channel: UdpChannel,
    board: Arc<Board>,
    shared: bool,
}

/// The sockets that more than one link may use, while at least one does.
static SHARED: Mutex<Vec<Arc<WanSocket>>> = Mutex::new(Vec::new());

impl WanSocket {
    /// A socket for `link` alone. `None`: for nobody, only to ask the echo from.
    pub fn own(at: SocketAddr, name: &str, filter: Option<Arc<dyn PacketFilter>>, link: Option<&Arc<LinkHandle>>) -> io::Result<Arc<WanSocket>> {
        WanSocket::bind(at, name, filter, link, false)
    }

    /// The program's one socket at `at` (a real port). [`io::ErrorKind::AddrInUse`] when another program has the
    /// port, or a link of the same role is still using it.
    pub fn shared(at: SocketAddr, link: &Arc<LinkHandle>) -> io::Result<Arc<WanSocket>> {
        let mut sockets = lock(&SHARED); // held while binding: two links that start together must not both bind
        if let Some(socket) = sockets.iter().find(|socket| socket.local_addr() == at) {
            return if socket.board.add(link) {
                Ok(socket.clone())
            } else {
                Err(io::Error::new(io::ErrorKind::AddrInUse, "another connection of HdrCast is using it"))
            };
        }
        let socket = WanSocket::bind(at, "p2p-fixed-v4", None, Some(link), true)?;
        sockets.push(socket.clone());
        Ok(socket)
    }

    fn bind(at: SocketAddr, name: &str, filter: Option<Arc<dyn PacketFilter>>, link: Option<&Arc<LinkHandle>>, shared: bool) -> io::Result<Arc<WanSocket>> {
        let board = Arc::new(Board::default());
        if let Some(link) = link {
            board.add(link);
        }
        let receiving = board.clone();
        let channel = UdpChannel::bind_with(
            at,
            name,
            filter,
            DEFAULT_BUFFER_BYTES,
            Box::new(move |_, datagram, from| receiving.on_receive(datagram, from)),
        )?;
        Ok(Arc::new(WanSocket { channel, board, shared }))
    }

    /// `link` is done with this socket; the last one closes it (the port is free again when this returns).
    pub fn leave(&self, link: &Arc<LinkHandle>) {
        let last = if self.shared {
            // nobody may join between looking who is left and forgetting the socket
            let mut sockets = lock(&SHARED);
            let last = self.board.remove(link);
            if last {
                sockets.retain(|socket| !std::ptr::eq(Arc::as_ptr(socket), self));
            }
            last
        } else {
            self.board.remove(link)
        };
        if last {
            self.close();
        }
    }

    /// Closes the socket whoever uses it.
    pub fn close(&self) {
        self.channel.dispose();
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.channel.local_addr()
    }

    pub fn send(&self, datagram: &[u8], to: SocketAddr) -> bool {
        self.channel.send(datagram, to)
    }

    pub fn bytes_in(&self) -> u64 {
        self.channel.bytes_in()
    }

    pub fn bytes_out(&self) -> u64 {
        self.channel.bytes_out()
    }

    /// Asks the signaling server's UDP echo at `server` what address and port it sees for this socket: the NAT mapping
    /// peers must punch towards. `None` when no answer comes within `timeout`, or when `give_up` says so first.
    pub fn ask_echo(&self, server: SocketAddr, timeout: Duration, give_up: impl Fn() -> bool) -> Option<SocketAddr> {
        if server.is_ipv6() != self.channel.is_ipv6() {
            return None;
        }
        let nonce: Nonce = keys::random_bytes(echo_protocol::NONCE_LENGTH).try_into().expect("16 bytes");
        let request = echo_protocol::build_request(&nonce);
        lock(&self.board.echoes).asked.insert(nonce, (server, None));
        let end = Instant::now() + timeout;
        let mut answer = None;
        while answer.is_none() && Instant::now() < end && !give_up() {
            self.channel.send(&request, server);
            let again = end.min(Instant::now() + ECHO_EVERY);
            let mut echoes = lock(&self.board.echoes);
            loop {
                answer = echoes.asked.get(&nonce).and_then(|(_, answer)| *answer);
                let left = again.saturating_duration_since(Instant::now());
                if answer.is_some() || left.is_zero() {
                    break;
                }
                echoes = self.board.echo_answered.wait_timeout(echoes, left).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        lock(&self.board.echoes).asked.remove(&nonce);
        answer
    }

    /// What the echo saw last for this socket.
    pub fn mapping(&self) -> Option<Mapping> {
        lock(&self.board.echoes).mapping
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, UdpSocket};
    use std::thread;

    /// Notes what it is handed, as one line each.
    struct Notes {
        name: &'static str,
        talks_to: Mutex<Vec<SocketAddr>>,
        srt_sockets: Vec<u32>,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl LinkEvents for Notes {
        fn on_control(&self, _: &[u8], _: SocketAddr) {
            lock(&self.seen).push(format!("{}: control", self.name));
        }
        fn on_side(&self, _: &str, payload: &[u8], _: SocketAddr) {
            lock(&self.seen).push(format!("{}: side {}", self.name, payload.len()));
        }
        fn on_wan_data(&self, datagram: &[u8], _: SocketAddr) {
            lock(&self.seen).push(format!("{}: data {}", self.name, datagram.len()));
        }
        fn on_tick(&self, _: i64) {}
        fn talks_to(&self, from: SocketAddr) -> bool {
            lock(&self.talks_to).contains(&from)
        }
        fn has_srt_socket(&self, id: u32) -> bool {
            self.srt_sockets.contains(&id)
        }
    }

    fn free_port() -> SocketAddr {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap()
    }

    fn wait_for(condition: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        condition()
    }

    /// An SRT data packet for the SRT socket `id`, `length` bytes long.
    fn srt(id: u32, length: usize) -> Vec<u8> {
        let mut packet = vec![0u8; length];
        packet[12..16].copy_from_slice(&id.to_be_bytes());
        packet
    }

    #[test]
    fn one_link_of_each_role_shares_a_port_and_the_last_one_frees_it() {
        let at = free_port();
        let (host, viewer) = (LinkHandle::new(PeerRole::Host), LinkHandle::new(PeerRole::Viewer));
        let first = WanSocket::shared(at, &viewer).unwrap();
        let second = WanSocket::shared(at, &host).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        let another = WanSocket::shared(at, &LinkHandle::new(PeerRole::Viewer)).err().expect("one viewer at a time");
        assert_eq!(another.kind(), io::ErrorKind::AddrInUse);

        first.leave(&viewer);
        first.leave(&viewer); // once is enough
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(second.send(b"still open", peer.local_addr().unwrap()));
        assert!(UdpSocket::bind(at).is_err(), "the host still has it");
        let third = WanSocket::shared(at, &viewer).unwrap(); // watching again while sharing goes on
        assert!(Arc::ptr_eq(&second, &third));

        second.leave(&host);
        third.leave(&viewer);
        assert!(!third.send(b"closed", peer.local_addr().unwrap()));
        drop(UdpSocket::bind(at).expect("free again"));
        let next = WanSocket::shared(at, &host).unwrap();
        assert!(!Arc::ptr_eq(&next, &third), "a closed socket is not handed out again");
        next.leave(&host);
    }

    #[test]
    fn a_port_another_program_has_is_refused() {
        let squatter = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let refused = WanSocket::shared(squatter.local_addr().unwrap(), &LinkHandle::new(PeerRole::Host)).err().expect("taken");
        assert_eq!(refused.kind(), io::ErrorKind::AddrInUse);
    }

    #[test]
    fn what_arrives_on_a_shared_port_goes_to_the_link_it_belongs_to() {
        let at = free_port();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let link = |name, srt_sockets: &[u32]| {
            Arc::new(Notes { name, talks_to: Mutex::default(), srt_sockets: srt_sockets.to_vec(), seen: seen.clone() })
        };
        let (host, viewer) = (link("host", &[]), link("viewer", &[77]));
        let handles = [(PeerRole::Host, host.clone()), (PeerRole::Viewer, viewer.clone())].map(|(role, events)| {
            let handle = LinkHandle::new(role);
            handle.connect(Arc::downgrade(&(events as Arc<dyn LinkEvents>)));
            (WanSocket::shared(at, &handle).unwrap(), handle)
        });
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let from = peer.local_addr().unwrap();
        // the packet is read before the next one goes out: one thread reads the socket
        let gets = |packet: &[u8], expected: &[&str]| {
            lock(&seen).clear();
            peer.send_to(packet, at).unwrap();
            peer.send_to(&side_channel::build(&[1; 16], b"end").unwrap(), at).unwrap();
            assert!(wait_for(|| lock(&seen).iter().any(|line| line == "viewer: side 3")), "{:?}", lock(&seen));
            let lines: Vec<String> = lock(&seen).iter().filter(|line| !line.ends_with("side 3")).cloned().collect();
            assert_eq!(lines, expected);
        };

        // these name their session: each link looks for itself
        let punch = control_packet::build(control_packet::ControlType::Punch, PeerRole::Viewer, &[1; 16], 1, 0, &[0; 32]);
        gets(&punch, &["host: control", "viewer: control"]);
        gets(&side_channel::build(&[1; 16], b"hello").unwrap(), &["host: side 5", "viewer: side 5"]);

        // SRT from a stranger is nobody's; from an address one link talks to, it is that link's whatever it says
        gets(&srt(77, 100), &[]);
        lock(&viewer.talks_to).push(from);
        gets(&srt(5, 100), &["viewer: data 100"]);
        lock(&viewer.talks_to).clear();
        lock(&host.talks_to).push(from);
        gets(&srt(77, 100), &["host: data 100"]);

        // both talk to it: the player's own packets are the viewer's, a new caller (0) and all others the host's
        lock(&viewer.talks_to).push(from);
        gets(&srt(77, 100), &["viewer: data 100"]);
        gets(&srt(0, 100), &["host: data 100"]);
        gets(&srt(5, 100), &["host: data 100"]);
        gets(b"short", &["host: data 5"]);

        // the host's link closes: what is left is the viewer's
        let [(socket, host_handle), (_, viewer_handle)] = &handles;
        host_handle.dispose();
        socket.leave(host_handle);
        gets(&srt(5, 100), &["viewer: data 100"]);
        socket.leave(viewer_handle);
    }

    #[test]
    fn two_links_may_ask_the_echo_at_the_same_time() {
        let echo = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server = echo.local_addr().unwrap();
        let answering = thread::spawn(move || {
            // both requests are here before either is answered, the later one first; each gets a port of its own
            let mut asked: Vec<(Nonce, SocketAddr)> = Vec::new();
            let mut buffer = [0u8; 256];
            while asked.len() < 2 {
                let (n, from) = echo.recv_from(&mut buffer).unwrap();
                let nonce: Nonce = buffer[8..n].try_into().unwrap();
                if !asked.iter().any(|(known, _)| *known == nonce) {
                    asked.push((nonce, from));
                }
            }
            for (i, (nonce, from)) in asked.iter().enumerate().rev() {
                let seen = SocketAddr::from(([203, 0, 113, 7], 40000 + i as u16));
                echo.send_to(&echo_protocol::build_reply(nonce, seen), from).unwrap();
            }
        });
        let link = LinkHandle::new(PeerRole::Host);
        let socket = WanSocket::own(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), "test-echo", None, Some(&link)).unwrap();
        assert!(socket.mapping().is_none());
        let (a, b) = thread::scope(|scope| {
            let ask = || socket.ask_echo(server, Duration::from_secs(3), || false).expect("answered").port();
            let (a, b) = (scope.spawn(ask), scope.spawn(ask));
            (a.join().unwrap(), b.join().unwrap())
        });
        answering.join().unwrap();
        assert_eq!([a.min(b), a.max(b)], [40000, 40001]);
        let mapping = socket.mapping().unwrap();
        assert!(mapping.echo == server && (mapping.seen.port() == a || mapping.seen.port() == b));
        socket.leave(&link);
    }

    #[test]
    fn a_lost_echo_request_is_repeated_and_a_wait_can_be_given_up() {
        let echo = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server = echo.local_addr().unwrap();
        let link = LinkHandle::new(PeerRole::Viewer);
        let socket = WanSocket::own(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), "test-echo", None, Some(&link)).unwrap();
        let answering = thread::spawn(move || {
            let mut buffer = [0u8; 256];
            for _ in 0..4 {
                echo.recv_from(&mut buffer).unwrap(); // four are lost on the way
            }
            let (n, from) = echo.recv_from(&mut buffer).unwrap();
            let nonce: Nonce = buffer[8..n].try_into().unwrap();
            echo.send_to(&echo_protocol::build_reply(&nonce, from), from).unwrap();
            echo
        });
        assert_eq!(socket.ask_echo(server, Duration::from_millis(1500), || false), Some(socket.local_addr()));
        let first = socket.mapping().unwrap();
        let echo = answering.join().unwrap();
        thread::sleep(Duration::from_millis(20));
        let answer_as = |seen: SocketAddr| {
            let mut buffer = [0u8; 256];
            thread::scope(|scope| {
                scope.spawn(|| {
                    let (n, from) = echo.recv_from(&mut buffer).unwrap();
                    echo.send_to(&echo_protocol::build_reply(&buffer[8..n].try_into().unwrap(), seen), from).unwrap();
                });
                assert_eq!(socket.ask_echo(server, Duration::from_millis(1500), || false), Some(seen));
            });
            socket.mapping().unwrap()
        };
        let same = answer_as(socket.local_addr());
        assert!(same.since == first.since && same.latest > first.latest, "the same port as before");
        let other = answer_as("203.0.113.7:40000".parse().unwrap());
        assert!(other.since > same.latest && other.since == other.latest, "the router has given it another one");

        let begun = Instant::now();
        assert_eq!(socket.ask_echo(server, Duration::from_secs(20), || begun.elapsed() > Duration::from_millis(300)), None);
        assert!(begun.elapsed() < Duration::from_secs(3), "{:?}", begun.elapsed());
        assert_eq!(socket.ask_echo("[::1]:9".parse().unwrap(), Duration::from_secs(20), || false), None, "the other family");
        socket.leave(&link);
    }
}
