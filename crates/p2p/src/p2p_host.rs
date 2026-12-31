//! Streaming to the group (sender side): advertises this host every 10 s, answers join requests, starts one
//! remux child per viewer fed from the shared encoder output, and lets [`HostLink`] punch through to each
//! viewer. Viewers come and go without touching the encoder.
//!
//! With an admission hook ([`P2pHostOptions::admit`]) a join waits until the app lets it in or refuses it
//! (docs/design.md §8.10): the app checks its rules for that device, may ask its user, and starts the encoder
//! first when this host only streams on request.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use hdrcast_core::group::device::{self, DeviceKey, Exchange, VerifiedDevice};
use hdrcast_core::group::now_ms;
use hdrcast_core::messages::{self, JoinAnswer, JoinRequest};
use hdrcast_core::{endpoint, GroupConfig, GroupKeys, LiveRecord, ProcessJob, SignedEnvelope};

use crate::cancel::CancelToken;
use crate::echo_protocol;
use crate::host_link::{HostLink, HostSessionInfo, HostSideHandler};
use crate::srt_monitor::SrtStats;
use crate::link_base::{self, LinkAddresses, SOURCE_ECHO, SOURCE_ROUTER};
use crate::p2p_diagnostics;
use crate::peer_session::{LinkState, ENDED_FOR_GOOD};
use crate::remux_child::RemuxChild;
use crate::signaling_client::{SignalingClient, SignalingError};
use crate::ts_fan_out::TsFanOut;
use crate::upnp::{PortMappingOptions, PortMappingState, RouterPortMapping};
use crate::util::{lock, round_half_even, Callbacks, LogFn, Worker};
use crate::StartError;

#[derive(Clone)]
pub struct P2pHostOptions {
    pub group: GroupConfig,
    pub ffmpeg_path: OsString,
    pub bitrate_bps: u64,
    pub codec: String,
    pub max_viewers: u32,
    pub job: Option<Arc<ProcessJob>>,
    /// `None` = detect this PC's stable IPv6 and LAN IPv4.
    pub addresses: Option<LinkAddresses>,
    /// Ask the signaling server's UDP echo for the public IPv4 mapping (the extra IPv4 attempt).
    pub discover_public_ipv4: bool,
    pub echo_port: u16,
    /// Recheck the mapping on a heartbeat after this long, even after a successful reply.
    pub echo_interval_ms: u64,
    pub heartbeat_ms: u64,
    /// Forward the IPv4 port on the router (UPnP) while live, so viewers whose routers change ports get in.
    pub map_router_port: bool,
    /// `None` = the real router (tests point it at a stand-in).
    pub router_mapping: Option<PortMappingOptions>,
    /// The IPv4 port (UDP) the router forwards to this PC because its owner set that up by hand; 0 = none, any
    /// free port (docs/network.md §1.1). When the host gets this port, the router is not asked (UPnP), the
    /// forward counts as there (only the firewall can still close the port: "open4"), and the public IPv4 with
    /// this port is advertised. When the port is taken (another program has it, or Windows reserves it), the
    /// host takes any free port and works as without it.
    pub fixed_ipv4_port: u16,
    /// Whether the firewall lets unsolicited UDP reach this program: `Some(true)` (a rule, or no firewall),
    /// `Some(false)`, or `None` (unknown). Supplied by the app, which owns the Windows Firewall check.
    pub inbound_allowed: Option<Arc<dyn Fn() -> Option<bool> + Send + Sync>>,
    /// Whether this host offers remote control right now (docs/design.md §8.9). Asked at every heartbeat; the
    /// answer goes into the live record as "rc". `None` = never.
    pub offer_remote_control: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// This computer's device key: advertised in the live record ("dk"), signs every answer, and lets a viewer
    /// that signed its join agree on a remote-control key with this host (docs/design.md §8.10).
    pub device: Option<Arc<DeviceKey>>,
    /// Who decides about each join. `None` = everyone is let in at once (as before 0.3.1). Otherwise every join
    /// that passes the checks is handed over as a [`JoinTicket`] and waits for [`P2pHost::admit`] or
    /// [`P2pHost::refuse`] (on a thread of the caller's choosing; the hook itself must return at once).
    pub admit: Option<AdmitFn>,
    /// Whether this host streams on request rather than broadcasting ("od" in the live record). Asked at every
    /// heartbeat. `None` = a broadcast.
    pub on_demand: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Whether this host takes keyframe requests on the side channel ("kf" in the live record, docs/design.md
    /// §8.12). Asked at every heartbeat. `None` = never.
    pub offer_keyframes: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Whether this host offers control mode, the low-latency stream for remote control ("ll" in the live record,
    /// docs/design.md §11). Asked at every heartbeat and for every join that asks for it. `None` = never.
    pub offer_low_latency: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// This host takes requests for a lower bitrate on the side channel ("br" in the live record, docs/design.md
    /// §8.13). Whether they count is the app's to say in its answers.
    pub bitrate_requests: bool,
}

/// What a side datagram is for. Each use has its own flag in the live record and the join, and nothing goes to
/// a peer that did not announce the use: an older one would take the datagram for SRT (docs/design.md §8.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideUse {
    /// Remote control ("rc").
    RemoteControl,
    /// Keyframe requests and their answers ("kf").
    Keyframes,
    /// Control mode's stream, its requests and answers ("ll").
    LowLatency,
    /// Requests for a lower bitrate and their answers ("br").
    Bitrate,
}

/// Something that happened to one viewer's stream, for whoever drives the encoder (docs/design.md §8.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamEvent {
    /// Its SRT stream started (it joined, or its player connected again): the picture begins at a keyframe.
    Started,
    /// Its queue in the fan-out overflowed after its stream had started: it lost half a second of the stream.
    QueueCleared,
}

type StreamEventFn = Arc<dyn Fn(&str, StreamEvent) + Send + Sync>;

/// Receives each join waiting to be let in (see [`P2pHostOptions::admit`]).
pub type AdmitFn = Arc<dyn Fn(JoinTicket) + Send + Sync>;

/// A join waiting for the app's decision.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinTicket {
    pub sid: String,
    /// The peer id the viewer gave. Anyone in the group could have written it: trust [`device_key`](Self::device_key).
    pub viewer_id: String,
    pub name: String,
    /// The viewer's device key when the join was signed and the signature holds (docs/design.md §8.10); `None`
    /// for a viewer older than 0.3.1.
    pub device_key: Option<String>,
    /// The join asked for remote control ("rc"), which also means the viewer speaks the side channel.
    pub wants_control: bool,
    /// The join said "kf": the viewer asks for keyframes and understands the answers (docs/design.md §8.12).
    pub wants_keyframes: bool,
    /// The join said "ll": control mode, the low-latency stream instead of SRT (docs/design.md §11).
    pub low_latency: bool,
    /// The join's "br": the most the viewer wants the stream to carry, kbit/s (0: the host's setting); `None` for a
    /// viewer that does not ask for a lower bitrate (docs/design.md §8.13).
    pub bitrate_kbps: Option<u32>,
    pub latency_ms: i32,
    pub overhead_percent: i32,
}

impl Default for P2pHostOptions {
    fn default() -> Self {
        P2pHostOptions {
            group: GroupConfig::default(),
            ffmpeg_path: OsString::from("ffmpeg"),
            bitrate_bps: 40_000_000,
            codec: "hevc".to_string(),
            max_viewers: 4,
            job: None,
            addresses: None,
            discover_public_ipv4: true,
            echo_port: echo_protocol::DEFAULT_PORT,
            echo_interval_ms: 30_000,
            heartbeat_ms: 10_000,
            map_router_port: true,
            router_mapping: None,
            fixed_ipv4_port: 0,
            inbound_allowed: None,
            offer_remote_control: None,
            device: None,
            admit: None,
            on_demand: None,
            offer_keyframes: None,
            offer_low_latency: None,
            bitrate_requests: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViewerState {
    Connecting = 0,
    Watching = 1,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewerInfo {
    pub sid: String,
    pub name: String,
    pub state: ViewerState,
    pub path: String,
    pub ipv6: bool,
    pub rtt_ms: f64,
    pub joined_utc: SystemTime,
    pub latency_ms: i32,
    pub overhead_percent: i32,
    /// The viewer's join asked for remote control ("rc"): it speaks the side channel (docs/design.md §8.9).
    pub wants_control: bool,
    /// The viewer's join said "kf": it asks for keyframes (docs/design.md §8.12).
    pub wants_keyframes: bool,
    /// The viewer is in control mode: no SRT, the host's side datagrams are its stream (docs/design.md §11).
    pub low_latency: bool,
    /// The viewer's join said "br": it asks for a lower bitrate and understands the answers (docs/design.md §8.13).
    pub bitrate_requests: bool,
    pub viewer_id: String,
    /// The viewer's device key, when its join was signed (docs/design.md §8.10).
    pub device_key: Option<String>,
    /// What the SRT packets on the viewer's path say about it (docs/design.md §8.11); `None` before it has a path.
    pub srt: Option<SrtStats>,
    /// Times this viewer's remux child fell so far behind that its queue in the fan-out was emptied (half a
    /// second of the stream each time, before SRT ever saw it).
    pub queue_clears: u32,
}

/// A viewer whose session ended, as [`P2pHost::take_departures`] hands it over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Departure {
    pub sid: String,
    /// The viewer is not coming back: its BYE said so ([`ENDED_FOR_GOOD`], 0.3.17 on), or this host disconnected
    /// it ([`P2pHost::kick`]). False when it may well be back soon: it joins again (with a new delay, say), its path
    /// broke or never came up, or it is older and its BYE cannot say; and when this host stopped, keeping nothing.
    pub for_good: bool,
}

/// Departures kept for [`P2pHost::take_departures`] at most (the oldest go first).
const MAX_DEPARTURES: usize = 64;

pub struct P2pHost {
    inner: Arc<Inner>,
}

struct Viewer {
    sid: String,
    name: String,
    candidates: Vec<String>,
    info: Mutex<ViewerInfo>,
    child: Mutex<ChildSlot>,
    ended: AtomicBool,
    /// This host disconnected it ([`P2pHost::kick`]).
    kicked: AtomicBool,
    /// Its SRT stream has started (see [`StreamEvent`]).
    streaming: AtomicBool,
    /// The remote-control key agreed with this viewer's device; `None` = the group-derived one.
    control_key: Option<[u8; 32]>,
}

/// A join handed to the admission hook and not decided yet.
struct PendingJoin {
    join: JoinRequest,
    device: Option<VerifiedDevice>,
    since: Instant,
}

#[derive(Default)]
struct ChildSlot {
    child: Option<Arc<RemuxChild>>,
    /// Which child the slot holds (or held last): an exit is only acted on by the child it belongs to.
    id: u64,
    port: u16,
    /// The video bitrate its SRT connection was set up for (the pacing, `RemuxChild::wire_bps`).
    sized_bps: u64,
    restarts: RestartLimiter,
}

/// A viewer's remux child may exit (its SRT connection ended) and be replaced six times within a minute; the
/// seventh exit in that minute means something is wrong, and the viewer is ended instead.
#[derive(Default)]
struct RestartLimiter {
    exits: VecDeque<Instant>,
}

impl RestartLimiter {
    /// Notes an exit at `now`; true = start another child.
    fn allow(&mut self, now: Instant) -> bool {
        while self.exits.front().is_some_and(|at| now.saturating_duration_since(*at) > Duration::from_secs(60)) {
            self.exits.pop_front();
        }
        self.exits.push_back(now);
        self.exits.len() <= P2pHost::MAX_CHILD_RESTARTS_PER_MINUTE
    }
}

/// The socket and its router forward must change together. A new pair can be probed while the old one
/// still serves joins. The heartbeat thread alone probes and publishes replacements.
struct HostNetwork {
    link: HostLink,
    router: Option<Arc<RouterPortMapping>>,
    automatic_port: bool,
}

impl HostNetwork {
    fn stop(&self) {
        self.link.dispose();
        if let Some(router) = &self.router {
            router.dispose();
        }
    }

    fn can_rebind(&self) -> bool {
        self.automatic_port && self.link.has_ipv4()
            && self.router.as_ref().is_none_or(|router| matches!(router.state(), PortMappingState::NoRouter | PortMappingState::Refused))
    }
}

#[derive(Default)]
struct EchoCheck {
    next: Option<Instant>,
    last: Option<SocketAddr>,
    failing: bool,
}

#[derive(Default)]
struct Recovery {
    recheck: bool,
    last_timeout: Option<Instant>,
    rebind: bool,
    last_attempt: Option<Instant>,
}

impl Recovery {
    const WINDOW: Duration = Duration::from_secs(90);
    const COOLDOWN: Duration = Duration::from_secs(60);

    fn timeout(&mut self, now: Instant) {
        self.rebind = self.last_timeout.is_some_and(|last| now.duration_since(last) <= Self::WINDOW);
        self.last_timeout = Some(now);
    }

    fn reset_streak(&mut self) {
        self.recheck = false;
        self.last_timeout = None;
        self.rebind = false;
    }

    fn ready(&self, now: Instant) -> bool {
        self.rebind && self.last_timeout.is_some_and(|last| now.duration_since(last) <= Self::WINDOW)
            && self.last_attempt.is_none_or(|last| now.duration_since(last) >= Self::COOLDOWN)
    }
}

struct State {
    network: Option<Arc<HostNetwork>>,
    recovery: Recovery,
    viewers: HashMap<String, Arc<Viewer>>,
    pending: HashMap<String, PendingJoin>,
    seen_sids: HashMap<String, Instant>,
    status: String,
    /// Viewers whose session ended since [`P2pHost::take_departures`] was called last.
    departures: VecDeque<Departure>,
}

impl State {
    fn ready_to_rebind(&self, network: &Arc<HostNetwork>, now: Instant) -> bool {
        self.recovery.ready(now) && self.viewers.is_empty() && self.pending.is_empty()
            && self.network.as_ref().is_some_and(|current| Arc::ptr_eq(current, network)) && network.can_rebind()
    }
}

struct Inner {
    o: P2pHostOptions,
    log: LogFn,
    ts: Mutex<Option<Box<dyn Read + Send>>>,
    state: Mutex<State>,
    cancel: CancelToken,
    started: AtomicBool,
    stopped: AtomicBool,
    announced: AtomicBool,
    /// Set to send the next heartbeat now instead of at its time.
    announce_soon: AtomicBool,
    since_ms: AtomicI64,
    next_child: AtomicU64,
    /// The stream's bitrate and the viewer limit: start from the options, changeable while running.
    bitrate_bps: AtomicU64,
    max_viewers: AtomicU32,
    /// The ffmpeg each viewer's remux child runs: from the options, changeable while running.
    ffmpeg_path: Mutex<OsString>,
    keys: OnceLock<GroupKeys>,
    signal: OnceLock<SignalingClient>,
    fan: OnceLock<TsFanOut>,
    threads: Mutex<Vec<Worker>>,
    changed: Callbacks<dyn Fn() + Send + Sync>,
    input_ended: Callbacks<dyn Fn() + Send + Sync>,
    side_handler: Mutex<Option<HostSideHandler>>,
    stream_event: Mutex<Option<StreamEventFn>>,
}

impl P2pHost {
    pub const MAX_CHILD_RESTARTS_PER_MINUTE: usize = 6;
    /// A join the admission hook never decided about is refused after this long (viewers wait a minute).
    pub const PENDING_LIMIT: Duration = Duration::from_secs(90);

    /// `ts_input`: the encoder's MPEG-TS (normally a [`SwitchableStream`](crate::SwitchableStream), so a
    /// restarted encoder is spliced in). [`stop`](Self::stop) cannot close it: whoever owns the other end does
    /// (close the `SwitchableStream` after stopping, as the apps always did).
    pub fn new(options: P2pHostOptions, ts_input: Box<dyn Read + Send>, log: impl Fn(&str) + Send + Sync + 'static) -> P2pHost {
        let (bitrate_bps, max_viewers, ffmpeg_path) = (options.bitrate_bps, options.max_viewers, options.ffmpeg_path.clone());
        P2pHost {
            inner: Arc::new(Inner {
                o: options,
                log: Arc::new(log),
                ts: Mutex::new(Some(ts_input)),
                state: Mutex::new(State {
                    network: None,
                    recovery: Recovery::default(),
                    viewers: HashMap::new(),
                    pending: HashMap::new(),
                    seen_sids: HashMap::new(),
                    status: "Starting".to_string(),
                    departures: VecDeque::new(),
                }),
                cancel: CancelToken::new(),
                started: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                announced: AtomicBool::new(false),
                announce_soon: AtomicBool::new(false),
                since_ms: AtomicI64::new(0),
                next_child: AtomicU64::new(0),
                bitrate_bps: AtomicU64::new(bitrate_bps),
                max_viewers: AtomicU32::new(max_viewers),
                ffmpeg_path: Mutex::new(ffmpeg_path),
                keys: OnceLock::new(),
                signal: OnceLock::new(),
                fan: OnceLock::new(),
                threads: Mutex::new(Vec::new()),
                changed: Callbacks::new(),
                input_ended: Callbacks::new(),
                side_handler: Mutex::new(None),
                stream_event: Mutex::new(None),
            }),
        }
    }

    /// The viewer list or the status line changed (called on a background thread).
    pub fn on_changed(&self, handler: impl Fn() + Send + Sync + 'static) {
        self.inner.changed.add(Arc::new(handler));
    }

    /// The encoder's stream ended.
    pub fn on_input_ended(&self, handler: impl Fn() + Send + Sync + 'static) {
        self.inner.input_ended.add(Arc::new(handler));
    }

    pub fn status(&self) -> String {
        lock(&self.inner.state).status.clone()
    }

    pub fn candidates(&self) -> Vec<String> {
        self.inner.link_candidates()
    }

    pub fn has_ipv6(&self) -> bool {
        self.inner.has_ipv6()
    }

    /// The router forward of the IPv4 port (`None` when not asked for, when the port is forwarded by hand, or
    /// before [`start`](Self::start)).
    pub fn router_mapping(&self) -> Option<Arc<RouterPortMapping>> {
        self.inner.network()?.router.clone()
    }

    /// The port of the IPv4 socket (`None` before [`start`](Self::start), or without IPv4).
    pub fn ipv4_port(&self) -> Option<u16> {
        self.inner.network()?.link.ipv4_port()
    }

    /// The port forwarded by hand ([`P2pHostOptions::fixed_ipv4_port`]) when the IPv4 socket got it; `None`
    /// when none was asked for, when it was taken, or before [`start`](Self::start).
    pub fn forwarded_port(&self) -> Option<u16> {
        self.inner.forwarded_port()
    }

    /// Viewers can reach the IPv4 port from any address and port: the router forwards it (or there is no router)
    /// and the firewall lets it in. `None` while that is still being found out. Advertised as "open4". For a port
    /// forwarded by hand ([`forwarded_port`](Self::forwarded_port)) it is the firewall's answer alone.
    pub fn ipv4_open(&self) -> Option<bool> {
        self.inner.ipv4_open()
    }

    /// Who is watching or connecting, oldest first.
    pub fn viewers(&self) -> Vec<ViewerInfo> {
        self.inner.viewers()
    }

    /// The viewers whose session ended since the last call, oldest first, and whether they are gone for good.
    pub fn take_departures(&self) -> Vec<Departure> {
        lock(&self.inner.state).departures.drain(..).collect()
    }

    /// Upload this stream needs right now: bitrate × viewers × (1 + each viewer's SRT overhead).
    pub fn upload_mbps(&self) -> f64 {
        let bitrate = self.inner.bitrate_bps() as f64 / 1e6;
        self.inner.viewers().iter().map(|v| bitrate * (1.0 + f64::from(v.overhead_percent) / 100.0)).sum()
    }

    /// New settings for the stream: the bitrate (sizes the viewers' SRT connections and goes into the live record)
    /// and how many may watch at once. Viewers already watching keep what they started with, except a connection
    /// set up for less than the new bitrate: that one starts again (see [`Inner::resize_legs`]).
    pub fn set_stream(&self, bitrate_bps: u64, max_viewers: u32) {
        let old = (self.inner.bitrate_bps.swap(bitrate_bps, Ordering::AcqRel), self.inner.max_viewers.swap(max_viewers, Ordering::AcqRel));
        if old != (bitrate_bps, max_viewers) {
            self.announce_now();
        }
        if bitrate_bps > old.0 {
            self.inner.resize_legs(bitrate_bps);
        }
    }

    /// Sends the next heartbeat now (the live record changed: on request or broadcasting, remote control).
    pub fn announce_now(&self) {
        self.inner.announce_soon.store(true, Ordering::Release);
    }

    /// The ffmpeg that viewers' remux children run from now on.
    pub fn set_ffmpeg_path(&self, path: OsString) {
        *lock(&self.inner.ffmpeg_path) = path;
    }

    /// Bytes of the encoder's stream read so far (0 before [`start`](Self::start)): it grows while the encoder
    /// delivers.
    pub fn stream_bytes(&self) -> u64 {
        self.inner.fan.get().map_or(0, TsFanOut::bytes_in)
    }

    /// The joins handed to the admission hook that are not decided yet, oldest first.
    pub fn pending(&self) -> Vec<JoinTicket> {
        let state = lock(&self.inner.state);
        let mut list: Vec<(&PendingJoin, JoinTicket)> = state.pending.values().map(|p| (p, ticket_of(p))).collect();
        list.sort_by_key(|(p, _)| p.since);
        list.into_iter().map(|(_, t)| t).collect()
    }

    /// Lets a waiting join in: starts its remux child, punches towards it and answers yes. Fails (and answers
    /// no, with why) when this host stopped or is full meanwhile, or the viewer could not be served. Returns
    /// the remote-control key agreed with the viewer's device, `None` when the session uses the group's.
    pub fn admit(&self, sid: &str) -> Result<Option<[u8; 32]>, String> {
        self.inner.admit(sid)
    }

    /// Refuses a waiting join (`reason`: one of the `JoinAnswer::REASON_*`). False when it was no longer waiting.
    pub fn refuse(&self, sid: &str, reason: &str) -> bool {
        self.refuse_for(sid, reason, 0)
    }

    /// [`P2pHost::refuse`], telling the viewer it may ask again in `wait_s` seconds (0: not said). Viewers before
    /// 0.3.17 do not read it.
    pub fn refuse_for(&self, sid: &str, reason: &str, wait_s: u32) -> bool {
        let Some(pending) = lock(&self.inner.state).pending.remove(sid) else { return false };
        let exchange = pending.device.as_ref().map_or("", |d| d.exchange.as_str()).to_string();
        self.inner.refuse_waiting(sid, reason, wait_s, &exchange);
        true
    }

    /// Ends one viewer's session (BYE): "disconnect" in the viewer list.
    pub fn kick(&self, sid: &str, reason: &str) {
        if let Some(viewer) = lock(&self.inner.state).viewers.get(sid) {
            viewer.kicked.store(true, Ordering::Release);
        }
        if let Some(network) = self.inner.network() {
            network.link.remove_session(sid, reason);
        }
    }

    /// The remote-control key agreed with the device of the viewer in session `sid`; `None` when that viewer
    /// did not sign its join (use the group-derived `GroupKeys::control_key`) or is gone.
    pub fn control_key(&self, sid: &str) -> Option<[u8; 32]> {
        lock(&self.inner.state).viewers.get(sid).and_then(|v| v.control_key)
    }

    pub fn upload_mbps_for(bitrate_bps: u64, viewers: u32, overhead_percent: i32) -> f64 {
        bitrate_bps as f64 / 1e6 * f64::from(viewers) * (1.0 + f64::from(overhead_percent) / 100.0)
    }

    /// Goes live: opens the sockets, asks the router, starts announcing and answering joins.
    pub fn start(&self) -> Result<(), StartError> {
        self.inner.start()
    }

    /// Goes offline: tells the server and every viewer, stops all remux children. Also done when dropped.
    pub fn stop(&self) {
        self.inner.stop();
    }

    /// Who gets what viewers send on the side channel: (session id, payload), on a network thread
    /// (docs/design.md §8.9). May be set before or after [`start`](Self::start); replaces the previous handler.
    pub fn set_side_handler(&self, handler: HostSideHandler) {
        *lock(&self.inner.side_handler) = Some(handler);
    }

    /// Sends `payload` (1..=1200 bytes) to one viewer on the side channel, for remote control. False when that
    /// viewer's join did not ask for remote control (it may be a 0.2.4 viewer, which would hand the datagram to
    /// mpv), when its session is not connected, or when the payload is out of range.
    pub fn send_side(&self, sid: &str, payload: &[u8]) -> bool {
        self.send_side_for(sid, SideUse::RemoteControl, payload)
    }

    /// [`send_side`](Self::send_side) for `purpose`: only to a viewer whose join announced that use.
    pub fn send_side_for(&self, sid: &str, purpose: SideUse, payload: &[u8]) -> bool {
        let Some(viewer) = lock(&self.inner.state).viewers.get(sid).cloned() else { return false };
        if !self.announced(&viewer, purpose) {
            return false;
        }
        self.inner.network().is_some_and(|net| net.link.send_side(sid, payload))
    }

    /// Sends a run of control mode's datagrams (a picture's shards) to a viewer in control mode; how many went.
    pub fn send_low_latency<'a>(&self, sid: &str, payloads: impl IntoIterator<Item = &'a [u8]>) -> usize {
        let Some(viewer) = lock(&self.inner.state).viewers.get(sid).cloned() else { return 0 };
        if !self.announced(&viewer, SideUse::LowLatency) {
            return 0;
        }
        self.inner.network().map_or(0, |net| net.link.send_side_many(sid, payloads))
    }

    /// The viewer is still served and its join announced `purpose`.
    fn announced(&self, viewer: &Viewer, purpose: SideUse) -> bool {
        let info = lock(&viewer.info);
        let announced = match purpose {
            SideUse::RemoteControl => info.wants_control,
            SideUse::Keyframes => info.wants_keyframes,
            SideUse::LowLatency => info.low_latency,
            SideUse::Bitrate => info.bitrate_requests,
        };
        announced && !viewer.ended.load(Ordering::Acquire)
    }

    /// Who is told what happens to each viewer's stream ([`StreamEvent`]), on a network or fan-out thread (keep
    /// it short). May be set before or after [`start`](Self::start); replaces the previous handler.
    pub fn on_stream_event(&self, handler: impl Fn(&str, StreamEvent) + Send + Sync + 'static) {
        *lock(&self.inner.stream_event) = Some(Arc::new(handler));
    }
}

impl Drop for P2pHost {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Inner {
    fn network(&self) -> Option<Arc<HostNetwork>> {
        lock(&self.state).network.clone()
    }

    fn open_network(self: &Arc<Self>, keys: &GroupKeys) -> io::Result<Arc<HostNetwork>> {
        let mut addresses = self.o.addresses.clone().unwrap_or_else(LinkAddresses::detect);
        if self.o.fixed_ipv4_port != 0 {
            addresses.ipv4_port = self.o.fixed_ipv4_port;
        }
        let link = HostLink::new(keys, &addresses)?;
        let weak = Arc::downgrade(self);
        link.on_session_changed({
            let weak = weak.clone();
            move |info| {
                if let Some(host) = weak.upgrade() {
                    host.on_session_changed(info);
                }
            }
        });
        link.set_side_handler({
            let weak = weak.clone();
            Arc::new(move |sid, payload| {
                let handler = weak.upgrade().and_then(|host| lock(&host.side_handler).clone());
                if let Some(handler) = handler {
                    handler(sid, payload);
                }
            })
        });
        link.on_stream_started({
            let weak = weak.clone();
            Arc::new(move |sid| {
                if let Some(host) = weak.upgrade() {
                    host.on_stream_started(sid);
                }
            })
        });
        let ipv4_port = link.ipv4_port();
        let fixed = self.o.fixed_ipv4_port;
        let forwarded = fixed != 0 && ipv4_port == Some(fixed);
        if forwarded {
            (self.log)(&format!(
                "[p2p] fixed port: UDP {fixed}; the router must forward it to this PC{} (set up by hand, so UPnP is not asked)",
                addresses.ipv4_advertise.map(|lan| format!(" ({lan})")).unwrap_or_default()
            ));
        } else if let (true, Some(port)) = (fixed != 0, ipv4_port) {
            (self.log)(&format!(
                "[p2p] fixed port: UDP {fixed} could not be used ({}), so this time it is UDP {port}{}. Is another program on that port? \
                 Pick another one in Settings.",
                link.ipv4_port_error().unwrap_or_else(|| "taken".to_string()),
                if self.o.map_router_port { " and the router is asked as usual (UPnP)" } else { "" }
            ));
        }
        let router = if let (true, false, Some(port)) = (self.o.map_router_port, forwarded, ipv4_port) {
            let router = RouterPortMapping::new(port, self.o.router_mapping.clone(), self.log.clone());
            router.on_changed({
                let weak = weak.clone();
                move || {
                    if let Some(host) = weak.upgrade() {
                        host.on_router_changed();
                    }
                }
            });
            Some(Arc::new(router))
        } else {
            None
        };
        Ok(Arc::new(HostNetwork { link, router, automatic_port: addresses.ipv4_port == 0 }))
    }

    fn start(self: &Arc<Self>) -> Result<(), StartError> {
        if self.started.swap(true, Ordering::AcqRel) {
            return Err(StartError::AlreadyStarted);
        }
        let g = &self.o.group;
        let keys = g.keys()?;
        let signal = SignalingClient::for_group(g)?;
        let network = self.open_network(&keys)?;
        let link = &network.link;
        let weak = Arc::downgrade(self);
        self.since_ms.store(now_ms(), Ordering::Relaxed);
        (self.log)(&format!("[p2p] candidates: {}{}", link.candidates().join(", "), if link.has_ipv6() { "" } else { "  (no IPv6 on this PC)" }));
        let _ = self.keys.set(keys);
        let _ = self.signal.set(signal);
        lock(&self.state).network = Some(network.clone());
        if let Some(router) = &network.router {
            router.start();
        }

        let input = lock(&self.ts).take().ok_or(StartError::AlreadyStarted)?;
        let fan = TsFanOut::new(input);
        fan.on_queue_cleared({
            let weak = weak.clone();
            move |sid| {
                if let Some(host) = weak.upgrade() {
                    host.on_queue_cleared(sid);
                }
            }
        });
        fan.on_input_ended({
            let weak = weak.clone();
            move || {
                if let Some(host) = weak.upgrade() {
                    if !host.stopped.load(Ordering::Acquire) {
                        (host.log)("[p2p] the encoder output ended");
                        host.input_ended.raise();
                    }
                }
            }
        });
        // A sink fails when its child's stdin closed: the child's exit handler does the restart.
        fan.start()?;
        let _ = self.fan.set(fan);

        let heartbeat = {
            let host = self.clone();
            Worker::spawn("p2p-heartbeat", move || host.heartbeat_loop())?
        };
        lock(&self.threads).push(heartbeat);
        let joins = {
            let host = self.clone();
            Worker::spawn("p2p-joins", move || host.join_loop())?
        };
        lock(&self.threads).push(joins);
        Ok(())
    }

    fn has_ipv6(&self) -> bool {
        self.network().is_some_and(|net| net.link.has_ipv6())
    }

    fn stream_event(&self, sid: &str, event: StreamEvent) {
        let handler = lock(&self.stream_event).clone();
        if let Some(handler) = handler {
            handler(sid, event);
        }
    }

    fn on_stream_started(&self, sid: &str) {
        let Some(viewer) = lock(&self.state).viewers.get(sid).cloned() else { return };
        viewer.streaming.store(true, Ordering::Release);
        self.stream_event(sid, StreamEvent::Started);
    }

    /// Only once the viewer's stream runs: before that its remux child waits for the player and does not read,
    /// so its queue overflows every half second without anybody missing anything.
    fn on_queue_cleared(&self, sid: &str) {
        let Some(viewer) = lock(&self.state).viewers.get(sid).cloned() else { return };
        if viewer.streaming.load(Ordering::Acquire) && !viewer.ended.load(Ordering::Acquire) {
            self.stream_event(sid, StreamEvent::QueueCleared);
        }
    }

    fn link_candidates(&self) -> Vec<String> {
        self.network().map(|net| net.link.candidates()).unwrap_or_default()
    }

    fn inbound_allowed(&self) -> Option<bool> {
        self.o.inbound_allowed.as_ref().and_then(|ask| ask())
    }

    /// The port forwarded by hand, when the IPv4 socket got it.
    fn forwarded_port(&self) -> Option<u16> {
        let fixed = self.o.fixed_ipv4_port;
        (fixed != 0 && self.network()?.link.ipv4_port() == Some(fixed)).then_some(fixed)
    }

    fn ipv4_open(&self) -> Option<bool> {
        if self.forwarded_port().is_some() {
            // nothing here can see a forward set up by hand: it counts as there, and only the firewall can say no
            return self.inbound_allowed();
        }
        let network = self.network()?;
        let router = network.router.as_ref()?;
        if matches!(router.state(), PortMappingState::Off | PortMappingState::Working) {
            return None;
        }
        let firewall = self.inbound_allowed();
        if !router.open() || firewall == Some(false) {
            return Some(false);
        }
        firewall
    }

    fn viewers(&self) -> Vec<ViewerInfo> {
        let viewers: Vec<Arc<Viewer>> = lock(&self.state).viewers.values().cloned().collect();
        let network = self.network();
        let mut list: Vec<ViewerInfo> = viewers
            .iter()
            .filter(|v| !v.ended.load(Ordering::Acquire))
            .map(|v| ViewerInfo {
                srt: network.as_ref().and_then(|net| net.link.srt_stats(&v.sid)),
                queue_clears: self.fan.get().and_then(|fan| fan.stats(&v.sid)).map_or(0, |(_, clears)| clears),
                ..lock(&v.info).clone()
            })
            .collect();
        list.sort_by_key(|v| v.joined_utc);
        list
    }

    fn on_router_changed(&self) {
        let Some(network) = self.network() else { return };
        let Some(router) = &network.router else { return };
        let candidate = router.external().filter(|_| router.open()).map(|external| endpoint::format(&SocketAddr::V4(external)));
        network.link.set_candidate(SOURCE_ROUTER, candidate);
        self.announce_soon.store(true, Ordering::Release);
        if self.announced.load(Ordering::Acquire) && !self.stopped.load(Ordering::Acquire) {
            self.set_status(self.describe_live());
        }
    }

    fn heartbeat_loop(self: &Arc<Self>) {
        let ct = &self.cancel;
        let (Some(signal), g) = (self.signal.get(), &self.o.group) else { return };
        let mut registered = false;
        let mut echo = EchoCheck::default();
        let mut failures: u32 = 0;
        while !ct.is_cancelled() {
            let beat = (|| {
                if self.o.discover_public_ipv4 {
                    self.refresh_network(&mut echo);
                }
                if ct.is_cancelled() {
                    return Err(SignalingError::Cancelled);
                }
                if !registered {
                    signal.register_group(ct)?;
                    registered = true;
                }
                signal.put_live(&g.peer_id, &self.seal_live(), ct)
            })();
            match beat {
                Ok(()) => {
                    if failures > 0 {
                        (self.log)("[p2p] signaling server reachable again");
                    }
                    failures = 0;
                    self.announced.store(true, Ordering::Release);
                    self.set_status(self.describe_live());
                    self.wait_for_next_beat();
                }
                Err(SignalingError::Cancelled) => return,
                Err(e) => {
                    if ct.is_cancelled() {
                        return;
                    }
                    if e.status() == 404 {
                        registered = false;
                    }
                    if e.status() == 409 {
                        self.set_status("This group's id is registered with a different key on the signaling server. Create a new group.".to_string());
                        (self.log)(&format!("[p2p] {e}"));
                        return;
                    }
                    failures += 1;
                    let delay = backoff_ms(failures);
                    if failures == 1 || failures % 10 == 0 {
                        (self.log)(&format!("[p2p] {e} - retrying"));
                    }
                    self.set_status(format!("Signaling server unreachable - retrying in {} s (viewers already watching are not affected)", delay / 1000));
                    ct.wait_ms(delay);
                }
            }
        }
    }

    /// Until the next heartbeat is due, or until [`P2pHost::announce_now`] asks for it (or the host stops).
    fn wait_for_next_beat(&self) {
        let due = Instant::now() + Duration::from_millis(self.o.heartbeat_ms);
        while !self.announce_soon.swap(false, Ordering::AcqRel) {
            let left = due.saturating_duration_since(Instant::now());
            if left.is_zero() || self.cancel.wait(left.min(Duration::from_millis(200))) {
                return;
            }
        }
    }

    fn bitrate_bps(&self) -> u64 {
        self.bitrate_bps.load(Ordering::Acquire)
    }

    /// The bitrate went up past what some viewers' SRT connections were set up for: SRT paces each one at its
    /// `inputbw` plus the viewer's overhead (`RemuxChild::wire_bps`), so the bigger stream would wait in its queue and
    /// be dropped there. Those connections start again, sized for the new rate. Their remux child's input is closed
    /// so that it ends its stream properly and the viewer's player notices at once (it reconnects within a few
    /// seconds); its exit starts the new child (`on_child_exited`). A lower bitrate fits the connections there are.
    fn resize_legs(self: &Arc<Self>, bitrate_bps: u64) {
        let Some(fan) = self.fan.get() else { return };
        let viewers: Vec<Arc<Viewer>> = lock(&self.state).viewers.values().cloned().collect();
        for viewer in viewers {
            let child = {
                let slot = lock(&viewer.child);
                slot.child.clone().filter(|_| slot.sized_bps < bitrate_bps)
            };
            let Some(child) = child else { continue };
            (self.log)(&format!(
                "[p2p] {}: the bitrate went up to {} Mbps, more than their connection was set up for: it starts again",
                viewer.name,
                round_half_even(bitrate_bps as f64 / 1e6)
            ));
            fan.remove_sink(&viewer.sid);
            child.finish();
            // one that does not end by itself is ended (its exit starts the new one all the same)
            let left = Arc::downgrade(&child);
            drop(child);
            let _ = std::thread::Builder::new().name("remux-resize".into()).spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                if let Some(child) = left.upgrade().filter(|c| !c.has_exited()) {
                    child.dispose();
                }
            });
        }
    }

    fn max_viewers(&self) -> u32 {
        self.max_viewers.load(Ordering::Acquire)
    }

    /// The same socket may get a different mapping after a period of inactivity. Probe before sealing
    /// the live record, and keep the last answer when a single echo is lost.
    fn refresh_network(self: &Arc<Self>, check: &mut EchoCheck) {
        let Some(network) = self.network().filter(|net| net.link.has_ipv4()) else { return };
        let now = Instant::now();
        let (force, rebind) = {
            let mut state = lock(&self.state);
            let force = std::mem::take(&mut state.recovery.recheck);
            (force, state.ready_to_rebind(&network, now))
        };
        if !force && !rebind && check.next.is_some_and(|at| now < at) {
            return;
        }
        let Some(signal) = self.signal.get() else { return };
        let result = match resolve_ipv4(&signal.host()) {
            Ok(Some(server)) => {
                let echo = SocketAddr::new(IpAddr::V4(server), self.o.echo_port);
                if rebind {
                    if let Some(mapped) = self.try_rebind(&network, echo) {
                        check.last = Some(mapped);
                        check.failing = false;
                        check.next = Some(Instant::now() + Duration::from_millis(self.o.echo_interval_ms));
                        return;
                    }
                    if self.cancel.is_cancelled() {
                        return;
                    }
                }
                network.link.ask_echo(echo, 1500, &self.cancel).ok_or_else(|| format!("no answer from the signaling server's UDP echo at {echo}"))
            }
            Ok(None) => Err("the signaling server has no IPv4 address".to_string()),
            Err(e) => Err(e.to_string()),
        };
        match result {
            Ok(mapped) => {
                if check.last != Some(mapped) {
                    self.set_mapping(&network.link, mapped);
                    let previous = check.last.map(|old| format!(" (was {old})")).unwrap_or_default();
                    (self.log)(&format!("[p2p] public IPv4 mapping: {mapped}{previous}"));
                } else if check.failing || force {
                    (self.log)(&format!("[p2p] public IPv4 mapping unchanged: {mapped}"));
                }
                check.last = Some(mapped);
                check.failing = false;
                check.next = Some(Instant::now() + Duration::from_millis(self.o.echo_interval_ms));
            }
            Err(_) if self.cancel.is_cancelled() => {}
            Err(why) => {
                if !check.failing {
                    let action = check.last.map_or_else(|| "no public IPv4 from echo".to_string(), |last| format!("keeping {last}"));
                    (self.log)(&format!("[p2p] public IPv4 check: {why}, {action}. Retrying every minute."));
                }
                check.failing = true;
                check.next = Some(Instant::now() + Duration::from_secs(60));
            }
        }
    }

    fn set_mapping(&self, link: &HostLink, mapped: SocketAddr) {
        let candidate = endpoint::format(&mapped);
        link.set_candidate(SOURCE_ECHO, Some(candidate.clone()));
        let port = self.o.fixed_ipv4_port;
        if port != 0 && link.ipv4_port() == Some(port) {
            // the forward set up by hand: from anywhere, this port of the public address reaches this PC
            let forwarded = endpoint::format(&SocketAddr::new(mapped.ip(), port));
            if forwarded != candidate {
                (self.log)(&format!("[p2p] the router sends this PC's packets out from another port: viewers also get {forwarded}, the port forwarded by hand"));
            }
            link.set_candidate(SOURCE_ROUTER, Some(forwarded));
        }
    }

    /// Probe a free port while the old one stays usable. Recheck under the join lock: another viewer
    /// may have joined or connected while we waited for the echo. Never dispose a link under that lock.
    fn try_rebind(self: &Arc<Self>, old: &Arc<HostNetwork>, echo: SocketAddr) -> Option<SocketAddr> {
        let keys = self.keys.get()?;
        let old_port = old.link.ipv4_port()?;
        let next = match self.open_network(keys) {
            Ok(next) => next,
            Err(e) => {
                lock(&self.state).recovery.last_attempt = Some(Instant::now());
                (self.log)(&format!("[p2p] could not open a new UDP port: {e}, keeping the old one"));
                return None;
            }
        };
        let new_port = next.link.ipv4_port()?;
        let Some(mapped) = next.link.ask_echo(echo, 1500, &self.cancel) else {
            lock(&self.state).recovery.last_attempt = Some(Instant::now());
            (self.log)("[p2p] UDP echo did not answer on the new port, keeping the old one");
            return None;
        };
        self.set_mapping(&next.link, mapped);
        {
            let mut state = lock(&self.state);
            let now = Instant::now();
            if self.stopped.load(Ordering::Acquire) || !state.ready_to_rebind(old, now) {
                return None;
            }
            state.network = Some(next.clone());
            state.recovery.reset_streak();
            state.recovery.last_attempt = Some(now);
        }
        if let Some(router) = &next.router {
            router.start();
        }
        (self.log)(&format!(
            "[p2p] repeated unanswered punches, changed UDP port {old_port} -> {new_port} while idle, public IPv4 mapping: {mapped}, candidates: {}",
            next.link.candidates().join(", ")
        ));
        old.stop();
        Some(mapped)
    }

    fn join_loop(self: &Arc<Self>) {
        let ct = &self.cancel;
        let Some(signal) = self.signal.get() else { return };
        let mut after: i64 = 0;
        let mut failures: u32 = 0;
        while !ct.is_cancelled() {
            self.expire_pending();
            match signal.poll_joins(&self.o.group.peer_id, after, 20, ct) {
                Ok((joins, next)) => {
                    after = next;
                    failures = 0;
                    for (_, envelope) in joins {
                        self.handle_join(&envelope);
                    }
                }
                Err(SignalingError::Cancelled) => return,
                Err(e) => {
                    if ct.is_cancelled() {
                        return;
                    }
                    // A restarted server numbers its mailboxes from 1 again; duplicates are dropped by session id.
                    if e.is_unreachable() {
                        after = 0;
                    }
                    failures += 1;
                    ct.wait_ms(if e.status() == 404 { 1000 } else { backoff_ms(failures) });
                }
            }
        }
    }

    fn handle_join(self: &Arc<Self>, envelope: &SignedEnvelope) {
        let g = &self.o.group;
        let Some(keys) = self.keys.get() else { return };
        let Some(payload) = envelope.try_open(keys, messages::KIND_JOIN, &g.group_id, &g.peer_id) else { return };
        let Some(join) = JoinRequest::from_payload(&payload) else { return };
        if (now_ms() - join.time_ms).abs() > 10 * 60 * 1000 {
            return;
        }
        let device = device::verify_join(&g.group_id, &g.peer_id, &join);
        let viewer_exchange = device.as_ref().map_or(String::new(), |d| d.exchange.clone());

        // The app may read the host's network while answering this callback.
        let low_latency_unavailable = join.low_latency && !self.offers_low_latency();
        let refusal = {
            let mut state = lock(&self.state);
            state.seen_sids.retain(|_, seen| seen.elapsed() <= Duration::from_secs(600));
            if state.seen_sids.contains_key(&join.session_id) {
                return;
            }
            state.seen_sids.insert(join.session_id.clone(), Instant::now());
            if self.stopped.load(Ordering::Acquire) {
                JoinAnswer::REASON_STOPPED
            } else if join.device.is_some() && device.is_none() {
                // signed, but not by the key it names (or not for this host): somebody posing as another computer
                JoinAnswer::REASON_DENIED
            } else if self.watching(&state) >= self.max_viewers() as usize {
                JoinAnswer::REASON_FULL
            } else if low_latency_unavailable {
                // control mode was switched off since the viewer read the live record: it tries again, without "ll"
                JoinAnswer::REASON_BUSY
            } else {
                ""
            }
        };
        if !refusal.is_empty() {
            if refusal == JoinAnswer::REASON_DENIED {
                (self.log)(&format!("[p2p] {} wanted to join with a device signature that does not hold: refused", join.name));
            } else {
                (self.log)(&format!("[p2p] {} wanted to join: {refusal}", join.name));
            }
            self.refuse(&join.session_id, refusal, &viewer_exchange);
            return;
        }

        match self.o.admit.clone() {
            None => {
                let _ = self.accept(join, device);
            }
            Some(admit) => {
                let pending = PendingJoin { join, device, since: Instant::now() };
                let ticket = ticket_of(&pending);
                (self.log)(&format!(
                    "[p2p] {} asks to join{}",
                    ticket.name,
                    match &ticket.device_key {
                        Some(key) => format!(" from device {}", device::code_of(key)),
                        None => " (no device signature: an older version)".to_string(),
                    }
                ));
                lock(&self.state).pending.insert(ticket.sid.clone(), pending);
                admit(ticket);
            }
        }
    }

    /// Viewers being served (not counting joins that wait for a decision).
    fn watching(&self, state: &State) -> usize {
        state.viewers.values().filter(|v| !v.ended.load(Ordering::Acquire)).count()
    }

    fn admit(self: &Arc<Self>, sid: &str) -> Result<Option<[u8; 32]>, String> {
        let pending = lock(&self.state).pending.remove(sid).ok_or_else(|| "that request is no longer waiting".to_string())?;
        let refusal = {
            let state = lock(&self.state);
            if self.stopped.load(Ordering::Acquire) {
                JoinAnswer::REASON_STOPPED
            } else if self.watching(&state) >= self.max_viewers() as usize {
                JoinAnswer::REASON_FULL
            } else {
                ""
            }
        };
        if !refusal.is_empty() {
            let exchange = pending.device.as_ref().map_or("", |d| d.exchange.as_str()).to_string();
            self.refuse(sid, refusal, &exchange);
            return Err(if refusal == JoinAnswer::REASON_FULL {
                "this computer already has as many viewers as it takes".to_string()
            } else {
                "this computer stopped sharing".to_string()
            });
        }
        self.accept(pending.join, pending.device)
    }

    /// Serves `join`: starts its remux child, punches towards it, answers yes. Returns the remote-control key
    /// agreed with the viewer's device (`None`: the group-derived one).
    fn accept(self: &Arc<Self>, join: JoinRequest, device: Option<VerifiedDevice>) -> Result<Option<[u8; 32]>, String> {
        let viewer_exchange = device.as_ref().map_or(String::new(), |d| d.exchange.clone());
        // A viewer that signed its join gets a remote-control key nobody else in the group can work out.
        let mut exchange = (device.is_some() && self.o.device.is_some()).then(Exchange::new);
        let control_key = match (&exchange, &device) {
            (Some(exchange), Some(device)) => device::parse_exchange_key(&device.exchange)
                .and_then(|theirs| exchange.agree(&theirs))
                .map(|shared| device::session_control_key(&shared, &join.session_id, &device.exchange, exchange.public_key())),
            _ => None,
        };
        if control_key.is_none() {
            exchange = None; // their exchange key was unusable: answer without ours, both sides use the group's
        }
        let viewer = Arc::new(Viewer {
            sid: join.session_id.clone(),
            name: join.name.clone(),
            candidates: join.candidates.clone(),
            info: Mutex::new(ViewerInfo {
                sid: join.session_id.clone(),
                name: join.name.clone(),
                state: ViewerState::Connecting,
                path: String::new(),
                ipv6: false,
                rtt_ms: -1.0,
                joined_utc: SystemTime::now(),
                latency_ms: join.latency_ms,
                overhead_percent: join.overhead_percent,
                wants_control: join.remote_control,
                wants_keyframes: join.keyframes,
                low_latency: join.low_latency,
                bitrate_requests: join.bitrate_kbps.is_some(),
                viewer_id: join.viewer_id.clone(),
                device_key: device.as_ref().map(|d| d.key.clone()),
                srt: None,
                queue_clears: 0,
            }),
            child: Mutex::new(ChildSlot::default()),
            ended: AtomicBool::new(false),
            kicked: AtomicBool::new(false),
            streaming: AtomicBool::new(false),
            control_key,
        });
        // control mode has no remux child: the app sends its stream on the side channel (docs/design.md §11)
        let port = if join.low_latency {
            None
        } else {
            match self.start_child(&viewer) {
                Ok(port) => Some(port),
                Err(e) => {
                    (self.log)(&format!("[p2p] cannot start ffmpeg for {}: {e}", join.name));
                    self.refuse(&join.session_id, JoinAnswer::REASON_BUSY, &viewer_exchange);
                    return Err(format!("cannot start ffmpeg for this viewer: {e}"));
                }
            }
        };
        let coming = self.coming_ports(&join); // with nothing slow between this and the first packet to the viewer
        // Pin the network and register the viewer under the same lock as the idle rebind check. A join
        // arriving during a probe either keeps the old sockets or gets the new candidates in its answer.
        let network = {
            let mut state = lock(&self.state);
            let network = state.network.clone().filter(|_| !self.stopped.load(Ordering::Acquire));
            if network.is_some() {
                state.viewers.insert(join.session_id.clone(), viewer.clone());
            }
            network
        };
        let Some(network) = network else {
            self.end_viewer(&viewer, "the host stopped", false);
            return Err("the host is not running".to_string());
        };
        let link = &network.link;
        let added = match port {
            Some(port) => link.add_session(&join.session_id, &join.candidates, port, Some(join.session_id.clone())),
            None => link.add_direct_session(&join.session_id, &join.candidates, Some(join.session_id.clone())),
        };
        if let Err(e) = added {
            // no local socket for this viewer: the C# apps would have crashed here; refuse the one viewer instead
            (self.log)(&format!("[p2p] cannot open a local socket for {}: {e}", join.name));
            self.end_viewer(&viewer, "the host could not serve this viewer", false);
            self.refuse(&join.session_id, JoinAnswer::REASON_BUSY, &viewer_exchange);
            self.changed.raise();
            return Err(format!("cannot open a local socket for this viewer: {e}"));
        }
        if self.stopped.load(Ordering::Acquire) {
            // stop() may already have drained the link while add_session was opening the local socket.
            link.remove_session(&viewer.sid, "the host stopped");
            self.end_viewer(&viewer, "the host stopped", false);
            return Err("the host is not running".to_string());
        }
        if join.low_latency {
            (self.log)(&format!("[p2p] {} is joining in control mode (low latency, candidates {})", join.name, join.candidates.join(", ")));
        } else {
            (self.log)(&format!("[p2p] {} is joining (latency {} ms, candidates {})", join.name, join.latency_ms, join.candidates.join(", ")));
        }
        if !coming.is_empty() {
            (self.log)(&format!("[p2p] this PC's router changes ports: {} is told to expect {}", join.name, coming.join(", ")));
        }
        self.welcome(&join.session_id, coming, &viewer_exchange, exchange.as_ref());
        self.changed.raise();
        Ok(control_key)
    }

    /// Where this PC's packets to a new viewer will come from when its router changes ports, for the answer to the join:
    /// the number in the live record is an old one by then. Not needed when the router lets the viewer's packets in.
    fn coming_ports(&self, join: &JoinRequest) -> Vec<String> {
        let Some(network) = self.network() else { return Vec::new() };
        let lets_in = self.forwarded_port().is_some() || network.router.as_ref().is_some_and(|router| router.open());
        if lets_in || !p2p_diagnostics::has_public_ipv4(&join.candidates) {
            return Vec::new();
        }
        network.link.coming_ports(&self.cancel)
    }

    /// Joins nobody decided about for [`P2pHost::PENDING_LIMIT`] are refused: their viewers gave up long ago.
    fn expire_pending(&self) {
        let expired: Vec<(String, String)> = {
            let mut state = lock(&self.state);
            let old: Vec<String> =
                state.pending.iter().filter(|(_, p)| p.since.elapsed() > P2pHost::PENDING_LIMIT).map(|(sid, _)| sid.clone()).collect();
            old.into_iter()
                .filter_map(|sid| state.pending.remove(&sid).map(|p| (sid, p.device.map(|d| d.exchange).unwrap_or_default())))
                .collect()
        };
        for (sid, exchange) in expired {
            self.refuse(&sid, JoinAnswer::REASON_TIMEOUT, &exchange);
        }
    }

    /// Starts a remux child for `viewer` and feeds it; returns the UDP port its SRT listener is on.
    fn start_child(self: &Arc<Self>, viewer: &Arc<Viewer>) -> Result<u16, String> {
        let (Some(keys), Some(fan)) = (self.keys.get(), self.fan.get()) else { return Err("the host is not running".to_string()) };
        let (latency_ms, overhead_percent) = {
            let info = lock(&viewer.info);
            (info.latency_ms, info.overhead_percent)
        };
        let port = RemuxChild::free_loopback_udp_port().map_err(|e| e.to_string())?;
        let bitrate_bps = self.bitrate_bps();
        let url = RemuxChild::build_listener_url(port, keys.srt_passphrase(), latency_ms.max(0) as u32, overhead_percent, bitrate_bps)
            .map_err(|e| e.to_string())?;
        let ffmpeg = lock(&self.ffmpeg_path).clone();
        let mut child = RemuxChild::new(&ffmpeg, &url, self.o.job.clone());
        let (log, tag) = (self.log.clone(), format!("[remux {}] ", viewer.name));
        child.on_log(move |line| log(&format!("{tag}{line}")));
        let id = self.next_child.fetch_add(1, Ordering::Relaxed) + 1;
        let (weak, exited) = (Arc::downgrade(self), viewer.clone());
        child.on_exited(move |code| {
            if let Some(host) = weak.upgrade() {
                host.on_child_exited(&exited, id, code);
            }
        });

        let input = {
            // Held across the start: an exit handler that runs right away waits here and then finds its child.
            let mut slot = lock(&viewer.child);
            child.start().map_err(|e| e.to_string())?;
            let input = child.input();
            slot.child = Some(Arc::new(child));
            slot.id = id;
            slot.port = port;
            slot.sized_bps = bitrate_bps;
            input
        };
        let fed = match input {
            Some(input) => fan.add_sink(&viewer.sid, Box::new(input), TsFanOut::queue_bytes_for(bitrate_bps)).map_err(|e| e.to_string()),
            None => Err("ffmpeg has no stdin".to_string()),
        };
        if let Err(why) = fed {
            // a child nobody feeds would sit there for good: it and its viewer hold on to each other
            let unfed = {
                let mut slot = lock(&viewer.child);
                if slot.id == id {
                    slot.child.take()
                } else {
                    None
                }
            };
            if let Some(child) = unfed {
                child.dispose();
            }
            return Err(why);
        }
        Ok(port)
    }

    /// A child ends when its SRT connection ends (the viewer's mpv restarted): give the viewer a fresh one.
    fn on_child_exited(self: &Arc<Self>, viewer: &Arc<Viewer>, id: u64, code: i32) {
        let stopped = || self.stopped.load(Ordering::Acquire);
        let ended = || viewer.ended.load(Ordering::Acquire);
        let (restart, child) = {
            let mut slot = lock(&viewer.child);
            let mine = slot.id == id && slot.child.is_some();
            let mut restart = !stopped() && !ended() && mine;
            if restart {
                restart = slot.restarts.allow(Instant::now());
            }
            (restart, if mine { slot.child.clone() } else { None })
        };
        // Not in the slot any more: its viewer ended (or it was never fed) and whoever took it out disposes it.
        let Some(child) = child else { return };
        child.dispose();
        let network = self.network();
        let link = network.as_ref().map(|net| &net.link);
        if !restart {
            if !ended() && !stopped() {
                (self.log)(&format!("[p2p] ffmpeg for {} keeps exiting (code {code}); ending that viewer", viewer.name));
                if let Some(link) = link {
                    link.remove_session(&viewer.sid, "the host could not serve this viewer");
                }
            }
            return;
        }
        match self.start_child(viewer) {
            Ok(port) => {
                if let Some(link) = link {
                    link.retarget_session(&viewer.sid, port);
                }
            }
            Err(e) => {
                (self.log)(&format!("[p2p] cannot restart ffmpeg for {}: {e}", viewer.name));
                if let Some(link) = link {
                    link.remove_session(&viewer.sid, "the host could not serve this viewer");
                }
            }
        }
    }

    fn on_session_changed(&self, info: &HostSessionInfo) {
        let Some(viewer) = lock(&self.state).viewers.get(&info.sid).cloned() else { return };
        match info.state {
            LinkState::Connected => {
                {
                    let mut state = lock(&self.state);
                    state.recovery.reset_streak();
                    let mut v = lock(&viewer.info);
                    v.state = ViewerState::Watching;
                    v.path = info.path.clone();
                    v.ipv6 = info.path_is_ipv6;
                    v.rtt_ms = info.rtt_ms;
                }
                (self.log)(&format!(
                    "[p2p] {} connected via {}{}{}",
                    viewer.name,
                    if info.path_is_ipv6 { "IPv6 " } else { "IPv4 " },
                    info.path,
                    if info.path_learned { " (a port their router picked for this PC, not the advertised one: it changes ports per destination)" } else { "" }
                ));
            }
            LinkState::Closed => {
                let for_good = info.reason == ENDED_FOR_GOOD || viewer.kicked.load(Ordering::Acquire);
                self.end_viewer(&viewer, &info.reason, for_good);
            }
            LinkState::Failed => {
                let reason = format!("could not connect: {}{}; {}", info.reason, self.explain_failure(&viewer, &info.reason), info.punch);
                self.end_viewer(&viewer, &reason, false);
                if self.o.discover_public_ipv4 && info.reason == "no candidate answered"
                    && viewer.candidates.iter().any(|s| s.parse::<SocketAddr>().is_ok_and(|addr| addr.is_ipv4()))
                {
                    let mut state = lock(&self.state);
                    state.recovery.recheck = true;
                    if !state.viewers.values().any(|v| lock(&v.info).state == ViewerState::Watching) {
                        state.recovery.timeout(Instant::now());
                    }
                    self.announce_soon.store(true, Ordering::Release);
                }
            }
            LinkState::Punching => {}
        }
        self.changed.raise();
    }

    /// For the log when a viewer never got through: whose side most likely kept it out.
    fn explain_failure(&self, viewer: &Viewer, reason: &str) -> String {
        if !reason.starts_with("no candidate") {
            return String::new(); // one-way: a firewall on their side
        }
        if self.has_ipv6() && p2p_diagnostics::has_ipv6(&viewer.candidates) {
            return "; both have IPv6, so something drops UDP (a VPN, or a strict router firewall)".to_string();
        }
        if !p2p_diagnostics::has_public_ipv4(&viewer.candidates) {
            let without_ipv6 = match (self.has_ipv6(), p2p_diagnostics::has_ipv6(&viewer.candidates)) {
                (true, _) => "they have no IPv6",
                (false, true) => "this PC has no IPv6",
                (false, false) => "neither side has IPv6",
            };
            return format!("; {without_ipv6}, and they offered no public IPv4 address (the signaling server's UDP echo did not answer them)");
        }
        match (self.ipv4_open(), self.forwarded_port()) {
            (Some(true) | None, Some(port)) => format!(
                "; nothing of theirs arrived on UDP {port}: check that the router forwards UDP {port} to this PC (set up by hand), \
                 or their side drops UDP (VPN, proxy, game accelerator?)"
            ),
            (Some(true), None) => "; nothing of theirs arrived although this PC takes IPv4 from any port: their side drops UDP (VPN, proxy, game accelerator?) or they need IPv6".to_string(),
            (Some(false), _) => format!("; if their router changes ports per destination, this PC must take IPv4 from any port first: {}", self.closed_ipv4_parts()),
            (None, None) => String::new(),
        }
    }

    /// What keeps the IPv4 port from taking packets from any address and port, in words.
    fn closed_ipv4_parts(&self) -> String {
        let mut parts = Vec::new();
        if let Some(router) = self.network().and_then(|net| net.router.clone()).filter(|router| !router.open()) {
            parts.push(if router.behind_another_nat() { "router behind another NAT" } else { "no router forward (UPnP)" });
        }
        if self.inbound_allowed() == Some(false) {
            parts.push("no firewall rule (click Allow)");
        }
        if parts.is_empty() {
            "unknown".to_string()
        } else {
            parts.join(", ")
        }
    }

    /// `for_good`: the viewer is not coming back ([`Departure::for_good`]).
    fn end_viewer(&self, viewer: &Arc<Viewer>, reason: &str, for_good: bool) {
        if viewer.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        let child = lock(&viewer.child).child.take();
        {
            let mut state = lock(&self.state);
            state.viewers.remove(&viewer.sid);
            if state.departures.len() >= MAX_DEPARTURES {
                state.departures.pop_front();
            }
            state.departures.push_back(Departure { sid: viewer.sid.clone(), for_good });
        }
        if let Some(fan) = self.fan.get() {
            fan.remove_sink(&viewer.sid);
        }
        (self.log)(&format!("[p2p] {} left ({reason})", viewer.name));
        if let Some(child) = child {
            // the kill waits for the process to be gone: not on a network thread
            let _ = thread::Builder::new().name("p2p-child-end".to_string()).spawn(move || child.dispose());
        }
    }

    /// Says yes to the join of session `sid`: punch towards this side's candidates, and `coming` after them.
    /// `viewer_exchange` is the exchange key of the join ("" when it had none); `exchange` is ours, when agreed.
    fn welcome(&self, sid: &str, coming: Vec<String>, viewer_exchange: &str, exchange: Option<&Exchange>) {
        let candidates = link_base::offer(self.link_candidates(), coming);
        self.answer(sid, JoinAnswer { ok: true, candidates, ..JoinAnswer::default() }, viewer_exchange, exchange);
    }

    fn refuse(&self, sid: &str, reason: &str, viewer_exchange: &str) {
        self.refuse_waiting(sid, reason, 0, viewer_exchange);
    }

    /// [`Inner::refuse`], telling the viewer to ask again in `wait_s` seconds (0: not said).
    fn refuse_waiting(&self, sid: &str, reason: &str, wait_s: u32, viewer_exchange: &str) {
        self.answer(sid, JoinAnswer { ok: false, reason: reason.to_string(), wait_s, ..JoinAnswer::default() }, viewer_exchange, None);
    }

    /// Puts the answer for session `sid`, signed with this computer's device key when it has one.
    fn answer(&self, sid: &str, answer: JoinAnswer, viewer_exchange: &str, exchange: Option<&Exchange>) {
        let (Some(keys), Some(signal)) = (self.keys.get(), self.signal.get()) else { return };
        let mut answer = JoinAnswer { session_id: sid.to_string(), time_ms: now_ms(), ..answer };
        if let Some(device) = &self.o.device {
            device::sign_answer(device, exchange, &self.o.group.group_id, viewer_exchange, &mut answer);
        }
        let envelope = SignedEnvelope::seal(keys, messages::KIND_ANSWER, &self.o.group.group_id, sid, &answer.to_payload());
        for attempt in 0..2 {
            match signal.put_answer(sid, &envelope, &self.cancel) {
                Ok(()) | Err(SignalingError::Cancelled) => return,
                Err(e) => {
                    if attempt == 1 {
                        (self.log)(&format!("[p2p] could not answer a join: {e}"));
                    }
                }
            }
        }
    }

    fn seal_live(&self) -> SignedEnvelope {
        let g = &self.o.group;
        let record = LiveRecord {
            host_id: g.peer_id.clone(),
            name: g.display_name.clone(),
            time_ms: now_ms(),
            since_ms: self.since_ms.load(Ordering::Relaxed),
            candidates: self.link_candidates(),
            codec: self.o.codec.clone(),
            mbps: round_half_even(self.bitrate_bps() as f64 / 1e6) as i32,
            max_viewers: self.max_viewers() as i32,
            viewers: self.viewers().len() as i32,
            open_ipv4: self.ipv4_open(),
            remote_control: self.o.offer_remote_control.as_ref().is_some_and(|offers| offers()).then_some(true),
            device_key: self.o.device.as_ref().map(|d| d.public_key().to_string()),
            on_demand: self.on_demand(),
            keyframes: self.o.offer_keyframes.as_ref().is_some_and(|offers| offers()),
            low_latency: self.offers_low_latency(),
            bitrate_requests: self.o.bitrate_requests,
        };
        let keys = self.keys.get().expect("sealed only while running");
        SignedEnvelope::seal(keys, messages::KIND_LIVE, &g.group_id, &g.peer_id, &record.to_payload())
    }

    fn describe_live(&self) -> String {
        let n = self.viewers().len();
        let public_v4 = p2p_diagnostics::has_public_ipv4(&self.link_candidates());
        let mut reach = match (self.has_ipv6(), public_v4) {
            (true, true) => "",
            (true, false) => " (no public IPv4 found: viewers without IPv6 can only join from this network)",
            (false, true) => " (no IPv6 on this PC: IPv4 only, which some viewers' routers block)",
            (false, false) => " (no IPv6 on this PC: only IPv4 viewers on the same network can join)",
        }
        .to_string();
        if public_v4 && self.ipv4_open() == Some(false) {
            reach.push_str(&format!(" (IPv4 closed to routers that change ports: {})", self.closed_ipv4_parts()));
        }
        format!(
            "{} in \"{}\" - {n}{}{reach}",
            if self.on_demand() { "Available" } else { "Live" },
            self.o.group.group_name,
            if n == 1 { " viewer" } else { " viewers" }
        )
    }

    fn on_demand(&self) -> bool {
        self.o.on_demand.as_ref().is_some_and(|ask| ask())
    }

    fn offers_low_latency(&self) -> bool {
        self.o.offer_low_latency.as_ref().is_some_and(|offers| offers())
    }

    fn set_status(&self, status: String) {
        let changed = {
            let mut state = lock(&self.state);
            let changed = state.status != status;
            state.status = status;
            changed
        };
        if changed {
            self.changed.raise();
        }
    }

    fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        self.cancel.cancel();
        let threads: Vec<Worker> = lock(&self.threads).drain(..).collect();
        for thread in &threads {
            thread.join(Duration::from_millis(2000));
        }
        if let Some(signal) = self.signal.get() {
            let saved = signal.timeout_ms();
            signal.set_timeout_ms(2000);
            let _ = signal.delete_live(&self.o.group.peer_id, &CancelToken::never());
            signal.set_timeout_ms(saved);
        }
        if let Some(network) = self.network() {
            network.stop();
        }
        // whoever still waits for a decision gives up on its own: the server is told nothing more
        lock(&self.state).pending.clear();
        let viewers: Vec<Arc<Viewer>> = lock(&self.state).viewers.drain().map(|(_, viewer)| viewer).collect();
        let mut children = Vec::new();
        for viewer in &viewers {
            viewer.ended.store(true, Ordering::Release);
            children.extend(lock(&viewer.child).child.take());
        }
        // children in parallel: each kill waits for the process to exit
        let (done, finished) = mpsc::channel();
        let mut waiting = 0;
        for child in children {
            let done = done.clone();
            let spawned = thread::Builder::new().name("p2p-child-end".to_string()).spawn(move || {
                child.dispose();
                let _ = done.send(());
            });
            if spawned.is_ok() {
                waiting += 1;
            }
        }
        let deadline = Instant::now() + Duration::from_millis(5000);
        while waiting > 0 {
            match finished.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(()) => waiting -= 1,
                Err(_) => break,
            }
        }
        if let Some(fan) = self.fan.get() {
            fan.dispose();
        }
        self.set_status("Offline".to_string());
    }
}

fn ticket_of(pending: &PendingJoin) -> JoinTicket {
    let join = &pending.join;
    JoinTicket {
        sid: join.session_id.clone(),
        viewer_id: join.viewer_id.clone(),
        name: join.name.clone(),
        device_key: pending.device.as_ref().map(|d| d.key.clone()),
        wants_control: join.remote_control,
        wants_keyframes: join.keyframes,
        low_latency: join.low_latency,
        bitrate_kbps: join.bitrate_kbps,
        latency_ms: join.latency_ms,
        overhead_percent: join.overhead_percent,
    }
}

fn backoff_ms(failures: u32) -> u64 {
    match failures {
        0 | 1 => 3000,
        2 => 6000,
        3 => 12000,
        _ => 30000,
    }
}

/// The IPv4 address of `host` (a name or a literal); `Ok(None)` when it only has IPv6.
pub(crate) fn resolve_ipv4(host: &str) -> io::Result<Option<Ipv4Addr>> {
    if let Ok(literal) = host.parse::<IpAddr>() {
        return Ok(match literal {
            IpAddr::V4(v4) => Some(v4),
            IpAddr::V6(_) => None,
        });
    }
    if host.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the signaling address names no server"));
    }
    Ok((host, 0).to_socket_addrs()?.find_map(|address| match address {
        SocketAddr::V4(v4) => Some(*v4.ip()),
        SocketAddr::V6(_) => None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hdrcast_core::group::keys;
    use std::net::{Ipv6Addr, UdpSocket};

    #[test]
    fn recovery_needs_two_recent_timeouts_and_respects_success_and_cooldown() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut recovery = Recovery::default();
        recovery.timeout(at(0));
        recovery.timeout(at(91));
        assert!(!recovery.ready(at(91)), "unrelated timeouts");
        recovery.timeout(at(109));
        assert!(recovery.ready(at(109)));
        recovery.reset_streak(); // connected, or switched to a fresh socket
        recovery.last_attempt = Some(at(109));
        recovery.timeout(at(127));
        assert!(!recovery.ready(at(170)), "one timeout after a success");
        recovery.timeout(at(145));
        assert!(!recovery.ready(at(168)), "too soon to change ports again");
        assert!(recovery.ready(at(169)));
        assert!(!recovery.ready(at(236)), "a request that never became idle expires");
    }

    fn loopback_host(port: u16) -> P2pHost {
        host_at(LinkAddresses::default(), port)
    }

    fn host_at(addresses: LinkAddresses, port: u16) -> P2pHost {
        let host = P2pHost::new(
            P2pHostOptions {
                addresses: Some(LinkAddresses { ipv4_bind: Some(Ipv4Addr::LOCALHOST), ..addresses }),
                map_router_port: false,
                fixed_ipv4_port: port,
                ..P2pHostOptions::default()
            },
            Box::new(io::empty()),
            |_| {},
        );
        let keys = GroupKeys::new(&[7; 32]).unwrap();
        let network = host.inner.open_network(&keys).unwrap();
        let _ = host.inner.keys.set(keys);
        let mut state = lock(&host.inner.state);
        state.network = Some(network);
        state.recovery.timeout(Instant::now());
        state.recovery.timeout(Instant::now());
        drop(state);
        host
    }

    #[test]
    fn fixed_ports_pending_joins_and_viewers_prevent_rebinding() {
        let ready = |host: &P2pHost| {
            let network = host.inner.network().unwrap();
            lock(&host.inner.state).ready_to_rebind(&network, Instant::now())
        };
        let port = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let fixed = loopback_host(port);
        assert!(!ready(&fixed));
        let host = loopback_host(0);
        assert!(ready(&host));
        let sid = keys::new_id();
        let join = JoinRequest { session_id: sid.clone(), low_latency: true, ..JoinRequest::default() };
        lock(&host.inner.state).pending.insert(sid.clone(), PendingJoin { join, device: None, since: Instant::now() });
        assert!(!ready(&host));
        host.admit(&sid).unwrap();
        assert!(!ready(&host), "a viewer still punching must keep the old port");
        let viewer = lock(&host.inner.state).viewers[&sid].clone();
        lock(&viewer.info).state = ViewerState::Watching;
        assert!(!ready(&host), "an active viewer must keep the old port");
    }

    #[test]
    fn a_viewer_without_a_public_ipv4_address_is_explained_by_who_has_no_ipv6() {
        let explain = |host: &P2pHost, candidates: &[&str]| {
            let sid = keys::new_id();
            let candidates = candidates.iter().map(|c| c.to_string()).collect();
            let join = JoinRequest { session_id: sid.clone(), low_latency: true, candidates, ..JoinRequest::default() };
            lock(&host.inner.state).pending.insert(sid.clone(), PendingJoin { join, device: None, since: Instant::now() });
            host.admit(&sid).unwrap();
            let viewer = lock(&host.inner.state).viewers[&sid].clone();
            host.inner.explain_failure(&viewer, "no candidate answered")
        };
        let without = loopback_host(0);
        let only_private = explain(&without, &["192.168.77.5:6000"]);
        assert!(only_private.starts_with("; neither side has IPv6, and they offered no public IPv4 address"), "{only_private}");
        // the log used to say that they had no IPv6
        let with_ipv6 = explain(&without, &["[2400::2]:6000", "192.168.77.5:6000"]);
        assert!(with_ipv6.starts_with("; this PC has no IPv6, and they offered no public IPv4 address"), "{with_ipv6}");
        if UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
            let with = host_at(LinkAddresses { ipv6: Some(Ipv6Addr::LOCALHOST), ..LinkAddresses::default() }, 0);
            let theirs = explain(&with, &["192.168.77.5:6000"]);
            assert!(theirs.starts_with("; they have no IPv6, and they offered no public IPv4 address"), "{theirs}");
        }
    }

    #[test]
    fn a_new_port_without_an_echo_never_replaces_the_live_one() {
        let host = loopback_host(0);
        let old = host.inner.network().unwrap();
        let echo = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        host.inner.set_mapping(&old.link, "203.0.113.7:42484".parse().unwrap());
        let candidates = host.candidates();
        assert!(host.inner.try_rebind(&old, echo.local_addr().unwrap()).is_none());
        assert!(Arc::ptr_eq(&old, &host.inner.network().unwrap()));
        assert_eq!(host.candidates(), candidates);
        assert!(!lock(&host.inner.state).recovery.ready(Instant::now()));
    }

    #[test]
    fn six_restarts_a_minute_and_the_seventh_exit_ends_the_viewer() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut limiter = RestartLimiter::default();
        for exit in 0..6 {
            assert!(limiter.allow(at(exit)), "exit {}", exit + 1);
        }
        assert!(!limiter.allow(at(6)), "the seventh exit within a minute");
        assert_eq!(P2pHost::MAX_CHILD_RESTARTS_PER_MINUTE, 6);

        // exits older than a minute no longer count: a viewer whose mpv reconnects now and then is fine forever
        let mut limiter = RestartLimiter::default();
        for exit in 0..100 {
            assert!(limiter.allow(at(exit * 11)), "an exit every 11 s (number {})", exit + 1);
        }
        let mut limiter = RestartLimiter::default();
        for exit in 0..6 {
            assert!(limiter.allow(at(exit)));
        }
        assert!(limiter.allow(at(61)), "the first exit is more than a minute old");
        assert!(!limiter.allow(at(61)), "the other five and these two are not");
    }

    #[test]
    fn retries_back_off_to_half_a_minute() {
        assert_eq!([0, 1, 2, 3, 4, 50].map(backoff_ms), [3000, 3000, 6000, 12000, 30000, 30000]);
    }

    #[test]
    fn the_echo_is_only_asked_at_an_ipv4_address() {
        assert_eq!(resolve_ipv4("101.43.23.94").unwrap(), Some(Ipv4Addr::new(101, 43, 23, 94)));
        assert_eq!(resolve_ipv4("2001:db8::5").unwrap(), None);
        assert_eq!(resolve_ipv4("localhost").unwrap(), Some(Ipv4Addr::LOCALHOST));
        assert!(resolve_ipv4("").is_err());
    }
}
