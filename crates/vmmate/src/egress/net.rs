//! The `internet` broker (docs/designs/network.md): an environment's apps get the internet
//! like a Mac app, through this process, which runs outside the sandbox as the controller's own
//! binary (`vmmate __egress-proxy --mode internet`), one per environment.
//!
//! - TCP: the broker checks the destination, starts a non-blocking connect on a host socket and
//!   hands the socket over at once (SCM_RIGHTS); the wineserver puts it in place of the guest's
//!   and the kernel finishes the connect (EINPROGRESS, then writable or an error, as Winsock
//!   expects). The data never passes through the broker. It keeps a duplicate of the socket:
//!   its byte counters (TCP_CONNECTION_INFO) are the log's, and `shutdown` on it cuts the
//!   connection when the person turns the internet off. The sandbox still denies every IP
//!   connect and every addressed send, so the guest can use the socket only for the
//!   connection the broker made. With a TCP bandwidth limit the broker relays instead.
//! - UDP: relayed. Each guest datagram socket that sends to the internet gets an association:
//!   a datagram channel (one end handed to the guest), a host UDP socket, and a delivery socket
//!   the guest connected to its own namespace name (so the broker never resolves a path in the
//!   guest-writable server directory). Replies are accepted only from addresses the socket sent
//!   to (address and port), unless the environment has the inbound grant.
//! - DNS: `A`/`R` requests (ws2_32) and a DNS proxy on the virtual adapter's 192.0.2.1:53 (the
//!   DNS server the environment's network view names), both answered by the Mac's resolver.
//! - Policy: `addr::check` on every destination, the switches and limits in the policy file
//!   the controller writes (re-read on change; turning the internet or an app off cuts its live
//!   connections), a bounded JSONL log.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs,
};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::addr::{self, HostAddrs, Reach};
use super::wire::{self, HDR_LEN, Request, Rr, UdpHdr};

/// The virtual adapter's gateway, which the environment's network view names as its DNS
/// server (vmmate-ntmem netns.rs `VIRTUAL_GATEWAY`): datagrams to port 53 there are DNS
/// queries for the broker.
pub const DNS_PROXY: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 53);

/// Per-environment limits (network.md "Limits"); the policy file can lower or raise them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Limits {
    /// Open TCP connections at once.
    pub max_tcp: usize,
    /// UDP sockets with an association at once.
    pub max_udp: usize,
    /// New TCP connections and UDP associations per second (burst: twice that).
    pub connects_per_s: u32,
    /// Name lookups per second (burst: twice that).
    pub dns_per_s: u32,
    /// UDP bytes per second, both ways together (burst: one second's worth); 0: no limit.
    pub udp_bytes_per_s: u64,
    /// TCP bytes per second per connection, each way; 0: no limit and no relay (the guest
    /// holds the host socket). Above 0 the broker relays TCP to apply it. A change applies to
    /// the connections relayed already too (a connection handed over stays handed over).
    pub tcp_bytes_per_s: u64,
    /// New UDP flows (far addresses an association sends to or, with the inbound grant, hears
    /// from) per second (burst: twice that).
    pub udp_flows_per_s: u32,
    /// UDP flows kept per association (the oldest is forgotten past it).
    pub udp_max_flows: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_tcp: 1024,
            max_udp: 256,
            connects_per_s: 200,
            dns_per_s: 200,
            udp_bytes_per_s: 64 << 20,
            tcp_bytes_per_s: 0,
            udp_flows_per_s: 500,
            udp_max_flows: 512,
        }
    }
}

/// The switches the controller keeps for one environment (`<home>/egress/<env>/policy.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Policy {
    /// The environment's internet switch.
    pub internet: bool,
    /// Apps (Windows image file names, lowercased) whose internet is off.
    pub apps_off: Vec<String>,
    /// The LAN grant: private and link-local destinations and local-only names.
    pub lan: bool,
    /// The inbound grant: UDP from any address to a socket that has an association (P2P).
    pub inbound: bool,
    pub limits: Limits,
    /// Names refused with every name under them (whole labels): the stores' sign-in and auth
    /// hosts (`super::store_signin_hosts`) for an environment on a data root that may not hold
    /// account data, so no store client signs in and keeps tokens there. Games that
    /// authenticate through a store (Steamworks, Epic Online Services, ...) lose that store's auth
    /// there too. Empty: none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deny_hosts: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            internet: true,
            apps_off: Vec::new(),
            lan: false,
            inbound: false,
            limits: Limits::default(),
            deny_hosts: Vec::new(),
        }
    }
}

impl Policy {
    /// Read a policy file; a missing or unreadable one is "internet off" (fail closed).
    pub fn load(p: &Path) -> Policy {
        match std::fs::read(p) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|_| Policy::off()),
            Err(_) => Policy::off(),
        }
    }

    pub fn off() -> Policy {
        Policy {
            internet: false,
            ..Policy::default()
        }
    }

    /// Whether `app` may use the internet now.
    pub fn allows(&self, app: &str) -> bool {
        self.internet && !self.apps_off.iter().any(|a| a == app)
    }

    pub fn reach(&self) -> Reach {
        Reach { lan: self.lan }
    }

    /// Whether `name` is one of [`Policy::deny_hosts`] or under one (case-insensitive, trailing
    /// dot ignored, whole labels only).
    pub fn denies(&self, name: &str) -> bool {
        let h = name.trim_end_matches('.').to_ascii_lowercase();
        self.deny_hosts.iter().any(|s| {
            h == *s
                || (h.len() > s.len()
                    && h.ends_with(s.as_str())
                    && h.as_bytes()[h.len() - s.len() - 1] == b'.')
        })
    }
}

/// The reason logged for a name refused by [`Policy::deny_hosts`].
pub const STORE_HOST_REFUSED: &str = "store sign-in host (data root not cleared for account data)";

/// A token bucket.
struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn new(rate: f64, burst: f64) -> Self {
        Bucket {
            rate,
            burst,
            tokens: burst,
            at: Instant::now(),
        }
    }

    fn set(&mut self, rate: f64, burst: f64) {
        if self.rate != rate || self.burst != burst {
            self.rate = rate;
            self.burst = burst;
            self.tokens = self.tokens.min(burst);
        }
    }

    fn take(&mut self, n: f64) -> bool {
        if self.rate <= 0.0 {
            return true;
        }
        let now = Instant::now();
        self.tokens =
            (self.tokens + now.duration_since(self.at).as_secs_f64() * self.rate).min(self.burst);
        self.at = now;
        if self.tokens >= n {
            self.tokens -= n;
            true
        } else {
            false
        }
    }
}

/// The log: one JSON object per line, rotated to `<file>.1` at [`LOG_MAX`] bytes, so an
/// environment's log never holds more than twice that.
pub struct Log {
    path: PathBuf,
    file: Mutex<(File, u64)>,
    refused: Limiter,
    opened: Limiter,
    max: u64,
}

/// At most [`Limiter::PER_S`] lines of one kind a second; the rest are counted into the next
/// line written (`suppressed_before`).
struct Limiter(Mutex<(Instant, u32, u32)>);

impl Limiter {
    const PER_S: u32 = 50;

    fn new() -> Limiter {
        Limiter(Mutex::new((Instant::now(), 0, 0)))
    }

    /// None: suppressed; Some(n): write, n lines were suppressed before it.
    fn admit(&self) -> Option<u32> {
        let Ok(mut r) = self.0.lock() else {
            return None;
        };
        if r.0.elapsed() >= Duration::from_secs(1) {
            *r = (Instant::now(), 0, r.2);
        }
        r.1 += 1;
        if r.1 > Self::PER_S {
            r.2 += 1;
            return None;
        }
        Some(std::mem::take(&mut r.2))
    }
}

/// Rotation size.
pub const LOG_MAX: u64 = 8 << 20;

impl Log {
    pub fn open(path: &Path) -> io::Result<Log> {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Log {
            path: path.to_path_buf(),
            file: Mutex::new((f, len)),
            refused: Limiter::new(),
            opened: Limiter::new(),
            max: LOG_MAX,
        })
    }

    pub fn write(&self, mut v: Value) {
        if v.get("ts_ms").is_none() {
            v["ts_ms"] = json!(crate::run::now_ms());
        }
        let mut line = v.to_string();
        line.push('\n');
        let Ok(mut g) = self.file.lock() else {
            return;
        };
        if g.1 + line.len() as u64 > self.max {
            let mut old = self.path.clone().into_os_string();
            old.push(".1");
            let _ = std::fs::rename(&self.path, &old);
            if let Ok(f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            {
                *g = (f, 0);
            }
        }
        if g.0.write_all(line.as_bytes()).is_ok() {
            g.1 += line.len() as u64;
        }
    }

    /// A refusal: logged at most 50 per second; the rest are counted in the next one.
    pub fn refused(&self, mut v: Value) {
        v["event"] = json!("refused");
        self.limited(&self.refused, v);
    }

    /// A new UDP flow (`udp_open`): at most 50 a second, as refusals (a guest spraying
    /// datagrams at many addresses must not grow the log at its rate).
    fn opened(&self, mut v: Value) {
        v["event"] = json!("udp_open");
        self.limited(&self.opened, v);
    }

    fn limited(&self, l: &Limiter, mut v: Value) {
        let Some(suppressed) = l.admit() else {
            return;
        };
        if suppressed > 0 {
            v["suppressed_before"] = json!(suppressed);
        }
        self.write(v);
    }
}

/// One TCP connection the broker made. It is in the broker's table from before its connect
/// starts until it ends, so the kill switch and the connection limit always see it (review
/// finding 1c: it used to be added only after the handover, up to 5 s later).
struct TcpConn {
    /// The broker's duplicate of the guest's socket (direct), or of the upstream socket
    /// (relay): its counters, and `shutdown` for the kill switch.
    fd: OwnedFd,
    /// Relay mode: the broker's end of the loopback pair (shut down with `fd`).
    down: Option<OwnedFd>,
    /// The process that asked for it (the wineserver): only it may say it closed (`X`).
    owner: i32,
    app: String,
    dst: SocketAddr,
    start_ms: u64,
    t0: Instant,
    /// Relay mode: bytes each way so far (the relay thread logs the connection itself).
    relay: Option<Arc<(AtomicU64, AtomicU64)>>,
}

/// One UDP flow (a far address an association sent to or heard from).
#[derive(Clone)]
struct Flow {
    out_b: u64,
    in_b: u64,
    out_p: u64,
    in_p: u64,
    first_ms: u64,
    first: Instant,
    last: Instant,
}

impl Flow {
    fn new() -> Flow {
        let now = Instant::now();
        Flow {
            out_b: 0,
            in_b: 0,
            out_p: 0,
            in_p: 0,
            first_ms: now_ms(),
            first: now,
            last: now,
        }
    }
}

/// A guest UDP socket's association.
struct Assoc {
    id: u64,
    app: String,
    /// The broker's end of the guest's channel.
    t: Arc<OwnedFd>,
    /// The guest's end, kept to hand out again to another process sharing the socket.
    g: OwnedFd,
    /// The delivery socket the guest connected to its socket's namespace name.
    x: Arc<OwnedFd>,
    /// The host UDP socket (dual-stack when the Mac allows).
    h: OwnedFd,
    h_v6: bool,
    /// In every header delivered to the guest ([`wire::Tag`]).
    tag: wire::Tag,
    peer: Option<SocketAddr>,
    flows: HashMap<SocketAddr, Flow>,
    last: Instant,
    start_ms: u64,
}

impl Drop for Assoc {
    /// The association's end is the channel's end for the guest, however many copies of the
    /// broker's descriptor exist (a child forked meanwhile, before its exec closes them, or a
    /// reader's clone): a plain close would leave the guest's sends succeeding into nothing, so
    /// it never registers again.
    fn drop(&mut self) {
        cut_fd(&self.t);
    }
}

/// An association nobody used for this long ends (like a NAT mapping).
const UDP_IDLE: Duration = Duration::from_secs(180);
const DNS_INFLIGHT: usize = 32;
/// Requests served at once.
const HANDLERS: usize = 64;
/// Past [`HANDLERS`], close notices (`X`) are still served, this many at once, each read
/// within [`OVERFLOW_WAIT`] (review finding 2).
const OVERFLOW: usize = 256;
const OVERFLOW_WAIT: Duration = Duration::from_millis(250);
/// One client process's share: of the handlers, and of the overflow beyond its reserve (one
/// overflow slot per live connection it asked for, which no other process can take: security
/// review 4, 2026-10-28).
const PID_HANDLERS: usize = 16;
const PID_OVERFLOW: usize = 32;

/// The slot a request is served in ([`Net::admit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// Any request, within [`REQUEST_WAIT`].
    Regular,
    /// A close notice only, within [`OVERFLOW_WAIT`].
    Overflow,
}
/// How long a request may take to arrive, in all (not per read: a guest sending a byte every
/// few seconds must not hold a handler for minutes).
const REQUEST_WAIT: Duration = Duration::from_secs(5);
/// How long the broker waits, in all, for the requester to take a descriptor it handed over.
const HANDOVER_WAIT: Duration = Duration::from_secs(5);
/// What a UDP datagram costs in the bandwidth bucket besides its payload (IP and UDP headers
/// and framing), so empty datagrams are not free (review finding 7).
const UDP_OVERHEAD: f64 = 64.0;

/// Beside the policy file: the policy the broker has in force, its cuts done
/// ([`super::policy_in_force`]). Never there while a change is being applied.
pub const LOADED_NAME: &str = "policy.loaded";

/// How [`Net::look`] reads the policy file.
#[derive(Clone, Copy, PartialEq)]
enum Look {
    /// When it changed, looking at most every 250 ms (every datagram asks).
    Often,
    /// When it changed.
    Changed,
    /// Always.
    Full,
}

/// The broker's state.
pub struct Net {
    policy_path: PathBuf,
    policy: RwLock<Policy>,
    stamp: Mutex<(Option<(SystemTime, u64)>, Instant)>,
    pub host: HostAddrs,
    pub log: Log,
    next_id: AtomicU64,
    tcp: Mutex<HashMap<u64, TcpConn>>,
    connects: Mutex<Bucket>,
    dns: Mutex<Bucket>,
    udp_bytes: Mutex<Bucket>,
    flows: Mutex<Bucket>,
    udp: Mutex<HashMap<(bool, u16), Assoc>>,
    pending_peer: Mutex<HashMap<(bool, u16), Option<SocketAddr>>>,
    wake: (OwnedFd, OwnedFd),
    pair: Mutex<Option<TcpListener>>,
    dns_inflight: AtomicUsize,
    /// Requests in regular slots, in overflow slots, and both per client process.
    handlers: AtomicUsize,
    overflow: AtomicUsize,
    slots: Mutex<HashMap<i32, (usize, usize)>>,
    /// The generation of `host` the live connections were last checked against.
    host_gen: AtomicU64,
    stopping: AtomicBool,
    /// Bumped on every policy change, before the change's cuts: a connection or association
    /// set up while a change was under way checks the policy again (review finding 1c).
    policy_gen: AtomicU64,
    /// The TCP relay rate now (`Limits::tcp_bytes_per_s`), read by every relay's pumps.
    tcp_rate: AtomicU64,
}

fn now_ms() -> u64 {
    crate::run::now_ms()
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn pipe_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut p = [0i32; 2];
    // SAFETY: pipe writes two descriptors into p.
    if unsafe { libc::pipe(p.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors are ours from pipe().
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
    for fd in [&r, &w] {
        set_nonblock(fd.as_raw_fd());
        set_cloexec(fd.as_raw_fd());
    }
    Ok((r, w))
}

fn set_nonblock(fd: RawFd) {
    // SAFETY: fcntl on our own descriptor.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, fl.max(0) | libc::O_NONBLOCK);
    }
}

fn set_cloexec(fd: RawFd) {
    // SAFETY: fcntl on our own descriptor.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
}

fn setopt_int(fd: RawFd, level: i32, opt: i32, v: i32) {
    // SAFETY: an int option on our own descriptor.
    unsafe { libc::setsockopt(fd, level, opt, (&raw const v).cast(), 4) };
}

/// A `sockaddr_in6` (v4 addresses mapped) or `sockaddr_in` for `a`, with its length.
fn to_raw(a: SocketAddr, v6_socket: bool) -> (libc::sockaddr_storage, libc::socklen_t) {
    // SAFETY: sockaddr_storage is plain data; all-zero is valid.
    let mut ss: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let ip6 = match (a.ip(), v6_socket) {
        (IpAddr::V4(v4), false) => {
            // SAFETY: sockaddr_storage is large and aligned enough for sockaddr_in.
            let sin = unsafe { &mut *(&raw mut ss).cast::<libc::sockaddr_in>() };
            sin.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            sin.sin_family = libc::AF_INET as u8;
            sin.sin_port = a.port().to_be();
            sin.sin_addr.s_addr = u32::from(v4).to_be();
            return (ss, std::mem::size_of::<libc::sockaddr_in>() as u32);
        }
        (IpAddr::V4(v4), true) => v4.to_ipv6_mapped(),
        (IpAddr::V6(v6), _) => v6,
    };
    // SAFETY: as above, for sockaddr_in6.
    let sin6 = unsafe { &mut *(&raw mut ss).cast::<libc::sockaddr_in6>() };
    sin6.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
    sin6.sin6_family = libc::AF_INET6 as u8;
    sin6.sin6_port = a.port().to_be();
    sin6.sin6_addr.s6_addr = ip6.octets();
    (ss, std::mem::size_of::<libc::sockaddr_in6>() as u32)
}

fn from_raw(ss: &libc::sockaddr_storage) -> Option<SocketAddr> {
    match i32::from(ss.ss_family) {
        libc::AF_INET => {
            // SAFETY: the family says sockaddr_in.
            let sin =
                unsafe { &*(ss as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>() };
            Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))),
                u16::from_be(sin.sin_port),
            ))
        }
        libc::AF_INET6 => {
            // SAFETY: the family says sockaddr_in6.
            let sin6 =
                unsafe { &*(ss as *const libc::sockaddr_storage).cast::<libc::sockaddr_in6>() };
            let ip = addr::canonical(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr)));
            Some(SocketAddr::new(ip, u16::from_be(sin6.sin6_port)))
        }
        _ => None,
    }
}

/// `struct tcp_connection_info` as <netinet/tcp.h> lays it out (the libc crate's copy expands
/// the TFO bitfield word into fifteen words, which moves every counter after it).
#[repr(C)]
struct TcpConnectionInfo {
    tcpi_state: u8,
    tcpi_snd_wscale: u8,
    tcpi_rcv_wscale: u8,
    pad1: u8,
    words: [u32; 12],
    tfo_bits: u32,
    tcpi_txpackets: u64,
    tcpi_txbytes: u64,
    tcpi_txretransmitbytes: u64,
    tcpi_rxpackets: u64,
    tcpi_rxbytes: u64,
    tcpi_rxoutoforderbytes: u64,
    tcpi_txretransmitpackets: u64,
}

const _: () = assert!(std::mem::size_of::<TcpConnectionInfo>() == 112);

/// Bytes sent and received on a TCP socket (the kernel's counters) and its TCP state.
fn tcp_bytes(fd: RawFd) -> Option<(u64, u64, u8)> {
    // SAFETY: TcpConnectionInfo is plain data; getsockopt fills at most its size.
    unsafe {
        let mut ti: TcpConnectionInfo = std::mem::zeroed();
        let mut len = std::mem::size_of::<TcpConnectionInfo>() as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_CONNECTION_INFO,
            (&raw mut ti).cast(),
            &mut len,
        ) != 0
        {
            return None;
        }
        Some((ti.tcpi_txbytes, ti.tcpi_rxbytes, ti.tcpi_state))
    }
}

/// Send one datagram made of a header and a payload without blocking.
fn send_framed(fd: RawFd, hdr: &[u8], payload: &[u8]) -> io::Result<()> {
    let mut iov = [
        libc::iovec {
            iov_base: hdr.as_ptr() as *mut _,
            iov_len: hdr.len(),
        },
        libc::iovec {
            iov_base: payload.as_ptr() as *mut _,
            iov_len: payload.len(),
        },
    ];
    // SAFETY: msghdr points at live buffers for the call.
    let n = unsafe {
        let mut m: libc::msghdr = std::mem::zeroed();
        m.msg_iov = iov.as_mut_ptr();
        m.msg_iovlen = 2;
        libc::sendmsg(fd, &m, libc::MSG_DONTWAIT)
    };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Send a reply with one descriptor and keep ours until the requester closed its end of the
/// request socket (or `wait` passed, in all): the descriptor has then been received. Closing
/// ours while it was still in flight let XNU's in-flight descriptor collection reset loopback
/// sockets under load (the relay test, 2026-10-27).
pub(super) fn send_fd(sock: &UnixStream, reply: &[u8], fd: &impl AsRawFd, wait: Duration) -> bool {
    if crate::envhost::sendmsg_fds(sock.as_raw_fd(), reply, &[fd.as_raw_fd()]).is_err() {
        return false;
    }
    let end = Instant::now() + wait;
    let mut b = [0u8; 16];
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() || sock.set_read_timeout(Some(left)).is_err() {
            break;
        }
        if !matches!((&*sock).read(&mut b), Ok(n) if n > 0) {
            break;
        }
    }
    true
}

/// One request as it arrived: its line (at most `wire::MAX_LINE` bytes), the first descriptor
/// that came with it, how many came, and whether the kernel cut descriptors off (MSG_CTRUNC).
pub(super) struct Received {
    pub(super) line: Vec<u8>,
    pub(super) fd: Option<OwnedFd>,
    fds: usize,
    truncated: bool,
}

/// Receive one request line by `deadline` (in all). Every descriptor that arrives is taken
/// into an `OwnedFd` (the first kept, the rest closed at once), also when the kernel set
/// MSG_CTRUNC (review finding 6: those used to leak).
pub(super) fn recv_line(sock: &UnixStream, deadline: Instant) -> io::Result<Received> {
    let mut r = Received {
        line: Vec::with_capacity(64),
        fd: None,
        fds: 0,
        truncated: false,
    };
    let mut buf = [0u8; wire::MAX_LINE];
    // Room for more descriptors than one message can carry, so the kernel never truncates
    // (envhost::CTRL_BYTES); the walk is bounded by what it filled (envhost::received_fds).
    // Should MSG_CTRUNC still come, descriptors the kernel installed but did not report would
    // leak (no sweep: other threads open descriptors meanwhile); the request is refused.
    let space = crate::envhost::CTRL_BYTES;
    let mut cbuf = vec![0u64; space.div_ceil(8)];
    while !r.line.contains(&b'\n') && r.line.len() < wire::MAX_LINE {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        // XNU refuses socket options (EINVAL) once the peer has closed: a requester that sent
        // its line and closed at once is still read (what it sent is buffered, and a read no
        // longer waits), not refused (seen at load: the reply lost)
        if let Err(e) = sock.set_read_timeout(Some(left))
            && e.raw_os_error() != Some(libc::EINVAL)
        {
            return Err(e);
        }
        let want = wire::MAX_LINE - r.line.len();
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: want,
        };
        cbuf.fill(0);
        // SAFETY: msghdr points at live buffers; every received descriptor is taken into an
        // OwnedFd right here, whatever the flags say.
        let n = unsafe {
            let mut m: libc::msghdr = std::mem::zeroed();
            m.msg_iov = &mut iov;
            m.msg_iovlen = 1;
            m.msg_control = cbuf.as_mut_ptr().cast();
            m.msg_controllen = space as _;
            let n = libc::recvmsg(sock.as_raw_fd(), &mut m, 0);
            if n >= 0 {
                if m.msg_flags & libc::MSG_CTRUNC != 0 {
                    r.truncated = true;
                }
                for f in crate::envhost::received_fds(&m, space) {
                    r.fds += 1;
                    if r.fd.is_none() {
                        r.fd = Some(f);
                    }
                }
            }
            n
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            match e.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => break,
                _ => return Err(e),
            }
        }
        if n == 0 {
            break;
        }
        r.line.extend_from_slice(&buf[..n as usize]);
    }
    if let Some(i) = r.line.iter().position(|&b| b == b'\n') {
        r.line.truncate(i + 1);
    }
    Ok(r)
}

/// The process on the other end of a request socket (LOCAL_PEERPID), -1 if unknown.
fn peer_pid(sock: &UnixStream) -> i32 {
    let mut pid: libc::pid_t = -1;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: getsockopt into a local int.
    let r = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut len,
        )
    };
    if r == 0 { pid } else { -1 }
}

/// Shut a socket down both ways: the guest's descriptor of the same socket sees the end.
fn cut_fd(fd: &OwnedFd) {
    // SAFETY: shutdown on our own descriptor.
    unsafe { libc::shutdown(fd.as_raw_fd(), libc::SHUT_RDWR) };
}

fn random_tag() -> wire::Tag {
    let mut t = [0u8; 8];
    // SAFETY: arc4random_buf fills our buffer.
    unsafe { libc::arc4random_buf(t.as_mut_ptr().cast(), t.len()) };
    t
}

/// Whether `fd` is a connected AF_UNIX datagram socket (the only kind of delivery socket a
/// guest may hand in).
fn is_unix_dgram_connected(fd: RawFd) -> bool {
    // SAFETY: getsockopt/getsockname/getpeername into local buffers.
    unsafe {
        let mut ty = 0i32;
        let mut len = 4 as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&raw mut ty).cast(),
            &mut len,
        ) != 0
            || ty != libc::SOCK_DGRAM
        {
            return false;
        }
        let mut ss: libc::sockaddr_storage = std::mem::zeroed();
        let mut l = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        if libc::getsockname(fd, (&raw mut ss).cast(), &mut l) != 0
            || i32::from(ss.ss_family) != libc::AF_UNIX
        {
            return false;
        }
        let mut l = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        libc::getpeername(fd, (&raw mut ss).cast(), &mut l) == 0
    }
}

impl Net {
    pub fn new(policy_path: &Path, log: Log) -> io::Result<Arc<Net>> {
        let loaded = policy_path.with_file_name(LOADED_NAME);
        let _ = std::fs::remove_file(&loaded);
        // before the read: a change between the two is seen at the next look
        let stamp = stamp_of(policy_path);
        let policy = Policy::load(policy_path);
        write_loaded(&loaded, &policy);
        let l = policy.limits.clone();
        let net = Arc::new(Net {
            policy_path: policy_path.to_path_buf(),
            policy: RwLock::new(policy),
            stamp: Mutex::new((stamp, Instant::now())),
            host: HostAddrs::new(),
            log,
            next_id: AtomicU64::new(1),
            tcp: Mutex::new(HashMap::new()),
            connects: Mutex::new(Bucket::new(
                f64::from(l.connects_per_s),
                2.0 * f64::from(l.connects_per_s),
            )),
            dns: Mutex::new(Bucket::new(
                f64::from(l.dns_per_s),
                2.0 * f64::from(l.dns_per_s),
            )),
            udp_bytes: Mutex::new(Bucket::new(
                l.udp_bytes_per_s as f64,
                l.udp_bytes_per_s as f64,
            )),
            flows: Mutex::new(Bucket::new(
                f64::from(l.udp_flows_per_s),
                2.0 * f64::from(l.udp_flows_per_s),
            )),
            udp: Mutex::new(HashMap::new()),
            pending_peer: Mutex::new(HashMap::new()),
            wake: pipe_pair()?,
            pair: Mutex::new(None),
            dns_inflight: AtomicUsize::new(0),
            handlers: AtomicUsize::new(0),
            overflow: AtomicUsize::new(0),
            slots: Mutex::new(HashMap::new()),
            host_gen: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            policy_gen: AtomicU64::new(0),
            tcp_rate: AtomicU64::new(l.tcp_bytes_per_s),
        });
        net.host.watch();
        let me = net.clone();
        std::thread::Builder::new()
            .name("udp".into())
            .spawn(move || me.udp_loop())?;
        Ok(net)
    }

    /// The policy, a change of its file included.
    pub fn policy(&self) -> Policy {
        self.look(Look::Changed);
        self.policy_now()
    }

    /// The policy in force, without looking at the file.
    fn policy_now(&self) -> Policy {
        self.policy
            .read()
            .map(|p| p.clone())
            .unwrap_or_else(|_| Policy::off())
    }

    /// Whether `app` may still reach `dst` under the policy in force (a connection set up
    /// while the policy changed: review finding 1c).
    fn still_allowed(&self, app: &str, dst: Option<SocketAddr>) -> bool {
        let p = self.policy_now();
        p.allows(app) && dst.is_none_or(|d| self.dest_ok(d, p.reach()).is_ok())
    }

    /// Re-read the policy file now.
    pub fn reload(&self) {
        self.look(Look::Full);
    }

    /// Re-read the policy file as `look` says; a change that takes access away cuts the live
    /// connections it covers. The lock is held until the change is in force: a request at the
    /// same moment waits for it instead of going on under the old policy (finding 177).
    fn look(&self, look: Look) {
        let Ok(mut s) = self.stamp.lock() else {
            return;
        };
        if look == Look::Often && s.1.elapsed() < Duration::from_millis(250) {
            return;
        }
        s.1 = Instant::now();
        let now = stamp_of(&self.policy_path);
        let changed = now != s.0;
        s.0 = now;
        if !changed && look != Look::Full {
            return;
        }
        let new = Policy::load(&self.policy_path);
        if self.policy_now() == new {
            return;
        }
        let loaded = self.policy_path.with_file_name(LOADED_NAME);
        let _ = std::fs::remove_file(&loaded);
        let old = match self.policy.write() {
            Ok(mut p) => std::mem::replace(&mut *p, new.clone()),
            Err(_) => return,
        };
        // before the cuts: whoever set up a connection meanwhile sees the change (connect)
        self.policy_gen.fetch_add(1, Ordering::SeqCst);
        let l = &new.limits;
        self.tcp_rate.store(l.tcp_bytes_per_s, Ordering::Relaxed);
        if let Ok(mut b) = self.flows.lock() {
            b.set(
                f64::from(l.udp_flows_per_s),
                2.0 * f64::from(l.udp_flows_per_s),
            );
        }
        if let Ok(mut b) = self.connects.lock() {
            b.set(
                f64::from(l.connects_per_s),
                2.0 * f64::from(l.connects_per_s),
            );
        }
        if let Ok(mut b) = self.dns.lock() {
            b.set(f64::from(l.dns_per_s), 2.0 * f64::from(l.dns_per_s));
        }
        if let Ok(mut b) = self.udp_bytes.lock() {
            b.set(l.udp_bytes_per_s as f64, l.udp_bytes_per_s as f64);
        }
        self.log.write(json!({"event": "policy", "internet": new.internet, "apps_off": new.apps_off, "lan": new.lan, "inbound": new.inbound, "limits": new.limits}));
        self.cut(|app| !new.allows(app), "switched off");
        if old.lan && !new.lan {
            self.cut_unreachable(Reach::default(), "LAN grant revoked");
        }
        write_loaded(&loaded, &new);
    }

    /// Cut the connections, and forget the UDP flows and peers, whose destination the policy
    /// now refuses under `reach` (a LAN grant revoked, or this Mac's networks changed).
    fn cut_unreachable(&self, reach: Reach, why: &str) {
        self.cut_where(|c| self.dest_ok(c.dst, reach).is_err(), why);
        // UDP flows there stop being allowed sources of replies
        if let Ok(mut u) = self.udp.lock() {
            for a in u.values_mut() {
                a.flows.retain(|d, _| self.dest_ok(*d, reach).is_ok());
                if a.peer.is_some_and(|d| self.dest_ok(d, reach).is_err()) {
                    a.peer = None;
                }
            }
        }
    }

    /// When this Mac's networks changed (an interface, a VPN's routes, a gateway: the
    /// routing socket marks the snapshot stale), connections set up before may now lead to
    /// the LAN: they are checked again as at a LAN revoke (security re-review, 2026-10-28).
    fn recheck_after_network_change(&self) {
        let g = self.host.refresh();
        if self.host_gen.swap(g, Ordering::AcqRel) != g {
            let reach = self.policy_now().reach();
            self.cut_unreachable(reach, "this Mac's networks changed");
        }
    }

    /// Cut every connection and association of the apps `off` says.
    fn cut(&self, off: impl Fn(&str) -> bool, why: &str) {
        self.cut_where(|c| off(&c.app), why);
        let gone: Vec<Assoc> = match self.udp.lock() {
            Ok(mut u) => {
                let keys: Vec<_> = u
                    .iter()
                    .filter(|(_, a)| off(&a.app))
                    .map(|(k, _)| *k)
                    .collect();
                keys.into_iter().filter_map(|k| u.remove(&k)).collect()
            }
            Err(_) => Vec::new(),
        };
        for a in gone {
            self.log_assoc(&a, why);
        }
        self.kick();
    }

    fn cut_where(&self, pred: impl Fn(&TcpConn) -> bool, why: &str) {
        let gone: Vec<(u64, TcpConn)> = match self.tcp.lock() {
            Ok(mut t) => {
                let ids: Vec<u64> = t.iter().filter(|(_, c)| pred(c)).map(|(k, _)| *k).collect();
                ids.into_iter()
                    .filter_map(|k| t.remove(&k).map(|c| (k, c)))
                    .collect()
            }
            Err(_) => Vec::new(),
        };
        for (id, c) in gone {
            // on our duplicate: the guest's descriptor sees the end
            cut_fd(&c.fd);
            if let Some(d) = &c.down {
                cut_fd(d);
            }
            self.log_tcp(id, &c, why);
        }
    }

    fn log_tcp(&self, id: u64, c: &TcpConn, end: &str) {
        let (out_b, in_b) = match &c.relay {
            Some(r) => (r.0.load(Ordering::Relaxed), r.1.load(Ordering::Relaxed)),
            None => tcp_bytes(c.fd.as_raw_fd())
                .map(|(t, r, _)| (t, r))
                .unwrap_or((0, 0)),
        };
        self.log.write(json!({
            "ts_ms": c.start_ms, "event": "tcp", "id": id, "app": c.app,
            "dst": c.dst.ip().to_string(), "port": c.dst.port(),
            "bytes_out": out_b, "bytes_in": in_b, "ms": c.t0.elapsed().as_millis() as u64,
            "end": end, "relay": c.relay.is_some(),
        }));
    }

    fn log_assoc(&self, a: &Assoc, end: &str) {
        for (dst, f) in &a.flows {
            self.log.write(json!({
                "ts_ms": f.first_ms, "event": "udp", "assoc": a.id, "app": a.app,
                "dst": dst.ip().to_string(), "port": dst.port(),
                "bytes_out": f.out_b, "bytes_in": f.in_b, "pkts_out": f.out_p, "pkts_in": f.in_p,
                "ms": f.last.duration_since(f.first).as_millis() as u64,
                "end": end,
            }));
        }
        if a.flows.is_empty() {
            self.log.write(json!({"ts_ms": a.start_ms, "event": "udp", "assoc": a.id, "app": a.app, "flows": 0, "end": end}));
        }
    }

    /// The destination check of a connect or a datagram ([`addr::check`]). Test builds may
    /// also allow the addresses a test put in [`TEST_ALLOW`] (local servers on loopback).
    fn dest_ok(&self, dst: SocketAddr, reach: Reach) -> Result<(), &'static str> {
        // (a loopback test server is allowed unless a test snapshot puts it on the Mac's
        // networks: tests of a network change)
        #[cfg(test)]
        if TEST_ALLOW.lock().map(|l| l.contains(&dst)).unwrap_or(false)
            && (reach.lan || !self.host.on_mac_network(dst.ip()))
        {
            return Ok(());
        }
        addr::check(dst.ip(), dst.port(), reach, &self.host)
    }

    fn kick(&self) {
        // SAFETY: a one-byte write to our own non-blocking pipe.
        unsafe { libc::write(self.wake.1.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
    }

    /// A slot for a request from process `pid`, or None (the request is dropped: a flood
    /// waits for no thread).
    ///
    /// - Regular: while fewer than [`HANDLERS`] are busy and the process holds fewer than
    ///   [`PID_HANDLERS`].
    /// - Overflow (close notices only): within the shared [`OVERFLOW`] and the process's
    ///   [`PID_OVERFLOW`], or within its reserve, one per live connection it asked for. Only
    ///   the requester may close a connection (review finding 1b), so a process flooding the
    ///   broker with lines it never finishes cannot take the slots another process's close
    ///   notices need (security review 4).
    fn admit(&self, pid: i32) -> Option<Slot> {
        let mut by = self.slots.lock().ok()?;
        let (h, o) = by.get(&pid).copied().unwrap_or((0, 0));
        let slot = if self.handlers.load(Ordering::Acquire) < HANDLERS && h < PID_HANDLERS {
            Slot::Regular
        } else if (self.overflow.load(Ordering::Acquire) < OVERFLOW && o < PID_OVERFLOW)
            || o < self.owned_by(pid)
        {
            Slot::Overflow
        } else {
            return None;
        };
        let e = by.entry(pid).or_insert((0, 0));
        match slot {
            Slot::Regular => {
                e.0 += 1;
                self.handlers.fetch_add(1, Ordering::AcqRel);
            }
            Slot::Overflow => {
                e.1 += 1;
                self.overflow.fetch_add(1, Ordering::AcqRel);
            }
        }
        Some(slot)
    }

    fn release(&self, pid: i32, slot: Slot) {
        let Ok(mut by) = self.slots.lock() else {
            return;
        };
        if let Some(e) = by.get_mut(&pid) {
            match slot {
                Slot::Regular => e.0 = e.0.saturating_sub(1),
                Slot::Overflow => e.1 = e.1.saturating_sub(1),
            }
            if *e == (0, 0) {
                by.remove(&pid);
            }
        }
        match slot {
            Slot::Regular => self.handlers.fetch_sub(1, Ordering::AcqRel),
            Slot::Overflow => self.overflow.fetch_sub(1, Ordering::AcqRel),
        };
    }

    /// How many live connections process `pid` asked for.
    fn owned_by(&self, pid: i32) -> usize {
        self.tcp
            .lock()
            .map(|t| t.values().filter(|c| c.owner == pid).count())
            .unwrap_or(0)
    }

    /// Serve one request connection from the environment, in the slot [`Net::admit`] gives
    /// it: dropping a close notice would leave the broker's duplicate of a closed connection
    /// open (review finding 2).
    pub fn handle(self: &Arc<Self>, sock: UnixStream) {
        let pid = peer_pid(&sock);
        let Some(slot) = self.admit(pid) else {
            return;
        };
        let over = slot == Slot::Overflow;
        let wait = if over { OVERFLOW_WAIT } else { REQUEST_WAIT };
        let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));
        if let Ok(r) = recv_line(&sock, Instant::now() + wait) {
            let req = wire::parse(&r.line);
            let reply = match req {
                // a close notice only, past the limit
                Some(req @ Request::Closed(_)) if over && r.fds == 0 => {
                    self.request(req, None, &sock)
                }
                _ if over => None,
                // descriptors the kernel cut off, more than one, or one where none belongs
                _ if r.truncated || r.fds > 1 => Some("NO bad request\n".to_string()),
                Some(req @ Request::Udp { .. }) => self.request(req, r.fd, &sock),
                Some(_) if r.fds > 0 => Some("NO bad request\n".to_string()),
                Some(req) => self.request(req, None, &sock),
                None => Some("NO bad request\n".to_string()),
            };
            if let Some(reply) = reply {
                let _ = (&sock).write_all(reply.as_bytes());
            }
        }
        self.release(pid, slot);
    }

    /// Answer one request; None when the reply was sent with a descriptor already.
    fn request(
        self: &Arc<Self>,
        req: Request,
        fd: Option<OwnedFd>,
        sock: &UnixStream,
    ) -> Option<String> {
        match req {
            Request::Resolve4(name) => Some(self.resolve(&name, "?", true)),
            Request::Resolve { name, app } => Some(self.resolve(&name, &app, false)),
            Request::Connect {
                ip,
                port,
                v6_socket,
                app,
                notifies,
            } => self.connect(SocketAddr::new(ip, port), v6_socket, &app, notifies, sock),
            Request::Closed(id) => Some(self.closed(id, peer_pid(sock))),
            Request::Reload => {
                self.look(Look::Changed);
                Some("OK\n".into())
            }
            Request::Udp { v6, port, app } => self.udp_register(v6, port, &app, fd, sock),
            Request::Peer { v6, port, peer } => {
                let peer = peer.map(|p| SocketAddr::new(addr::canonical(p.ip()), p.port()));
                if let Ok(mut u) = self.udp.lock()
                    && let Some(a) = u.get_mut(&(v6, port))
                {
                    a.peer = peer;
                }
                if let Ok(mut pp) = self.pending_peer.lock() {
                    if pp.len() >= 4096 {
                        pp.clear();
                    }
                    pp.insert((v6, port), peer);
                }
                Some("OK\n".into())
            }
        }
    }

    /// `X <id>`: the requester's socket is gone. Only the process that asked for the
    /// connection may say so, and the broker shuts its duplicate down before dropping it, so
    /// the connection really ends (review finding 1b: `X` used to drop the duplicate of any
    /// live connection, which then outlived the kill switch).
    fn closed(&self, id: u64, by: i32) -> String {
        let c = self.tcp.lock().ok().and_then(|mut t| {
            if t.get(&id).is_some_and(|c| c.owner == by) {
                t.remove(&id)
            } else {
                None
            }
        });
        match c {
            Some(c) => {
                cut_fd(&c.fd);
                if let Some(d) = &c.down {
                    cut_fd(d);
                }
                self.log_tcp(id, &c, "closed");
                "OK\n".into()
            }
            None => "NO no such connection\n".into(),
        }
    }

    // ---------- names ----------

    fn resolve(&self, name: &str, app: &str, v4_only: bool) -> String {
        self.resolve_with(name, app, v4_only, |n| {
            (n, 0u16)
                .to_socket_addrs()
                .map(|it| it.map(|a| a.ip()).collect())
                .unwrap_or_default()
        })
    }

    fn resolve_with(
        &self,
        name: &str,
        app: &str,
        v4_only: bool,
        lookup: impl FnOnce(&str) -> Vec<IpAddr>,
    ) -> String {
        let p = self.policy();
        let t = Instant::now();
        let refuse = |why: &str| {
            let shown: String = name.chars().take(253).collect();
            self.log
                .refused(json!({"proto": "dns", "app": app, "name": shown, "reason": why}));
            "NO\n".to_string()
        };
        if !p.allows(app) {
            return refuse("internet off");
        }
        if !addr::valid_name(name) {
            return refuse("not a host name");
        }
        if !p.lan && addr::local_only_name(name) {
            return refuse("local-only name (no LAN grant)");
        }
        if p.denies(name) {
            return refuse(STORE_HOST_REFUSED);
        }
        if !self.dns.lock().map(|mut b| b.take(1.0)).unwrap_or(false) {
            return refuse("lookup rate limit");
        }
        let found = lookup(name);
        // the policy may have changed while the lookup ran (finding 177)
        let p = self.policy();
        if !p.allows(app) {
            return refuse("switched off");
        }
        let mut ips: Vec<IpAddr> = Vec::new();
        let v4_only = v4_only || !self.host.has_public_v6();
        for ip in found {
            let ip = addr::canonical(ip);
            if (v4_only && !ip.is_ipv4()) || ips.contains(&ip) {
                continue;
            }
            if addr::check(ip, 1, p.reach(), &self.host).is_ok() && ips.len() < 16 {
                ips.push(ip);
            }
        }
        self.log.write(json!({"event": "dns", "app": app, "name": name, "answers": ips.len(), "ms": t.elapsed().as_millis() as u64, "via": "resolver"}));
        if ips.is_empty() {
            return "NO\n".into();
        }
        let s: Vec<String> = ips.iter().map(|i| i.to_string()).collect();
        format!("OK {}\n", s.join(" "))
    }

    // ---------- TCP ----------

    fn connect(
        self: &Arc<Self>,
        dst: SocketAddr,
        v6_socket: bool,
        app: &str,
        notifies: bool,
        sock: &UnixStream,
    ) -> Option<String> {
        // read before the policy: a change after this is seen below (review finding 1c)
        let gen0 = self.policy_gen.load(Ordering::SeqCst);
        let p = self.policy();
        let dst = SocketAddr::new(addr::canonical(dst.ip()), dst.port());
        let refuse = |why: &str| {
            self.log.refused(json!({"proto": "tcp", "app": app, "dst": dst.ip().to_string(), "port": dst.port(), "reason": why}));
            Some(format!("NO {why}\n"))
        };
        if !notifies {
            // patch 0038's request never says when the socket goes: the broker could keep no
            // duplicate, so neither the kill switch nor the log would reach the connection
            // (review finding 1a)
            return refuse("an engine without close notifications (engine lane patch 0001)");
        }
        if !p.allows(app) {
            return refuse("internet off");
        }
        // the snapshot the check below reads (a change after it is caught below)
        let host_gen0 = self.host.refresh();
        if let Err(why) = self.dest_ok(dst, p.reach()) {
            return refuse(why);
        }
        if dst.is_ipv6() && !v6_socket {
            return refuse("IPv6 destination on an IPv4 socket");
        }
        if dst.is_ipv6() && !self.host.has_public_v6() {
            return refuse("no IPv6 on this Mac's network");
        }
        if !self
            .connects
            .lock()
            .map(|mut b| b.take(1.0))
            .unwrap_or(false)
        {
            return refuse("connection rate limit");
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let owner = peer_pid(sock);
        let relay = p.limits.tcp_bytes_per_s > 0;
        // the host socket: an IPv6 one for a dual-mode guest socket (the relay's upstream: by
        // the destination's family)
        let fam_v6 = if relay { dst.is_ipv6() } else { v6_socket };
        let Some((s, dup)) = host_tcp(fam_v6) else {
            return refuse("no socket");
        };
        // relay mode: the loopback pair the guest gets one end of
        let pair = if relay {
            match self.pair() {
                Ok(p) => Some(p),
                Err(_) => return refuse("relay"),
            }
        } else {
            None
        };
        let down_dup = match &pair {
            Some((_, down)) => match dup_fd(down) {
                Some(d) => Some(d),
                None => return refuse("no descriptor"),
            },
            None => None,
        };
        let counters = relay.then(|| Arc::new((AtomicU64::new(0), AtomicU64::new(0))));
        let (ss, len) = to_raw(dst, fam_v6);
        // in the table before the connect starts: the limit counts connections still
        // connecting, and the kill switch reaches it from now on
        let failed = {
            let Ok(mut t) = self.tcp.lock() else {
                return refuse("no socket");
            };
            // under the table's lock, as in udp_register: a connection is either cut by
            // `shutdown` or never made, so none outlives "stopped"
            if self.stopping.load(Ordering::Acquire) {
                drop(t);
                return refuse("broker stopping");
            }
            if t.len() >= p.limits.max_tcp {
                drop(t);
                return refuse("connection limit");
            }
            // a change whose cut ran before the insert: not one packet leaves (finding 177)
            if self.policy_gen.load(Ordering::SeqCst) != gen0 && !self.still_allowed(app, Some(dst))
            {
                drop(t);
                return refuse("switched off");
            }
            t.insert(
                id,
                TcpConn {
                    fd: dup,
                    down: down_dup,
                    owner,
                    app: app.into(),
                    dst,
                    start_ms: now_ms(),
                    t0: Instant::now(),
                    relay: counters.clone(),
                },
            );
            // SAFETY: a valid sockaddr of `len` bytes. It never blocks, and under the lock the
            // cut finds a socket that is connecting, which it can end.
            let r = unsafe { libc::connect(s.as_raw_fd(), (&raw const ss).cast(), len) };
            (r != 0)
                .then(io::Error::last_os_error)
                .filter(|e| e.raw_os_error() != Some(libc::EINPROGRESS))
        };
        let forget = |why: &str| {
            let c = self.tcp.lock().ok().and_then(|mut t| t.remove(&id));
            if let Some(c) = &c {
                cut_fd(&c.fd);
                if let Some(d) = &c.down {
                    cut_fd(d);
                }
            }
            drop(c);
            refuse(why)
        };
        if let Some(e) = failed {
            let _ = forget(&format!("connect: {e}"));
            return Some(format!("NO connect {}\n", e.raw_os_error().unwrap_or(0)));
        }
        // a change of the file nobody has read yet counts too (finding 177)
        self.look(Look::Changed);
        // a policy change since the check: the cut took the entry out, or it came before the
        // insert and the generation says so; either way the connection never reaches the guest
        let present = self
            .tcp
            .lock()
            .map(|t| t.contains_key(&id))
            .unwrap_or(false);
        if !present {
            return refuse("switched off");
        }
        if self.policy_gen.load(Ordering::SeqCst) != gen0 && !self.still_allowed(app, Some(dst)) {
            return forget("switched off");
        }
        // this Mac's networks changed since the check (the tick's re-check may have run
        // before the insert): the destination is checked again (re-review of 5d25e551)
        if self.host.refresh() != host_gen0 && self.dest_ok(dst, self.policy_now().reach()).is_err()
        {
            return forget("this Mac's networks changed");
        }
        let reply = format!("OK {id}\n");
        match pair {
            None => {
                if !send_fd(sock, reply.as_bytes(), &s, HANDOVER_WAIT) {
                    let _ = forget("handover failed");
                    return None;
                }
            }
            Some((client, down)) => {
                if !send_fd(sock, reply.as_bytes(), &client, HANDOVER_WAIT) {
                    let _ = forget("handover failed");
                    return None;
                }
                drop(client);
                let me = self.clone();
                let app_s = app.to_string();
                let counters = counters.unwrap_or_default();
                let spawned = std::thread::Builder::new()
                    .name("relay".into())
                    .spawn(move || me.relay(id, down, s, dst, app_s, counters));
                if spawned.is_err() {
                    // the closure (both ends of the relay) is dropped: the guest reads EOF
                    let _ = forget("no thread for the relay");
                }
            }
        }
        None
    }

    /// A loopback TCP pair: (end for the environment, end the broker relays).
    fn pair(&self) -> io::Result<(TcpStream, TcpStream)> {
        let mut g = self
            .pair
            .lock()
            .map_err(|_| io::Error::other("pair lock"))?;
        if g.is_none() {
            *g = Some(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?);
        }
        let l = g.as_ref().ok_or_else(|| io::Error::other("no listener"))?;
        let client = TcpStream::connect(l.local_addr()?)?;
        let want = client.local_addr()?;
        for _ in 0..8 {
            let (s, peer) = l.accept()?;
            if peer == want {
                return Ok((client, s));
            }
        }
        Err(io::Error::other("loopback pair mismatch"))
    }

    /// Relay mode: wait for the upstream connect the broker started, then copy both ways at
    /// the environment's TCP rate (re-read as it changes: review finding 8).
    fn relay(
        self: Arc<Self>,
        id: u64,
        down: TcpStream,
        up: OwnedFd,
        dst: SocketAddr,
        app: String,
        counters: Arc<(AtomicU64, AtomicU64)>,
    ) {
        let fail = |why: String| {
            self.log.refused(json!({"proto": "tcp", "app": app, "dst": dst.ip().to_string(), "port": dst.port(), "reason": why}));
            let _ = down.shutdown(Shutdown::Both);
            self.relay_done(id);
        };
        #[cfg(test)]
        while TEST_HOLD.lock().map(|h| h.contains(&dst)).unwrap_or(false) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Err(e) = wait_connected(&up, Duration::from_secs(20)) {
            fail(format!("connect: {e}"));
            return;
        }
        let up = TcpStream::from(up);
        let _ = up.set_nonblocking(false);
        let _ = up.set_nodelay(true);
        let _ = down.set_nodelay(true);
        let (d2, u2) = match (down.try_clone(), up.try_clone()) {
            (Ok(d), Ok(u)) => (d, u),
            (Err(e), _) | (_, Err(e)) => {
                fail(format!("relay: {e}"));
                return;
            }
        };
        let (me, c2) = (self.clone(), counters.clone());
        let back = std::thread::Builder::new()
            .name("relay-back".into())
            .spawn(move || pump(u2, d2, &me.tcp_rate, &c2.1));
        let Ok(back) = back else {
            let _ = up.shutdown(Shutdown::Both);
            fail("relay: no thread".into());
            return;
        };
        pump(down, up, &self.tcp_rate, &counters.0);
        let _ = back.join();
        self.relay_done(id);
    }

    fn relay_done(&self, id: u64) {
        let c = self.tcp.lock().ok().and_then(|mut t| t.remove(&id));
        if let Some(c) = c {
            cut_fd(&c.fd);
            if let Some(d) = &c.down {
                cut_fd(d);
            }
            self.log_tcp(id, &c, "closed");
        }
    }

    // ---------- UDP ----------

    fn udp_register(
        self: &Arc<Self>,
        v6: bool,
        port: u16,
        app: &str,
        x: Option<OwnedFd>,
        sock: &UnixStream,
    ) -> Option<String> {
        let gen0 = self.policy_gen.load(Ordering::SeqCst);
        let p = self.policy();
        let refuse = |why: &str| {
            self.log
                .refused(json!({"proto": "udp", "app": app, "port": port, "reason": why}));
            Some(format!("NO {why}\n"))
        };
        if !p.allows(app) {
            return refuse("internet off");
        }
        let Some(x) = x.filter(|x| is_unix_dgram_connected(x.as_raw_fd())) else {
            return refuse("no delivery socket");
        };
        set_nonblock(x.as_raw_fd());
        set_cloexec(x.as_raw_fd());
        let mut u = self.udp.lock().ok()?;
        // under the table's lock: `shutdown` sets `stopping` before it drains the table, so an
        // association is either drained (ended) by it or never made
        if self.stopping.load(Ordering::Acquire) {
            drop(u);
            return refuse("broker stopping");
        }
        if let Some(a) = u.get_mut(&(v6, port)) {
            // another process of the environment (or the same after a restart) shares the socket
            a.x = Arc::new(x);
            a.last = Instant::now();
            let g = dup_fd(&a.g);
            let tag = a.tag;
            drop(u);
            let Some(g) = g else {
                return Some("NO\n".into());
            };
            send_fd(
                sock,
                format!("OK {}\n", wire::tag_hex(&tag)).as_bytes(),
                &g,
                HANDOVER_WAIT,
            );
            return None;
        }
        if u.len() >= p.limits.max_udp {
            drop(u);
            return refuse("UDP socket limit");
        }
        if !self
            .connects
            .lock()
            .map(|mut b| b.take(1.0))
            .unwrap_or(false)
        {
            drop(u);
            return refuse("connection rate limit");
        }
        let mut sp = [0i32; 2];
        // SAFETY: socketpair writes two descriptors into sp.
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, sp.as_mut_ptr()) } != 0 {
            return Some("NO\n".into());
        }
        // SAFETY: both are ours.
        let (g, t) = unsafe { (OwnedFd::from_raw_fd(sp[0]), OwnedFd::from_raw_fd(sp[1])) };
        for fd in [&g, &t] {
            set_cloexec(fd.as_raw_fd());
            setopt_int(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, 256 << 10);
            setopt_int(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, 1 << 20);
        }
        set_nonblock(t.as_raw_fd());
        let (h, h_v6) = match host_udp() {
            Some(h) => h,
            None => return Some("NO\n".into()),
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let peer = self
            .pending_peer
            .lock()
            .ok()
            .and_then(|pp| pp.get(&(v6, port)).copied().flatten());
        let gd = dup_fd(&g);
        let tag = random_tag();
        u.insert(
            (v6, port),
            Assoc {
                id,
                app: app.into(),
                t: Arc::new(t),
                g,
                x: Arc::new(x),
                h,
                h_v6,
                tag,
                peer,
                flows: HashMap::new(),
                last: Instant::now(),
                start_ms: now_ms(),
            },
        );
        drop(u);
        self.look(Look::Changed);
        // a policy change since the check (its cut may have run before the insert)
        if self.policy_gen.load(Ordering::SeqCst) != gen0 && !self.still_allowed(app, None) {
            self.drop_assoc((v6, port), "switched off");
            return refuse("internet off");
        }
        // cut by a change that is undone already: its channel is gone
        if !(self.udp.lock()).is_ok_and(|u| u.get(&(v6, port)).is_some_and(|a| a.id == id)) {
            return refuse("switched off");
        }
        self.kick();
        let Some(gd) = gd else {
            return Some("NO\n".into());
        };
        send_fd(
            sock,
            format!("OK {}\n", wire::tag_hex(&tag)).as_bytes(),
            &gd,
            HANDOVER_WAIT,
        );
        None
    }

    fn udp_loop(self: Arc<Self>) {
        let mut buf = vec![0u8; 65536 + HDR_LEN];
        let mut idle_check = Instant::now();
        while !self.stopping.load(Ordering::Relaxed) {
            // (key, fd, which: 0 = guest channel, 1 = host socket)
            let mut fds = vec![libc::pollfd {
                fd: self.wake.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            let mut keys = vec![((false, 0u16), 2u8)];
            if let Ok(u) = self.udp.lock() {
                for (k, a) in u.iter() {
                    fds.push(libc::pollfd {
                        fd: a.t.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    keys.push((*k, 0));
                    fds.push(libc::pollfd {
                        fd: a.h.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                    keys.push((*k, 1));
                }
            }
            // SAFETY: fds is a live array of pollfd.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 1000) };
            if n < 0 && errno() != libc::EINTR {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            if fds[0].revents != 0 {
                let mut junk = [0u8; 64];
                // SAFETY: draining our own pipe.
                while unsafe {
                    libc::read(
                        self.wake.0.as_raw_fd(),
                        junk.as_mut_ptr().cast(),
                        junk.len(),
                    )
                } > 0
                {}
            }
            for (i, pfd) in fds.iter().enumerate().skip(1) {
                if pfd.revents == 0 {
                    continue;
                }
                let (key, which) = keys[i];
                if which == 0 {
                    self.on_guest(key, &mut buf);
                } else {
                    self.on_net(key, &mut buf);
                }
            }
            if idle_check.elapsed() > Duration::from_secs(5) {
                idle_check = Instant::now();
                let gone: Vec<Assoc> = match self.udp.lock() {
                    Ok(mut u) => {
                        let keys: Vec<_> = u
                            .iter()
                            .filter(|(_, a)| a.last.elapsed() > UDP_IDLE)
                            .map(|(k, _)| *k)
                            .collect();
                        keys.into_iter().filter_map(|k| u.remove(&k)).collect()
                    }
                    Err(_) => Vec::new(),
                };
                for a in gone {
                    self.log_assoc(&a, "idle");
                }
            }
        }
    }

    fn drop_assoc(&self, key: (bool, u16), why: &str) {
        let a = self.udp.lock().ok().and_then(|mut u| u.remove(&key));
        if let Some(a) = a {
            self.log_assoc(&a, why);
        }
    }

    /// Datagrams the guest sent on its channel: to the internet, or to the DNS proxy.
    fn on_guest(self: &Arc<Self>, key: (bool, u16), buf: &mut [u8]) {
        for _ in 0..64 {
            let (t, app) = match self.udp.lock() {
                Ok(u) => match u.get(&key) {
                    Some(a) => (a.t.clone(), a.app.clone()),
                    None => return,
                },
                Err(_) => return,
            };
            // SAFETY: recv into our buffer on a descriptor we hold a reference to.
            let n = unsafe {
                libc::recv(
                    t.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                return;
            }
            let n = n as usize;
            let Some(hdr) = UdpHdr::decode(&buf[..n]) else {
                continue;
            };
            let payload = &buf[HDR_LEN..n];
            self.look(Look::Often);
            let (allowed, reach, max_flows) = match self.policy.read() {
                Ok(p) => (p.allows(&app), p.reach(), p.limits.udp_max_flows),
                Err(_) => return,
            };
            let peer = match self.udp.lock() {
                Ok(mut u) => match u.get_mut(&key) {
                    Some(a) => {
                        a.last = Instant::now();
                        a.peer
                    }
                    None => return,
                },
                Err(_) => return,
            };
            let Some(dst) = hdr.0.or(peer) else {
                continue;
            };
            let dst = SocketAddr::new(addr::canonical(dst.ip()), dst.port());
            if !allowed {
                self.log.refused(json!({"proto": "udp", "app": app, "dst": dst.ip().to_string(), "port": dst.port(), "reason": "internet off"}));
                continue;
            }
            if dst == DNS_PROXY {
                self.dns_proxy(key, payload, &app);
                continue;
            }
            if let Err(why) = self.dest_ok(dst, reach) {
                self.log.refused(json!({"proto": "udp", "app": app, "dst": dst.ip().to_string(), "port": dst.port(), "reason": why}));
                continue;
            }
            if !self
                .udp_bytes
                .lock()
                .map(|mut b| b.take(payload.len() as f64 + UDP_OVERHEAD))
                .unwrap_or(false)
            {
                continue; // over the bandwidth limit: dropped, as a congested link drops
            }
            let Ok(mut u) = self.udp.lock() else {
                return;
            };
            let Some(a) = u.get_mut(&key) else {
                return;
            };
            if dst.is_ipv6() && (!a.h_v6 || !self.host.has_public_v6()) {
                continue;
            }
            if !a.flows.contains_key(&dst) {
                if !self.flows.lock().map(|mut b| b.take(1.0)).unwrap_or(false) {
                    let why = json!({"proto": "udp", "app": a.app, "dst": dst.ip().to_string(), "port": dst.port(), "reason": "new flow rate limit"});
                    drop(u);
                    self.log.refused(why);
                    continue;
                }
                evict_oldest(&mut a.flows, max_flows);
                // a new flow: logged when it starts (its totals when the association ends)
                self.log.opened(json!({"assoc": a.id, "app": a.app, "dst": dst.ip().to_string(), "port": dst.port()}));
            }
            let f = a.flows.entry(dst).or_insert_with(Flow::new);
            f.out_b += payload.len() as u64;
            f.out_p += 1;
            f.last = Instant::now();
            let (ss, len) = to_raw(dst, a.h_v6);
            // SAFETY: sendto on our host socket with a valid sockaddr.
            unsafe {
                libc::sendto(
                    a.h.as_raw_fd(),
                    payload.as_ptr().cast(),
                    payload.len(),
                    libc::MSG_DONTWAIT,
                    (&raw const ss).cast(),
                    len,
                )
            };
        }
    }

    /// Datagrams from the internet to an association's host socket.
    fn on_net(&self, key: (bool, u16), buf: &mut [u8]) {
        let Ok((inbound, max_flows, p)) = self
            .policy
            .read()
            .map(|p| (p.inbound, p.limits.udp_max_flows, p.clone()))
        else {
            return;
        };
        for _ in 0..64 {
            let Ok(mut u) = self.udp.lock() else {
                return;
            };
            let Some(a) = u.get_mut(&key) else {
                return;
            };
            if !p.allows(&a.app) {
                // switched off meanwhile (an association set up while the switch went off)
                drop(u);
                self.drop_assoc(key, "switched off");
                return;
            }
            // SAFETY: sockaddr_storage is plain data.
            let mut ss: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let mut sl = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            // SAFETY: recvfrom into our buffer (after the header's room) on our host socket.
            let n = unsafe {
                libc::recvfrom(
                    a.h.as_raw_fd(),
                    buf[HDR_LEN..].as_mut_ptr().cast(),
                    buf.len() - HDR_LEN,
                    libc::MSG_DONTWAIT,
                    (&raw mut ss).cast(),
                    &mut sl,
                )
            };
            if n < 0 {
                return;
            }
            let n = n as usize;
            let Some(src) = from_raw(&ss) else {
                continue;
            };
            let known = a.flows.contains_key(&src);
            if !known && !inbound {
                continue; // not a reply: nobody in the environment sent there
            }
            if !self
                .udp_bytes
                .lock()
                .map(|mut b| b.take(n as f64 + UDP_OVERHEAD))
                .unwrap_or(false)
            {
                continue;
            }
            if !known {
                // a stranger under the inbound grant: a new flow, rate-limited and bounded as
                // the guest's own (review finding 7)
                if !self.flows.lock().map(|mut b| b.take(1.0)).unwrap_or(false) {
                    continue;
                }
                evict_oldest(&mut a.flows, max_flows);
                self.log.opened(json!({"assoc": a.id, "app": a.app, "dst": src.ip().to_string(), "port": src.port(), "inbound": true}));
            }
            let f = a.flows.entry(src).or_insert_with(Flow::new);
            f.in_b += n as u64;
            f.in_p += 1;
            f.last = Instant::now();
            a.last = Instant::now();
            let hdr = UdpHdr(Some(src)).encode(a.tag);
            buf[..HDR_LEN].copy_from_slice(&hdr);
            let x = a.x.clone();
            drop(u);
            // SAFETY: send on the delivery socket the guest connected (no address).
            let r = unsafe {
                libc::send(
                    x.as_raw_fd(),
                    buf.as_ptr().cast(),
                    HDR_LEN + n,
                    libc::MSG_DONTWAIT,
                )
            };
            if r < 0 {
                match errno() {
                    libc::EAGAIN | libc::ENOBUFS => {} // the guest's queue is full: dropped
                    _ => {
                        // the guest's socket is gone
                        self.drop_assoc(key, "socket closed");
                        return;
                    }
                }
            }
        }
    }

    // ---------- the DNS proxy ----------

    fn dns_proxy(self: &Arc<Self>, key: (bool, u16), query: &[u8], app: &str) {
        if self.dns_inflight.load(Ordering::Relaxed) >= DNS_INFLIGHT {
            return; // dropped: the client retries
        }
        let (x, tag) = match self.udp.lock() {
            Ok(u) => match u.get(&key) {
                Some(a) => (a.x.clone(), a.tag),
                None => return,
            },
            Err(_) => return,
        };
        self.dns_inflight.fetch_add(1, Ordering::AcqRel);
        let me = self.clone();
        let q = query.to_vec();
        let app = app.to_string();
        let spawned = std::thread::Builder::new()
            .name("dns".into())
            .spawn(move || {
                let reply = me.dns_answer(&q, &app);
                if let Some(r) = reply {
                    let hdr = UdpHdr(Some(DNS_PROXY)).encode(tag);
                    let _ = send_framed(x.as_raw_fd(), &hdr, &r);
                }
                me.dns_inflight.fetch_sub(1, Ordering::AcqRel);
            });
        if spawned.is_err() {
            self.dns_inflight.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// The response to one DNS query (None: no reply at all, for input that is not DNS).
    pub fn dns_answer(&self, q: &[u8], app: &str) -> Option<Vec<u8>> {
        self.dns_answer_with(q, app, |name, qtype| {
            super::dnssd::query(name, qtype, Duration::from_secs(5))
        })
    }

    fn dns_answer_with(
        &self,
        q: &[u8],
        app: &str,
        lookup: impl FnOnce(&str, u16) -> super::dnssd::Found,
    ) -> Option<Vec<u8>> {
        let t = Instant::now();
        let Some(qn) = wire::parse_query(q) else {
            return wire::build_error(q, wire::RCODE_FORMERR);
        };
        let max = if u16::from_be_bytes([q[10], q[11]]) > 0 {
            1232
        } else {
            512
        };
        let p = self.policy();
        let respond = |rcode: u16, rrs: &[Rr], why: &str| {
            self.log.write(json!({"event": "dns", "app": app, "name": qn.name, "qtype": qn.qtype, "answers": rrs.len(), "rcode": rcode, "ms": t.elapsed().as_millis() as u64, "via": "proxy", "note": why}));
            Some(wire::build_response(q, &qn, rcode, rrs, max))
        };
        if qn.qclass != 1 {
            return respond(wire::RCODE_NOTIMP, &[], "class");
        }
        if !p.allows(app) || !addr::valid_name(&qn.name) {
            return respond(wire::RCODE_REFUSED, &[], "refused");
        }
        if !p.lan && addr::local_only_name(&qn.name) {
            return respond(wire::RCODE_NXDOMAIN, &[], "local-only name");
        }
        if p.denies(&qn.name) {
            self.log.refused(
                json!({"proto": "dns", "app": app, "name": qn.name, "reason": STORE_HOST_REFUSED}),
            );
            return respond(wire::RCODE_REFUSED, &[], "store sign-in host");
        }
        if !self.dns.lock().map(|mut b| b.take(1.0)).unwrap_or(false) {
            return respond(wire::RCODE_REFUSED, &[], "rate limit");
        }
        if qn.qtype == wire::QTYPE_ANY {
            return respond(wire::RCODE_NOTIMP, &[], "ANY");
        }
        let found = lookup(&qn.name, qn.qtype);
        // the policy may have changed while the lookup ran (finding 177)
        let p = self.policy();
        if !p.allows(app) {
            return respond(wire::RCODE_REFUSED, &[], "switched off");
        }
        if found.failed && found.records.is_empty() {
            return respond(wire::RCODE_SERVFAIL, &[], "resolver");
        }
        if found.no_name && found.records.is_empty() {
            return respond(wire::RCODE_NXDOMAIN, &[], "");
        }
        // answers that point at or name the LAN or this Mac are left out (DNS rebinding, and
        // the LAN's names and addresses are not the internet's to read)
        let rrs: Vec<Rr> = found
            .records
            .into_iter()
            .filter(|rr| self.keep_answer(rr, &p))
            .collect();
        respond(0, &rrs, "")
    }

    /// Whether a DNS proxy answer may reach the guest:
    /// - A/AAAA: the address passes the destination check (DNS rebinding);
    /// - names in the record (CNAME, DNAME, NS, PTR, MX, SRV, SVCB/HTTPS targets): not
    ///   local-only names (`.local`, single labels, private reverse zones...) unless the LAN is
    ///   granted;
    /// - SVCB/HTTPS address hints: each passes the destination check;
    /// - TXT: no IP literal in it is a private, link-local or loopback address or this Mac's,
    ///   unless the LAN is granted (review finding 9).
    ///
    /// A record of those types that does not parse is left out.
    fn keep_answer(&self, rr: &Rr, p: &Policy) -> bool {
        let reach = p.reach();
        let ip_ok = |ip: IpAddr| addr::check(ip, 1, reach, &self.host).is_ok();
        let name_ok = |at: usize| match rdata_name(&rr.rdata, at) {
            Some((n, _)) => p.lan || n.is_empty() || !addr::local_only_name(&n),
            None => false,
        };
        let d = &rr.rdata;
        match rr.rtype {
            wire::QTYPE_A => {
                d.len() == 4 && ip_ok(IpAddr::V4(Ipv4Addr::new(d[0], d[1], d[2], d[3])))
            }
            wire::QTYPE_AAAA => {
                d.len() == 16 && {
                    let mut o = [0u8; 16];
                    o.copy_from_slice(d);
                    ip_ok(IpAddr::V6(Ipv6Addr::from(o)))
                }
            }
            // CNAME, NS, PTR, DNAME: a name
            5 | 2 | 12 | 39 => name_ok(0),
            // MX: preference, name
            15 => name_ok(2),
            // SRV: priority, weight, port, target
            33 => name_ok(6),
            // SVCB, HTTPS: priority, target, parameters
            64 | 65 => {
                if d.len() < 3 || !name_ok(2) {
                    return false;
                }
                let Some((_, mut at)) = rdata_name(d, 2) else {
                    return false;
                };
                while at < d.len() {
                    let Some(h) = d.get(at..at + 4) else {
                        return false;
                    };
                    let key = u16::from_be_bytes([h[0], h[1]]);
                    let len = usize::from(u16::from_be_bytes([h[2], h[3]]));
                    let Some(v) = d.get(at + 4..at + 4 + len) else {
                        return false;
                    };
                    let ok = match key {
                        // ipv4hint
                        4 => {
                            v.len() % 4 == 0
                                && v.chunks(4).all(|c| {
                                    ip_ok(IpAddr::V4(Ipv4Addr::new(c[0], c[1], c[2], c[3])))
                                })
                        }
                        // ipv6hint
                        6 => {
                            v.len() % 16 == 0
                                && v.chunks(16).all(|c| {
                                    let mut o = [0u8; 16];
                                    o.copy_from_slice(c);
                                    ip_ok(IpAddr::V6(Ipv6Addr::from(o)))
                                })
                        }
                        _ => true,
                    };
                    if !ok {
                        return false;
                    }
                    at += 4 + len;
                }
                true
            }
            // TXT
            16 => p.lan || !txt_names_local(d, &self.host),
            _ => true,
        }
    }

    /// The watchdog's tick: policy changes; connections that ended without the guest's close
    /// notification yet (reset, refused, timed out: TCPS_CLOSED) are logged and forgotten
    /// (closing the broker's duplicate of a closed socket changes nothing for the guest).
    /// Whether the broker is stopping ([`Net::shutdown`]).
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    pub fn tick(&self) {
        self.reload();
        self.recheck_after_network_change();
        let dead: Vec<(u64, TcpConn)> = match self.tcp.lock() {
            Ok(mut t) => {
                let ids: Vec<u64> = t
                    .iter()
                    .filter(|(_, c)| {
                        // (a connection's first second: its connect may not have started yet)
                        c.relay.is_none()
                            && c.t0.elapsed() > Duration::from_secs(1)
                            && matches!(tcp_bytes(c.fd.as_raw_fd()), Some((_, _, 0)))
                    })
                    .map(|(k, _)| *k)
                    .collect();
                ids.into_iter()
                    .filter_map(|k| t.remove(&k).map(|c| (k, c)))
                    .collect()
            }
            Err(_) => Vec::new(),
        };
        for (id, c) in dead {
            self.log_tcp(id, &c, "reset or failed");
        }
    }

    /// The broker is stopping: cut every live connection (a handed-over socket is the
    /// environment's own and would outlive the broker, beyond every later switch: security
    /// review 1, 2026-10-28) and end every association, logging each.
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        let all: Vec<(u64, TcpConn)> = self
            .tcp
            .lock()
            .map(|mut t| t.drain().collect())
            .unwrap_or_default();
        for (id, c) in all {
            cut_fd(&c.fd);
            if let Some(d) = &c.down {
                cut_fd(d);
            }
            self.log_tcp(id, &c, "environment stopped");
        }
        let all: Vec<Assoc> = self
            .udp
            .lock()
            .map(|mut u| u.drain().map(|(_, a)| a).collect())
            .unwrap_or_default();
        for a in all {
            self.log_assoc(&a, "environment stopped");
        }
    }

    /// Live counts (tests and status).
    pub fn counts(&self) -> (usize, usize) {
        (
            self.tcp.lock().map(|t| t.len()).unwrap_or(0),
            self.udp.lock().map(|u| u.len()).unwrap_or(0),
        )
    }
}

/// The broker holds a duplicate of every connection it made and two descriptors per UDP
/// association: raise its descriptor limit from macOS's default 256 (to the hard limit, at most
/// 16384).
pub fn raise_nofile() {
    // SAFETY: getrlimit/setrlimit on this process with a local struct.
    unsafe {
        let mut r: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) == 0 {
            let want = r.rlim_max.min(16384);
            if r.rlim_cur < want {
                r.rlim_cur = want;
                libc::setrlimit(libc::RLIMIT_NOFILE, &r);
            }
        }
    }
}

/// Record the policy in force (`p` whole or not at all; without it a controller waits in vain).
fn write_loaded(p: &Path, policy: &Policy) {
    let tmp = p.with_extension("loaded.tmp");
    if let Ok(b) = serde_json::to_vec(policy)
        && std::fs::write(&tmp, b).is_ok()
    {
        let _ = std::fs::rename(&tmp, p);
    }
}

fn stamp_of(p: &Path) -> Option<(SystemTime, u64)> {
    std::fs::metadata(p)
        .ok()
        .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()))
}

/// A domain name in uncompressed wire form at `at` in `rdata` (as mDNSResponder hands records
/// over): the name, lowercased, without the final dot ("" for the root), and where it ends.
/// None for a compression pointer, a bad label or a name past the record.
fn rdata_name(rdata: &[u8], mut at: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    loop {
        let l = usize::from(*rdata.get(at)?);
        at += 1;
        if l == 0 {
            return Some((name, at));
        }
        if l > 63 || name.len() + l + 1 > 254 {
            return None;
        }
        let label = rdata.get(at..at + l)?;
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&String::from_utf8_lossy(label).to_ascii_lowercase());
        at += l;
    }
}

/// Whether a TXT record's strings hold an IP literal that names the LAN or this Mac (private,
/// link-local, loopback, cloud metadata, or one of this Mac's addresses): e.g. an SPF record's
/// `ip4:192.168.1.0/24`, or an internal service's address.
fn txt_names_local(rdata: &[u8], host: &HostAddrs) -> bool {
    let mut at = 0;
    while at < rdata.len() {
        let l = usize::from(rdata[at]);
        let Some(text) = rdata.get(at + 1..at + 1 + l) else {
            return true; // malformed: left out
        };
        at += 1 + l;
        let text = String::from_utf8_lossy(text);
        for tok in text.split(|c: char| !(c.is_ascii_hexdigit() || c == '.' || c == ':')) {
            let tok = tok.trim_matches('.');
            // "ip4:10.0.0.0" and "ip6:fd00::" split as "4:10.0.0.0" and "6:fd00::"
            let after = tok.split_once(':').map(|(_, r)| r);
            for cand in std::iter::once(tok).chain(after) {
                let Ok(ip) = cand.parse::<IpAddr>() else {
                    continue;
                };
                let ip = addr::canonical(ip);
                if addr::is_metadata(ip)
                    || host.is_own(ip)
                    || host.on_mac_network(ip)
                    || host.is_broadcast(ip)
                    || matches!(
                        addr::classify(ip),
                        addr::Class::Private | addr::Class::LinkLocal | addr::Class::Loopback
                    )
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Make room for one more flow: forget the oldest past `max` (it stops being an allowed source
/// of replies).
fn evict_oldest(flows: &mut HashMap<SocketAddr, Flow>, max: usize) {
    while !flows.is_empty() && flows.len() >= max.max(1) {
        let Some(old) = flows.iter().min_by_key(|(_, f)| f.last).map(|(k, _)| *k) else {
            break;
        };
        flows.remove(&old);
    }
}

/// A host UDP socket: dual-stack IPv6 when the Mac allows, else IPv4.
fn host_udp() -> Option<(OwnedFd, bool)> {
    for v6 in [true, false] {
        let fam = if v6 { libc::AF_INET6 } else { libc::AF_INET };
        // SAFETY: a new socket we own.
        let s = unsafe { libc::socket(fam, libc::SOCK_DGRAM, 0) };
        if s < 0 {
            continue;
        }
        // SAFETY: s is ours.
        let s = unsafe { OwnedFd::from_raw_fd(s) };
        if v6 {
            setopt_int(s.as_raw_fd(), libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 0);
        }
        set_nonblock(s.as_raw_fd());
        set_cloexec(s.as_raw_fd());
        setopt_int(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, 1 << 20);
        return Some((s, v6));
    }
    None
}

/// Copy until EOF or error, at most `rate` bytes per second (0: no limit; read before every
/// chunk, so a policy change applies to a running relay); then half-close the writer. Counts
/// into `count`.
fn pump(mut from: TcpStream, mut to: TcpStream, rate: &AtomicU64, count: &AtomicU64) {
    let mut buf = vec![0u8; 64 << 10];
    let r0 = rate.load(Ordering::Relaxed) as f64;
    let mut bucket = Bucket::new(r0, r0.max(64.0 * 1024.0));
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        loop {
            let r = rate.load(Ordering::Relaxed) as f64;
            bucket.set(r, r.max(64.0 * 1024.0));
            if bucket.take(n as f64) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
        count.fetch_add(n as u64, Ordering::Relaxed);
    }
    let _ = to.shutdown(Shutdown::Write);
    let _ = from.shutdown(Shutdown::Read);
}

/// A non-blocking TCP socket of the family (IPv6: dual-stack) and a duplicate of it, both
/// close-on-exec, the socket with SO_NOSIGPIPE.
fn host_tcp(v6: bool) -> Option<(OwnedFd, OwnedFd)> {
    let fam = if v6 { libc::AF_INET6 } else { libc::AF_INET };
    // SAFETY: a new socket we own from here on.
    let s = unsafe { libc::socket(fam, libc::SOCK_STREAM, 0) };
    if s < 0 {
        return None;
    }
    // SAFETY: s is ours.
    let s = unsafe { OwnedFd::from_raw_fd(s) };
    set_nonblock(s.as_raw_fd());
    set_cloexec(s.as_raw_fd());
    setopt_int(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_NOSIGPIPE, 1);
    if v6 {
        setopt_int(s.as_raw_fd(), libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 0);
    }
    let d = dup_fd(&s)?;
    Some((s, d))
}

/// A close-on-exec duplicate of a descriptor of ours.
fn dup_fd(fd: &impl AsRawFd) -> Option<OwnedFd> {
    // SAFETY: dup of our own descriptor.
    let d = unsafe { libc::dup(fd.as_raw_fd()) };
    if d < 0 {
        return None;
    }
    set_cloexec(d);
    // SAFETY: d is ours.
    Some(unsafe { OwnedFd::from_raw_fd(d) })
}

/// Wait until a non-blocking connect finished (writable), then its result (SO_ERROR).
fn wait_connected(fd: &OwnedFd, limit: Duration) -> io::Result<()> {
    let end = Instant::now() + limit;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        let mut p = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one pollfd on the stack.
        let n = unsafe { libc::poll(&mut p, 1, left.as_millis().clamp(1, 1000) as i32) };
        if n < 0 && errno() != libc::EINTR {
            return Err(io::Error::last_os_error());
        }
        if n > 0 {
            let mut e = 0i32;
            let mut l = 4 as libc::socklen_t;
            // SAFETY: getsockopt into a local int.
            unsafe {
                libc::getsockopt(
                    fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&raw mut e).cast(),
                    &mut l,
                )
            };
            return if e == 0 {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(e))
            };
        }
    }
}

/// Destinations test builds allow besides the policy (local servers on loopback).
#[cfg(test)]
pub static TEST_ALLOW: Mutex<Vec<SocketAddr>> = Mutex::new(Vec::new());

/// Destinations whose relay a test holds before it waits for the upstream connect: the
/// connection stays "still connecting" for as long as the test needs (a loopback listener
/// with a full queue did that only until XNU reset the connection under load).
#[cfg(test)]
pub static TEST_HOLD: Mutex<Vec<SocketAddr>> = Mutex::new(Vec::new());

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;
    use std::os::unix::net::{UnixDatagram, UnixListener};

    struct Env {
        dir: PathBuf,
        sock: PathBuf,
        policy: PathBuf,
        net: Arc<Net>,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            self.net.stopping.store(true, Ordering::Relaxed);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn env(name: &str, policy: &Policy) -> Env {
        raise_nofile();
        let dir = std::env::temp_dir().join(format!("vmm-net-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("policy.json");
        std::fs::write(&pp, serde_json::to_vec(policy).unwrap()).unwrap();
        let log = Log::open(&dir.join("net.jsonl")).unwrap();
        let net = Net::new(&pp, log).unwrap();
        let sock = dir.join("b");
        let l = UnixListener::bind(&sock).unwrap();
        let n = net.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let n = n.clone();
                std::thread::spawn(move || n.handle(s));
            }
        });
        Env {
            dir,
            sock,
            policy: pp,
            net,
        }
    }

    /// One request; the reply line and a descriptor if one came.
    fn ask(e: &Env, line: &str, fd: Option<RawFd>) -> (String, Option<OwnedFd>) {
        let s = UnixStream::connect(&e.sock).unwrap();
        match fd {
            Some(f) => {
                crate::envhost::sendmsg_fds(s.as_raw_fd(), line.as_bytes(), &[f]).unwrap();
            }
            None => (&s).write_all(line.as_bytes()).unwrap(),
        }
        let r = recv_line(&s, Instant::now() + Duration::from_secs(10)).unwrap();
        (String::from_utf8_lossy(&r.line).into_owned(), r.fd)
    }

    fn log_of(e: &Env) -> String {
        std::fs::read_to_string(e.dir.join("net.jsonl")).unwrap_or_default()
    }

    fn set_policy(e: &Env, p: &Policy) {
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&e.policy, serde_json::to_vec_pretty(p).unwrap()).unwrap();
        e.net.reload();
    }

    /// Finding 177: while one request reads a new policy, another one waits for it and never
    /// goes on under the old one. (The policy file is a pipe here, so the read lasts.)
    #[test]
    fn a_second_request_waits_for_the_new_policy() {
        let e = env("reload-race", &Policy::default());
        let c = std::ffi::CString::new(e.policy.to_str().unwrap()).unwrap();
        std::fs::remove_file(&e.policy).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let first = e.net.clone();
        let first = std::thread::spawn(move || first.reload());
        // opens once the first request reads
        let mut pipe = std::fs::OpenOptions::new()
            .write(true)
            .open(&e.policy)
            .unwrap();
        let second = e.net.clone();
        let second = std::thread::spawn(move || second.policy().internet);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!second.is_finished(), "went on under the old policy");
        let off = serde_json::to_vec(&Policy::off()).unwrap();
        let next = e.dir.join("next.json");
        std::fs::write(&next, &off).unwrap();
        std::fs::rename(&next, &e.policy).unwrap();
        pipe.write_all(&off).unwrap();
        drop(pipe);
        first.join().unwrap();
        assert!(!second.join().unwrap());
    }

    /// Finding 177: a lookup that runs while the internet is switched off is not answered,
    /// by either way to look a name up.
    #[test]
    fn a_lookup_the_switch_overtakes_is_refused() {
        let e = env("lookup-race", &Policy::default());
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        let off = || {
            let bytes = serde_json::to_vec(&Policy::off()).unwrap();
            std::fs::write(&e.policy, bytes).unwrap();
        };
        let on = || {
            let bytes = serde_json::to_vec(&Policy::default()).unwrap();
            std::fs::write(&e.policy, bytes).unwrap();
        };
        let r = e
            .net
            .resolve_with("example.com", "a.exe", true, |_| vec![public]);
        assert_eq!(r, format!("OK {public}\n"));
        let r = e.net.resolve_with("example.com", "a.exe", true, |_| {
            off();
            vec![public]
        });
        assert_eq!(r, "NO\n");
        on();
        let mut q = vec![0, 7, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        q.extend_from_slice(b"\x07example\x03com\x00\x00\x01\x00\x01");
        let answer = || super::super::dnssd::Found {
            records: vec![Rr {
                rtype: wire::QTYPE_A,
                ttl: 60,
                rdata: vec![93, 184, 216, 34],
            }],
            ..Default::default()
        };
        let r = e.net.dns_answer_with(&q, "a.exe", |_, _| answer()).unwrap();
        assert_eq!((r[3] & 15, r[7]), (0, 1));
        let r = e.net.dns_answer_with(&q, "a.exe", |_, _| {
            off();
            answer()
        });
        let r = r.unwrap();
        assert_eq!((u16::from(r[3] & 15), r[7]), (wire::RCODE_REFUSED, 0));
    }

    /// The guest's socket once its connect finished (Winsock waits for writability too).
    fn stream(fd: OwnedFd) -> TcpStream {
        let mut p = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one pollfd on the stack.
        let n = unsafe { libc::poll(&mut p, 1, 5000) };
        assert_eq!(n, 1, "connect did not finish");
        let s = TcpStream::from(fd);
        s.set_nonblocking(false).unwrap();
        s
    }

    #[test]
    fn tcp_refusals() {
        let e = env("tcp-refuse", &Policy::default());
        for (line, why) in [
            ("C 127.0.0.1 22 4 a.exe\n", "loopback"),
            ("C 192.168.1.1 80 4 a.exe\n", "LAN"),
            ("C 10.0.0.1 445 4 a.exe\n", "LAN"),
            ("C 169.254.169.254 80 4 a.exe\n", "metadata"),
            ("C ::1 80 6 a.exe\n", "v6 loopback"),
            ("C ::ffff:127.0.0.1 80 6 a.exe\n", "mapped loopback"),
            ("C fe80::1 80 6 a.exe\n", "link-local"),
            ("C 224.0.0.251 5353 4 a.exe\n", "multicast"),
            ("C 2606:4700::1111 443 4 a.exe\n", "v6 on a v4 socket"),
            ("C 93.184.215.14 0 4 a.exe\n", "port 0"),
        ] {
            let (r, fd) = ask(&e, line, None);
            assert!(r.starts_with("NO"), "{why}: {r}");
            assert!(fd.is_none());
        }
        set_policy(
            &e,
            &Policy {
                apps_off: vec!["game.exe".into()],
                ..Policy::default()
            },
        );
        assert!(
            ask(&e, "C 93.184.215.14 443 4 game.exe\n", None)
                .0
                .starts_with("NO internet off")
        );
        set_policy(&e, &Policy::off());
        assert!(
            ask(&e, "C 93.184.215.14 443 4 other.exe\n", None)
                .0
                .starts_with("NO internet off")
        );
        assert!(ask(&e, "A example.com x.exe\n", None).0.starts_with("NO"));
        assert!(ask(&e, "garbage\n", None).0.starts_with("NO bad request"));
        let log = log_of(&e);
        assert!(log.matches("\"refused\"").count() >= 12, "{log}");
        assert_eq!(e.net.counts(), (0, 0));
    }

    /// With the store hosts denied (an internet environment on a data root that may
    /// not hold account data), a store's sign-in name is refused and logged on both name paths,
    /// whole labels only; an ordinary name is not.
    #[test]
    fn store_signin_hosts_refused_when_denied() {
        let p = Policy {
            deny_hosts: crate::egress::store_signin_hosts(),
            ..Policy::default()
        };
        for h in [
            "login.battle.net",
            "Account.Blizzard.com.",
            "store.steampowered.com",
            "accounts.epicgames.com",
            "login.ubisoft.com",
        ] {
            assert!(p.denies(h), "{h}");
        }
        for h in [
            "example.com",
            "notbattle.net",
            "recaptcha.net",
            "www.gstatic.com",
            "steampowered.com.example.org",
        ] {
            assert!(!p.denies(h), "{h}");
        }
        assert!(!Policy::default().denies("login.battle.net"));
        let e = env("storehosts", &p);
        let (r, _) = ask(&e, "A login.battle.net a.exe\n", None);
        assert!(r.starts_with("NO"), "{r}");
        let mut q = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for l in ["account", "blizzard", "com"] {
            q.push(l.len() as u8);
            q.extend_from_slice(l.as_bytes());
        }
        q.extend_from_slice(&[0, 0, 1, 0, 1]);
        let r = e.net.dns_answer(&q, "a.exe").unwrap();
        assert_eq!(u16::from(r[3] & 0xf), wire::RCODE_REFUSED);
        let log = log_of(&e);
        assert_eq!(log.matches(STORE_HOST_REFUSED).count(), 2, "{log}");
        // an ordinary name goes to the resolver (its answer depends on this Mac's network)
        let _ = ask(&e, "A example.com a.exe\n", None);
        let log = log_of(&e);
        assert_eq!(log.matches(STORE_HOST_REFUSED).count(), 2, "{log}");
        assert!(log.contains("\"name\":\"example.com\""), "{log}");
    }

    #[test]
    fn names_local_only_refused() {
        let e = env("names", &Policy::default());
        for n in [
            "printer.local",
            "nas",
            "router.home.arpa",
            "1.1.168.192.in-addr.arpa",
        ] {
            let (r, _) = ask(&e, &format!("A {n} a.exe\n"), None);
            assert!(r.starts_with("NO"), "{n}: {r}");
        }
        // the DNS proxy answers local-only names with NXDOMAIN, junk with FORMERR
        let mut q = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for l in ["printer", "local"] {
            q.push(l.len() as u8);
            q.extend_from_slice(l.as_bytes());
        }
        q.extend_from_slice(&[0, 0, 1, 0, 1]);
        let r = e.net.dns_answer(&q, "a.exe").unwrap();
        assert_eq!(u16::from(r[3] & 0xf), wire::RCODE_NXDOMAIN);
        let r = e.net.dns_answer(&[1, 2, 3, 4, 5], "a.exe").unwrap();
        assert_eq!(u16::from(r[3] & 0xf), wire::RCODE_FORMERR);
    }

    fn echo_server() -> SocketAddr {
        let srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = srv.local_addr().unwrap();
        std::thread::spawn(move || {
            for s in srv.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut s = s;
                    let mut b = [0u8; 4096];
                    while let Ok(n) = s.read(&mut b) {
                        if n == 0 || s.write_all(&b[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        at
    }

    #[test]
    fn tcp_handover_counts_bytes_and_the_switch_cuts() {
        let at = echo_server();
        TEST_ALLOW.lock().unwrap().push(at);
        let e = env("tcp", &Policy::default());
        let (r, fd) = ask(
            &e,
            &format!("C {} {} 4 curl.exe\n", at.ip(), at.port()),
            None,
        );
        assert!(r.starts_with("OK "), "{r}");
        let id: u64 = r.trim()[3..].parse().unwrap();
        let mut s = stream(fd.expect("a socket"));
        s.write_all(b"hello broker").unwrap();
        let mut back = [0u8; 12];
        s.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"hello broker");
        assert_eq!(e.net.counts().0, 1);
        drop(s);
        assert_eq!(ask(&e, &format!("X {id}\n"), None).0, "OK\n");
        assert_eq!(e.net.counts().0, 0);
        let log = log_of(&e);
        let line = log
            .lines()
            .find(|l| l.contains("\"event\":\"tcp\""))
            .expect(&log);
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["bytes_out"], 12);
        assert_eq!(v["bytes_in"], 12);
        assert_eq!(v["app"], "curl.exe");
        assert_eq!(v["end"], "closed");
        // a live connection cut by the app's switch
        let (r, fd) = ask(
            &e,
            &format!("C {} {} 4 game.exe\n", at.ip(), at.port()),
            None,
        );
        assert!(r.starts_with("OK "), "{r}");
        let mut s = stream(fd.unwrap());
        s.write_all(b"x").unwrap();
        let mut one = [0u8; 1];
        s.read_exact(&mut one).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        set_policy(
            &e,
            &Policy {
                apps_off: vec!["game.exe".into()],
                ..Policy::default()
            },
        );
        let n = s.read(&mut one).unwrap_or(0);
        assert_eq!(n, 0, "the cut connection reads EOF");
        assert!(log_of(&e).contains("switched off"));
        assert_eq!(e.net.counts().0, 0);
        // the connection limit
        set_policy(
            &e,
            &Policy {
                limits: Limits {
                    max_tcp: 1,
                    ..Limits::default()
                },
                ..Policy::default()
            },
        );
        let (r1, _f1) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
        assert!(r1.starts_with("OK"), "{r1}");
        let (r2, _) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
        assert!(
            r2.starts_with("NO connection limit"),
            "{r2}\n{}",
            log_of(&e)
        );
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// Review finding 1a: patch 0038's request (an engine without lane patch 0001) never says
    /// when its socket goes, so the broker could keep no duplicate and the kill switch could not
    /// reach the connection. The internet broker refuses it.
    #[test]
    fn tcp_from_an_engine_without_close_notifications_is_refused() {
        let at = echo_server();
        TEST_ALLOW.lock().unwrap().push(at);
        let e = env("tcp-legacy", &Policy::default());
        let (r, fd) = ask(&e, &format!("C {} {}\n", at.ip(), at.port()), None);
        assert!(r.starts_with("NO "), "{r}");
        assert!(fd.is_none());
        assert_eq!(e.net.counts().0, 0);
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    #[test]
    fn tcp_relay_mode_applies_a_rate() {
        let srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = srv.local_addr().unwrap();
        TEST_ALLOW.lock().unwrap().push(at);
        std::thread::spawn(move || {
            if let Some(Ok(mut s)) = srv.incoming().next() {
                let _ = s.write_all(&vec![7u8; 1 << 20]);
            }
        });
        let rate = 1 << 20;
        let e = env(
            "relay",
            &Policy {
                limits: Limits {
                    tcp_bytes_per_s: rate,
                    ..Limits::default()
                },
                ..Policy::default()
            },
        );
        let (r, fd) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
        assert!(r.starts_with("OK "), "{r}");
        let mut s = stream(fd.unwrap());
        let t = Instant::now();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        if all.len() != 1 << 20 {
            std::thread::sleep(Duration::from_millis(300));
            panic!("relayed {} bytes; log: {}", all.len(), log_of(&e));
        }
        // 1 MiB at 1 MiB/s with a 1 MiB burst: about immediate; the next MiB would wait
        assert!(t.elapsed() < Duration::from_secs(5));
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// The guest side of an association: a namespace datagram socket and its delivery socket.
    fn guest_udp(e: &Env, port: u16, app: &str) -> (UnixDatagram, OwnedFd) {
        let (ns, t, _) = guest_udp_tag(e, port, app);
        (ns, t)
    }

    /// [`guest_udp`] with the association's tag from the reply.
    fn guest_udp_tag(e: &Env, port: u16, app: &str) -> (UnixDatagram, OwnedFd, String) {
        let name = e.dir.join(format!("u4-{port}"));
        let ns = UnixDatagram::bind(&name).unwrap();
        let x = UnixDatagram::unbound().unwrap();
        x.connect(&name).unwrap();
        let (r, t) = ask(e, &format!("U 4 {port} {app}\n"), Some(x.as_raw_fd()));
        let tag = r
            .strip_prefix("OK ")
            .and_then(|t| t.strip_suffix('\n'))
            .unwrap_or_else(|| panic!("{r}"))
            .to_string();
        assert_eq!(tag.len(), 16, "{r}");
        (ns, t.expect("the guest's channel"), tag)
    }

    fn framed(to: Option<SocketAddr>, payload: &[u8]) -> Vec<u8> {
        let mut v = UdpHdr(to).encode([0; 8]).to_vec();
        v.extend_from_slice(payload);
        v
    }

    /// Bytes waiting to be read on `fd` (FIONREAD).
    fn queued(fd: &OwnedFd) -> libc::c_int {
        let mut n: libc::c_int = 0;
        // SAFETY: FIONREAD writes one c_int.
        unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONREAD, &mut n) };
        n
    }

    fn send(t: &OwnedFd, b: &[u8]) -> isize {
        // SAFETY: send on a channel the broker handed us.
        unsafe { libc::send(t.as_raw_fd(), b.as_ptr().cast(), b.len(), 0) }
    }

    #[test]
    fn udp_relay_replies_only_from_contacted_peers() {
        let echo = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = echo.local_addr().unwrap();
        echo.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let other = UdpSocket::bind("127.0.0.1:0").unwrap();
        TEST_ALLOW.lock().unwrap().push(at);
        let e = env("udp", &Policy::default());
        let (ns, t, tag) = guest_udp_tag(&e, 50001, "game.exe");
        ns.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        assert!(send(&t, &framed(Some(at), b"ping")) > 0);
        let mut b = [0u8; 2048];
        let (n, from) = echo.recv_from(&mut b).unwrap();
        assert_eq!(&b[..n], b"ping");
        echo.send_to(b"pong", from).unwrap();
        let n = ns.recv(&mut b).unwrap();
        assert_eq!(UdpHdr::decode(&b[..n]), Some(UdpHdr(Some(at))));
        // review finding 11: the delivery carries the association's tag from the reply
        assert_eq!(wire::tag_hex(&b[24..32].try_into().unwrap()), tag);
        assert_eq!(&b[HDR_LEN..n], b"pong");
        // a stranger's datagram to the same host port is dropped (inbound off)
        other.send_to(b"spam", from).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        echo.send_to(b"pong2", from).unwrap();
        let n = ns.recv(&mut b).unwrap();
        assert_eq!(
            &b[HDR_LEN..n],
            b"pong2",
            "the stranger's datagram must not arrive"
        );
        // refused destinations are dropped and logged
        assert!(send(&t, &framed(Some("192.168.1.1:53".parse().unwrap()), b"x")) > 0);
        assert!(send(&t, &framed(Some("127.0.0.1:9".parse().unwrap()), b"x")) > 0);
        // a connected peer: no-address sends go there
        assert_eq!(
            ask(&e, &format!("P 4 50001 {} {}\n", at.ip(), at.port()), None).0,
            "OK\n"
        );
        assert!(send(&t, &framed(None, b"conn")) > 0);
        let (n, _) = echo.recv_from(&mut b).unwrap();
        assert_eq!(&b[..n], b"conn");
        std::thread::sleep(Duration::from_millis(100));
        let log = log_of(&e);
        assert!(log.contains("LAN address"), "{log}");
        assert!(log.contains("loopback"), "{log}");
        // the guest's socket goes: the association ends at the first delivery that fails. In this
        // process a sibling test's child, forked before its exec (the lockfile test holds one
        // there on purpose), keeps a copy of `ns` and so the socket, which a guest's ending
        // process does not leave: the deliveries go on until the copy is gone too
        drop(ns);
        let _ = std::fs::remove_file(e.dir.join("u4-50001"));
        let t0 = Instant::now();
        while e.net.counts().1 != 0 && t0.elapsed() < Duration::from_secs(30) {
            echo.send_to(b"late", from).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(e.net.counts().1, 0, "{}", log_of(&e));
        let log = log_of(&e);
        assert!(
            log.contains("\"event\":\"udp\"") && log.contains("socket closed"),
            "{log}"
        );
        // the channel of a gone association fails, so the guest registers again
        assert!(send(&t, &framed(Some(at), b"again")) < 0);
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    #[test]
    fn udp_inbound_grant_lets_strangers_in() {
        let echo = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = echo.local_addr().unwrap();
        echo.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let other = UdpSocket::bind("127.0.0.1:0").unwrap();
        TEST_ALLOW.lock().unwrap().push(at);
        let e = env(
            "udp-in",
            &Policy {
                inbound: true,
                ..Policy::default()
            },
        );
        let (ns, t) = guest_udp(&e, 50011, "p2p.exe");
        ns.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        assert!(send(&t, &framed(Some(at), b"hi")) > 0);
        let mut b = [0u8; 256];
        let (_, from) = echo.recv_from(&mut b).unwrap();
        other.send_to(b"peer", from).unwrap();
        let n = ns.recv(&mut b).unwrap();
        assert_eq!(&b[HDR_LEN..n], b"peer");
        assert_eq!(
            UdpHdr::decode(&b[..n]).unwrap().0.unwrap(),
            other.local_addr().unwrap()
        );
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    #[test]
    fn udp_registration_needs_a_connected_unix_datagram_socket() {
        let e = env("udp-reg", &Policy::default());
        assert!(ask(&e, "U 4 50002 a.exe\n", None).0.starts_with("NO"));
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(
            ask(&e, "U 4 50002 a.exe\n", Some(a.as_raw_fd()))
                .0
                .starts_with("NO")
        );
        let u = UnixDatagram::unbound().unwrap();
        assert!(
            ask(&e, "U 4 50002 a.exe\n", Some(u.as_raw_fd()))
                .0
                .starts_with("NO")
        );
        let f = File::open("/dev/null").unwrap();
        assert!(
            ask(&e, "U 4 50002 a.exe\n", Some(f.as_raw_fd()))
                .0
                .starts_with("NO")
        );
        set_policy(
            &e,
            &Policy {
                limits: Limits {
                    max_udp: 1,
                    ..Limits::default()
                },
                ..Policy::default()
            },
        );
        let _g = guest_udp(&e, 50003, "a.exe");
        let name = e.dir.join("u4-50004");
        let _ns = UnixDatagram::bind(&name).unwrap();
        let x = UnixDatagram::unbound().unwrap();
        x.connect(&name).unwrap();
        assert!(
            ask(&e, "U 4 50004 a.exe\n", Some(x.as_raw_fd()))
                .0
                .starts_with("NO UDP socket limit")
        );
        // the same port again (another process sharing the socket) gets the same channel
        let x3 = UnixDatagram::unbound().unwrap();
        x3.connect(e.dir.join("u4-50003")).unwrap();
        let (r, fd) = ask(&e, "U 4 50003 a.exe\n", Some(x3.as_raw_fd()));
        assert!(r.starts_with("OK ") && r.len() == 20, "{r}");
        assert!(fd.is_some());
    }

    #[test]
    fn request_floods_are_bounded() {
        let e = env(
            "flood",
            &Policy {
                limits: Limits {
                    connects_per_s: 5,
                    ..Limits::default()
                },
                ..Policy::default()
            },
        );
        let at = echo_server();
        TEST_ALLOW.lock().unwrap().push(at);
        let mut ok = 0;

        for _ in 0..40 {
            let (r, fd) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
            if r.starts_with("OK") {
                ok += 1;
                drop(fd);
            }
        }
        // burst 2x the rate, plus what refilled meanwhile
        assert!((10..=14).contains(&ok), "{ok}");
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// The broker's own cost per UDP datagram: round trips through it to a local echo against
    /// the same round trips direct, and one-way throughput of 1,200-byte datagrams. Run with
    /// `cargo test --release -p vmmate --lib udp_relay_bench -- --ignored --nocapture`.
    #[test]
    #[ignore = "a benchmark"]
    fn udp_relay_bench() {
        let echo = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = echo.local_addr().unwrap();
        TEST_ALLOW.lock().unwrap().push(at);
        let echo2 = echo.try_clone().unwrap();
        let count = Arc::new(AtomicU64::new(0));
        let c2 = count.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 2048];
            while let Ok((n, from)) = echo2.recv_from(&mut b) {
                if b[0] == 1 {
                    let _ = echo2.send_to(&b[..n], from);
                } else {
                    c2.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        let e = env(
            "bench",
            &Policy {
                limits: Limits {
                    udp_bytes_per_s: 0,
                    ..Limits::default()
                },
                ..Policy::default()
            },
        );
        let (ns, t) = guest_udp(&e, 50021, "bench.exe");
        ns.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut payload = vec![0u8; 1200];
        payload[0] = 1;
        let mut b = [0u8; 2048];
        let n = 2000;
        let t0 = Instant::now();
        for _ in 0..n {
            assert!(send(&t, &framed(Some(at), &payload)) > 0);
            ns.recv(&mut b).unwrap();
        }
        let brokered = t0.elapsed().as_secs_f64() * 1e6 / n as f64;
        let direct_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let t0 = Instant::now();
        for _ in 0..n {
            direct_sock.send_to(&payload, at).unwrap();
            direct_sock.recv(&mut b).unwrap();
        }
        let direct = t0.elapsed().as_secs_f64() * 1e6 / n as f64;
        // one way, as fast as the channel takes them (drops counted)
        payload[0] = 2;
        let msg = framed(Some(at), &payload);
        let sent = 100_000;
        let t0 = Instant::now();
        let mut ok = 0u64;
        // sustained: a full channel (ENOBUFS) is waited out, not counted
        for _ in 0..sent {
            while send(&t, &msg) <= 0 {
                std::thread::yield_now();
            }
            ok += 1;
        }
        std::thread::sleep(Duration::from_millis(300));
        let secs = t0.elapsed().as_secs_f64() - 0.3;
        let got = count.load(Ordering::Relaxed);
        println!(
            "udp relay: round trip {brokered:.1} us brokered vs {direct:.1} us direct (+{:.1} us); one way {} of {ok} datagrams reached the echo in {secs:.2} s: {:.0} k/s, {:.0} MB/s",
            brokered - direct,
            got,
            got as f64 / secs / 1e3,
            got as f64 * 1200.0 / secs / 1e6
        );
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// One request from another process (a forked child that makes raw calls only): the reply.
    fn ask_from_child(e: &Env, line: &str) -> String {
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: plain data; built before the fork so the child allocates nothing.
        let mut sun: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        sun.sun_family = libc::AF_UNIX as u8;
        let path = e.sock.as_os_str().as_bytes();
        assert!(path.len() < sun.sun_path.len());
        for (d, &c) in sun.sun_path.iter_mut().zip(path) {
            *d = c as libc::c_char;
        }
        sun.sun_len = (2 + path.len()) as u8;
        let line = line.as_bytes().to_vec();
        let mut p = [0i32; 2];
        // SAFETY: pipe, getdtablesize, fork; the child makes async-signal-safe calls only and
        // _exits.
        unsafe {
            assert_eq!(libc::pipe(p.as_mut_ptr()), 0);
            let max = libc::getdtablesize();
            let pid = libc::fork();
            if pid == 0 {
                // drop the other tests' descriptors the fork copied (their flock'd lock files
                // would look held while this child waits for its reply; run.rs, srvdir.rs)
                for fd in 3..max {
                    if fd != p[1] {
                        libc::close(fd);
                    }
                }
                let s = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
                if libc::connect(s, (&raw const sun).cast(), u32::from(sun.sun_len)) == 0 {
                    libc::write(s, line.as_ptr().cast(), line.len());
                    let mut b = [0u8; 64];
                    let n = libc::read(s, b.as_mut_ptr().cast(), b.len());
                    if n > 0 {
                        libc::write(p[1], b.as_ptr().cast(), n as usize);
                    }
                }
                libc::_exit(0);
            }
            libc::close(p[1]);
            let mut out = Vec::new();
            let mut b = [0u8; 64];
            loop {
                let n = libc::read(p[0], b.as_mut_ptr().cast(), b.len());
                if n <= 0 {
                    break;
                }
                out.extend_from_slice(&b[..n as usize]);
            }
            libc::close(p[0]);
            let mut st = 0;
            libc::waitpid(pid, &mut st, 0);
            String::from_utf8_lossy(&out).into_owned()
        }
    }

    /// Whether a stream reads EOF (or a reset) within `t`, i.e. the connection was cut.
    fn ends_within(s: &mut TcpStream, t: Duration) -> bool {
        // macOS refuses socket options (EINVAL) on a connection already shut down: the cut
        // came before we looked
        if s.set_read_timeout(Some(t)).is_err() {
            return true;
        }
        let mut b = [0u8; 64];
        let end = Instant::now() + t;
        while Instant::now() < end {
            match s.read(&mut b) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return false,
                Err(e) if e.kind() == io::ErrorKind::TimedOut => return false,
                Err(_) => return true,
            }
        }
        false
    }

    /// Review finding 1b: `X <id>` from anyone but the connection's requester is refused (it
    /// used to drop the broker's duplicate of any live connection, which then outlived the kill
    /// switch), and the requester's `X` really ends the connection.
    #[test]
    fn close_notice_only_from_its_requester_and_it_cuts() {
        let at = echo_server();
        TEST_ALLOW.lock().unwrap().push(at);
        let e = env("tcp-x", &Policy::default());
        let (r, fd) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
        assert!(r.starts_with("OK "), "{r}");
        let id: u64 = r.trim()[3..].parse().unwrap();
        let mut s = stream(fd.unwrap());
        let r = ask_from_child(&e, &format!("X {id}\n"));
        assert!(r.starts_with("NO"), "another process's X: {r}");
        assert_eq!(e.net.counts().0, 1, "the duplicate is kept");
        s.write_all(b"still").unwrap();
        let mut b = [0u8; 5];
        s.read_exact(&mut b).unwrap();
        // the switch still reaches it
        set_policy(&e, &Policy::off());
        assert!(
            ends_within(&mut s, Duration::from_secs(3)),
            "cut by the switch"
        );
        // the requester's own X ends its connection for real
        set_policy(&e, &Policy::default());
        let (r, fd) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
        let id: u64 = r.trim()[3..].parse().unwrap();
        let mut s = stream(fd.unwrap());
        assert_eq!(ask(&e, &format!("X {id}\n"), None).0, "OK\n");
        assert_eq!(e.net.counts().0, 0);
        assert!(
            ends_within(&mut s, Duration::from_secs(3)),
            "X shut it down"
        );
        assert!(ask(&e, &format!("X {id}\n"), None).0.starts_with("NO"));
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// Review finding 1c: a switch turned off while a connection is being handed over (the
    /// broker waits up to 5 s for the requester to take it) still cuts it; the connection was
    /// added to the broker's table only after the handover, so the cut missed it.
    #[test]
    fn a_switch_during_the_handover_still_cuts() {
        let at = echo_server();
        TEST_ALLOW.lock().unwrap().push(at);
        for (name, rate) in [("direct", 0u64), ("relay", 64 << 20)] {
            let on = Policy {
                limits: Limits {
                    tcp_bytes_per_s: rate,
                    ..Limits::default()
                },
                ..Policy::default()
            };
            let e = env(&format!("handover-{name}"), &on);
            let req = UnixStream::connect(&e.sock).unwrap();
            (&req)
                .write_all(format!("C {} {} 4 a.exe\n", at.ip(), at.port()).as_bytes())
                .unwrap();
            let r = recv_line(&req, Instant::now() + Duration::from_secs(5)).unwrap();
            assert!(r.line.starts_with(b"OK "), "{name}");
            // the requester has the socket but has not closed the request yet
            set_policy(
                &e,
                &Policy {
                    internet: false,
                    ..on.clone()
                },
            );
            drop(req);
            let mut s = stream(r.fd.unwrap());
            let _ = s.write_all(b"x");
            assert!(
                ends_within(&mut s, Duration::from_secs(3)),
                "{name}: the connection survived the switch"
            );
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(e.net.counts().0, 0, "{name}");
        }
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// Security review 1 (2026-10-28): a broker that stops cuts every connection it handed
    /// over (they are the environment's own sockets and would outlive it, beyond every
    /// switch), relayed ones included.
    #[test]
    fn a_broker_that_stops_cuts_its_connections() {
        let at = echo_server();
        TEST_ALLOW.lock().unwrap().push(at);
        for (name, rate) in [("direct", 0u64), ("relay", 64 << 20)] {
            let e = env(
                &format!("stop-{name}"),
                &Policy {
                    limits: Limits {
                        tcp_bytes_per_s: rate,
                        ..Limits::default()
                    },
                    ..Policy::default()
                },
            );
            let (r, fd) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
            assert!(r.starts_with("OK "), "{name}: {r}");
            let mut s = stream(fd.unwrap());
            s.write_all(b"ping").unwrap();
            let mut b = [0u8; 4];
            s.read_exact(&mut b).unwrap();
            e.net.shutdown();
            assert!(
                ends_within(&mut s, Duration::from_secs(3)),
                "{name}: the connection outlived the broker"
            );
            assert_eq!(e.net.counts(), (0, 0), "{name}");
            assert!(log_of(&e).contains("environment stopped"), "{name}");
        }
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// A request a handler took before the broker's cut adds nothing once the
    /// broker is stopping (checked under each table's lock), so no connection or association
    /// outlives "stopped".
    #[test]
    fn a_stopping_broker_adds_no_connection_or_association() {
        let at = echo_server();
        TEST_ALLOW.lock().unwrap().push(at);
        let e = env("stopping-adds", &Policy::default());
        e.net.shutdown();
        let (r, fd) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
        assert_eq!(r, "NO broker stopping\n");
        assert!(fd.is_none());
        let name = e.dir.join("u4-50061");
        let _ns = UnixDatagram::bind(&name).unwrap();
        let x = UnixDatagram::unbound().unwrap();
        x.connect(&name).unwrap();
        let (r, fd) = ask(&e, "U 4 50061 a.exe\n", Some(x.as_raw_fd()));
        assert_eq!(r, "NO broker stopping\n");
        assert!(fd.is_none());
        assert_eq!(e.net.counts(), (0, 0));
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// Security re-review (2026-10-28): when this Mac's networks change (a VPN's routes, a
    /// new interface), live connections are checked again as at a LAN revoke: one that now
    /// leads to the LAN is cut at the next tick.
    #[test]
    fn a_network_change_cuts_what_now_leads_to_the_lan() {
        let at = echo_server();
        TEST_ALLOW.lock().unwrap().push(at);
        let e = env("netchange", &Policy::default());
        let (r, fd) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
        assert!(r.starts_with("OK "), "{r}");
        let mut s = stream(fd.unwrap());
        e.net.tick();
        assert_eq!(e.net.counts().0, 1, "nothing changed: kept");
        // the echo server's network becomes one the Mac is on (say a VPN routes it)
        e.net.host.set_test_snapshot(addr::Snapshot {
            nets: vec![(at.ip(), 8)],
            ..addr::Snapshot::default()
        });
        e.net.tick();
        assert!(ends_within(&mut s, Duration::from_secs(3)), "not cut");
        assert_eq!(e.net.counts().0, 0);
        assert!(log_of(&e).contains("this Mac's networks changed"));
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// Review finding 2 and security review 4: with every handler and the whole shared
    /// overflow busy (other processes' lines that never finish), a connection's requester
    /// still has its reserved slot for the close notice; nobody else gets one, and one
    /// process cannot take more than its share.
    #[test]
    fn close_notices_pass_a_full_house() {
        let at = echo_server();
        TEST_ALLOW.lock().unwrap().push(at);
        let e = env("full", &Policy::default());
        let (r, _fd) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
        let id: u64 = r.trim()[3..].parse().unwrap();
        let me = std::process::id() as i32;
        // that request's handler leaves just after its answer is read: wait, or the house is filled
        // around it and its late leave frees a slot for the connect below (flaked under load)
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while e.net.handlers.load(Ordering::Acquire) != 0 && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // one process: its share of handlers, then of the overflow, then nothing
        let hog = 1_000_000;
        let mut held = Vec::new();
        for _ in 0..PID_HANDLERS {
            assert_eq!(e.net.admit(hog), Some(Slot::Regular));
            held.push((hog, Slot::Regular));
        }
        for _ in 0..PID_OVERFLOW {
            assert_eq!(e.net.admit(hog), Some(Slot::Overflow));
            held.push((hog, Slot::Overflow));
        }
        assert_eq!(e.net.admit(hog), None, "one process past its share");
        // many processes fill the rest
        let mut pid = 1_000_001;
        while e.net.handlers.load(Ordering::Acquire) < HANDLERS
            || e.net.overflow.load(Ordering::Acquire) < OVERFLOW
        {
            let slot = e.net.admit(pid).expect("room left");
            held.push((pid, slot));
            if held.iter().filter(|h| h.0 == pid).count() >= 8 {
                pid += 1;
            }
        }
        assert_eq!(e.net.admit(pid + 1), None, "a stranger in a full house");
        // the requester's connect waits for no slot; its close notice has one
        assert_eq!(
            ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None).0,
            ""
        );
        assert_eq!(e.net.owned_by(me), 1);
        assert_eq!(ask(&e, &format!("X {id}\n"), None).0, "OK\n");
        assert_eq!(e.net.counts().0, 0);
        // with no connection left, no reserve either
        assert_eq!(e.net.admit(me), None);
        for (p, slot) in held {
            e.net.release(p, slot);
        }
        // the handlers of the last requests (in overflow slots: the house was full) leave just
        // after their answers are read
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while (e.net.handlers.load(Ordering::Acquire) != 0
            || e.net.overflow.load(Ordering::Acquire) != 0)
            && std::time::Instant::now() < until
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(e.net.handlers.load(Ordering::Acquire), 0);
        assert_eq!(e.net.overflow.load(Ordering::Acquire), 0);
        assert!(e.net.slots.lock().unwrap().is_empty());
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// Review finding 2 (slowloris): a request line and a handover end by their deadline in
    /// all, however the peer trickles bytes.
    #[test]
    fn slow_peers_are_bounded_in_all() {
        let (a, b) = UnixStream::pair().unwrap();
        let drip = std::thread::spawn(move || {
            for _ in 0..30 {
                if (&b).write_all(b"R").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            b
        });
        let t0 = Instant::now();
        let r = recv_line(&a, Instant::now() + Duration::from_millis(300)).unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(600),
            "{:?}",
            t0.elapsed()
        );
        assert!(!r.line.contains(&b'\n'));
        let b = drip.join().unwrap();
        // the handover: the requester keeps writing instead of closing
        let f = File::open("/dev/null").unwrap();
        let drip = std::thread::spawn(move || {
            for _ in 0..30 {
                if (&b).write_all(b"k").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let t0 = Instant::now();
        assert!(send_fd(&a, b"OK\n", &f, Duration::from_millis(300)));
        assert!(
            t0.elapsed() < Duration::from_millis(600),
            "{:?}",
            t0.elapsed()
        );
        drop(a);
        let _ = drip.join();
    }

    /// Whether every copy of a pipe's write end is closed (the read end sees EOF in time).
    fn pipe_closed(r: &OwnedFd) -> bool {
        let mut p = libc::pollfd {
            fd: r.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd; a read of our own pipe.
        unsafe {
            if libc::poll(&mut p, 1, 2000) != 1 {
                return false;
            }
            let mut b = [0u8; 1];
            libc::read(r.as_raw_fd(), b.as_mut_ptr().cast(), 1) == 0
        }
    }

    /// Review finding 6: descriptors sent with a request are all closed, also when the kernel
    /// cut some off (MSG_CTRUNC: they used to leak), and a request carrying descriptors where
    /// none belong is refused.
    #[test]
    fn stray_descriptors_are_closed_and_refused() {
        let e = env("fds", &Policy::default());
        // descriptors of this process the broker must never touch (heap words past a
        // truncated control message used to be taken as descriptors and closed)
        let canaries: Vec<_> = (0..64).map(|_| pipe_pair().unwrap()).collect();
        for (line, n) in [
            ("A example.com a.exe\n", 8usize),
            ("A example.com a.exe\n", 254),
            ("X 1\n", 1),
            ("C 93.184.215.14 443 4 a.exe\n", 1),
            ("U 4 50031 a.exe\n", 2),
        ] {
            let (r, w) = pipe_pair().unwrap();
            let s = UnixStream::connect(&e.sock).unwrap();
            let fds = vec![w.as_raw_fd(); n];
            crate::envhost::sendmsg_fds(s.as_raw_fd(), line.as_bytes(), &fds).unwrap();
            drop(w);
            let got = recv_line(&s, Instant::now() + Duration::from_secs(5)).unwrap();
            assert_eq!(got.line, b"NO bad request\n", "{line:?} with {n}");
            assert!(got.fd.is_none());
            drop(s);
            assert!(pipe_closed(&r), "{line:?} with {n}: a descriptor leaked");
        }
        for (r, w) in &canaries {
            // SAFETY: fcntl on descriptors owned by `canaries`.
            unsafe {
                assert!(
                    libc::fcntl(r.as_raw_fd(), libc::F_GETFD) >= 0,
                    "a canary was closed"
                );
                assert!(
                    libc::fcntl(w.as_raw_fd(), libc::F_GETFD) >= 0,
                    "a canary was closed"
                );
            }
        }
        drop(canaries);
        assert_eq!(e.net.counts(), (0, 0));
    }

    /// Security review 5 (2026-10-28): the largest message XNU carries (254 descriptors) fits
    /// the control buffer whole, so MSG_CTRUNC never comes and every descriptor is reported
    /// (and closed); 255 is refused by the kernel at the sender.
    #[test]
    fn the_largest_descriptor_message_is_never_truncated() {
        let (a, b) = UnixStream::pair().unwrap();
        let (r, w) = pipe_pair().unwrap();
        assert!(
            crate::envhost::sendmsg_fds(a.as_raw_fd(), b"x\n", &vec![w.as_raw_fd(); 255]).is_err()
        );
        crate::envhost::sendmsg_fds(a.as_raw_fd(), b"x\n", &vec![w.as_raw_fd(); 254]).unwrap();
        drop(w);
        let got = recv_line(&b, Instant::now() + Duration::from_secs(5)).unwrap();
        assert_eq!((got.fds, got.truncated), (254, false));
        drop(got);
        assert!(pipe_closed(&r), "a descriptor leaked");
    }

    /// Review finding 7: an empty datagram costs bandwidth too, new flows are rate-limited,
    /// strangers under the inbound grant are bounded by the flow cap, and new flows are logged
    /// at a bounded rate.
    #[test]
    fn udp_limits_count_packets_flows_and_log_lines() {
        let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = sink.local_addr().unwrap();
        sink.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let many: Vec<SocketAddr> = (0..300u16)
            .map(|i| SocketAddr::from(([127, 0, 0, 1], 40000 + i)))
            .collect();
        TEST_ALLOW.lock().unwrap().push(at);
        TEST_ALLOW.lock().unwrap().extend(many.iter().copied());
        // empty datagrams against a 6,400 B/s bucket: about 100 pass, not all 300. Every one that
        // passed did so by its arrival, so at most the full bucket and what it refilled until
        // then pass; the sends' sleeps stretch at load and the refill with them. A burst whose
        // window passed 1.5 s is run again (at 1.5 s at most 251 may pass, so a missing limiter,
        // all 300, always fails), and a host too loaded for five bursts fails as such.
        let mut b = [0u8; 64];
        for attempt in 1.. {
            let e = env(
                &format!("udp-cost{attempt}"),
                &Policy {
                    limits: Limits {
                        udp_bytes_per_s: 6400,
                        ..Limits::default()
                    },
                    ..Policy::default()
                },
            );
            let (_ns, t) = guest_udp(&e, 50041, "a.exe");
            let t0 = Instant::now();
            for _ in 0..300 {
                assert!(send(&t, &framed(Some(at), b"")) > 0);
                std::thread::sleep(Duration::from_micros(200));
            }
            // the sink counts until a 300 ms silence: first wait until the broker has read every
            // datagram off the guest's channel (FX1: at load its thread stalled past 300 ms
            // mid-burst and the count ended at 1). What passed is queued at the sink meanwhile.
            let ch = e
                .net
                .udp
                .lock()
                .unwrap()
                .get(&(false, 50041))
                .map(|a| a.t.clone());
            let t1 = Instant::now();
            while ch.as_ref().is_some_and(|c| queued(c) > 0)
                && t1.elapsed() < Duration::from_secs(30)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let (mut got, mut last) = (0, t0);
            while sink.recv_from(&mut b).is_ok() {
                got += 1;
                last = Instant::now();
            }
            drop(e);
            let window = last - t0;
            if window > Duration::from_millis(1500) {
                assert!(
                    attempt < 5,
                    "too loaded: five bursts took over 1.5 s ({window:?})"
                );
                continue;
            }
            let most = (6400.0 * (1.0 + window.as_secs_f64()) / UDP_OVERHEAD) as usize + 1;
            assert!(
                (90..=most).contains(&got),
                "{got} empty datagrams passed, at most {most}"
            );
            break;
        }
        // new flows: 5 a second (burst 10), whatever the bandwidth
        let e = env(
            "udp-flows",
            &Policy {
                limits: Limits {
                    udp_flows_per_s: 5,
                    ..Limits::default()
                },
                ..Policy::default()
            },
        );
        let (_ns, t) = guest_udp(&e, 50042, "a.exe");
        for d in &many[..40] {
            assert!(send(&t, &framed(Some(*d), b"x")) > 0);
        }
        std::thread::sleep(Duration::from_millis(200));
        let flows = e.net.udp.lock().unwrap()[&(false, 50042)].flows.len();
        assert!((10..=12).contains(&flows), "{flows} flows");
        drop(e);
        // strangers under the inbound grant: at most udp_max_flows remembered
        let e = env(
            "udp-cap",
            &Policy {
                inbound: true,
                limits: Limits {
                    udp_max_flows: 4,
                    ..Limits::default()
                },
                ..Policy::default()
            },
        );
        let (ns, t) = guest_udp(&e, 50043, "p2p.exe");
        ns.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert!(send(&t, &framed(Some(at), b"hi")) > 0);
        let (_, host_port) = sink.recv_from(&mut b).unwrap();
        let strangers: Vec<UdpSocket> = (0..20)
            .map(|_| UdpSocket::bind("127.0.0.1:0").unwrap())
            .collect();
        for s in &strangers {
            s.send_to(b"knock", host_port).unwrap();
            let _ = ns.recv(&mut [0u8; 128]);
        }
        let flows = e.net.udp.lock().unwrap()[&(false, 50043)].flows.len();
        assert!(flows <= 4, "{flows} flows kept");
        drop(e);
        // new flows logged at most 50 a second (300 sent at once)
        let e = env(
            "udp-log",
            &Policy {
                limits: Limits {
                    udp_flows_per_s: 100_000,
                    ..Limits::default()
                },
                ..Policy::default()
            },
        );
        let (_ns, t) = guest_udp(&e, 50044, "a.exe");
        for d in &many {
            assert!(send(&t, &framed(Some(*d), b"x")) > 0);
        }
        std::thread::sleep(Duration::from_millis(300));
        let opens = log_of(&e).matches("\"udp_open\"").count();
        assert!((1..=60).contains(&opens), "{opens} udp_open lines");
        TEST_ALLOW
            .lock()
            .unwrap()
            .retain(|a| *a != at && !many.contains(a));
    }

    /// Review finding 8: relay mode counts connections still connecting toward `max_tcp`, and
    /// a rate change reaches relays already running.
    #[test]
    fn relay_counts_connecting_and_follows_rate_changes() {
        let hole = echo_server();
        TEST_ALLOW.lock().unwrap().push(hole);
        TEST_HOLD.lock().unwrap().push(hole);
        let e = env(
            "relay-limit",
            &Policy {
                limits: Limits {
                    tcp_bytes_per_s: 1 << 20,
                    max_tcp: 1,
                    ..Limits::default()
                },
                ..Policy::default()
            },
        );
        let (r1, _f1) = ask(
            &e,
            &format!("C {} {} 4 a.exe\n", hole.ip(), hole.port()),
            None,
        );
        assert!(r1.starts_with("OK"), "{r1}");
        let (r2, _) = ask(
            &e,
            &format!("C {} {} 4 a.exe\n", hole.ip(), hole.port()),
            None,
        );
        assert!(
            r2.starts_with("NO connection limit"),
            "{r2}\n{}",
            log_of(&e)
        );
        TEST_HOLD.lock().unwrap().retain(|a| *a != hole);
        drop(e);
        TEST_ALLOW.lock().unwrap().retain(|a| *a != hole);
        // 2 MiB at 64 KiB/s would take half a minute; raised at once, it takes moments
        let srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = srv.local_addr().unwrap();
        TEST_ALLOW.lock().unwrap().push(at);
        std::thread::spawn(move || {
            if let Some(Ok(mut s)) = srv.incoming().next() {
                let _ = s.write_all(&vec![7u8; 2 << 20]);
            }
        });
        let slow = Policy {
            limits: Limits {
                tcp_bytes_per_s: 64 << 10,
                ..Limits::default()
            },
            ..Policy::default()
        };
        let e = env("relay-rate", &slow);
        let (r, fd) = ask(&e, &format!("C {} {} 4 a.exe\n", at.ip(), at.port()), None);
        assert!(r.starts_with("OK "), "{r}");
        let mut s = stream(fd.unwrap());
        let mut first = [0u8; 4096];
        s.read_exact(&mut first).unwrap();
        set_policy(
            &e,
            &Policy {
                limits: Limits {
                    tcp_bytes_per_s: 1 << 30,
                    ..Limits::default()
                },
                ..Policy::default()
            },
        );
        let t = Instant::now();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        assert_eq!(all.len() + first.len(), 2 << 20);
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        TEST_ALLOW.lock().unwrap().retain(|a| *a != at);
    }

    /// Review finding 9: DNS proxy answers that name the LAN (local names, private addresses
    /// in hints and text) are left out without the LAN grant.
    #[test]
    fn dns_answers_naming_the_lan_are_left_out() {
        let e = env("dns-filter", &Policy::default());
        let name = |n: &str| {
            let mut v = Vec::new();
            for l in n.split('.').filter(|l| !l.is_empty()) {
                v.push(l.len() as u8);
                v.extend_from_slice(l.as_bytes());
            }
            v.push(0);
            v
        };
        let rr = |rtype: u16, rdata: Vec<u8>| Rr {
            rtype,
            ttl: 60,
            rdata,
        };
        let txt = |t: &str| {
            let mut v = vec![t.len() as u8];
            v.extend_from_slice(t.as_bytes());
            v
        };
        let svcb = |target: &str, key: u16, val: &[u8]| {
            let mut v = vec![0, 1];
            v.extend(name(target));
            v.extend_from_slice(&key.to_be_bytes());
            v.extend_from_slice(&(val.len() as u16).to_be_bytes());
            v.extend_from_slice(val);
            v
        };
        let mut srv = vec![0, 0, 0, 0, 0x01, 0xbb];
        srv.extend(name("nas.lan"));
        let mut srv_ok = vec![0, 0, 0, 0, 0x01, 0xbb];
        srv_ok.extend(name("sip.example.com"));
        let mut mx = vec![0, 10];
        mx.extend(name("mail"));
        let lan = [
            rr(12, name("printer.local")),
            rr(12, name("nas")),
            rr(5, name("x.internal")),
            rr(33, srv),
            rr(15, mx),
            rr(16, txt("v=spf1 ip4:192.168.1.0/24 -all")),
            rr(16, txt("ip6:fd00::/8")),
            rr(16, txt("admin at 10.0.0.1")),
            rr(65, svcb("", 4, &[10, 0, 0, 7])),
            rr(
                65,
                svcb("", 6, &"fe80::1".parse::<Ipv6Addr>().unwrap().octets()),
            ),
            rr(64, svcb("svc.home.arpa", 1, b"\x02h2")),
            rr(12, vec![0xc0, 0x0c]),
        ];
        let p = Policy::default();
        for (i, r) in lan.iter().enumerate() {
            assert!(!e.net.keep_answer(r, &p), "#{i} {r:?}");
        }
        let public = [
            rr(12, name("dns.google")),
            rr(5, name("example.net")),
            rr(33, srv_ok),
            rr(
                16,
                txt("v=spf1 ip4:93.184.215.0/24 include:_spf.example.com -all"),
            ),
            rr(16, txt("google-site-verification=abc123")),
            rr(65, svcb("", 4, &[93, 184, 215, 14])),
            rr(65, svcb(".", 1, b"\x02h3")),
            rr(6, vec![1, 2, 3]),
        ];
        for (i, r) in public.iter().enumerate() {
            assert!(e.net.keep_answer(r, &p), "#{i} {r:?}");
        }
        // with the LAN grant the LAN's names pass (this Mac's addresses still do not)
        let granted = Policy {
            lan: true,
            ..Policy::default()
        };
        assert!(e.net.keep_answer(&lan[0], &granted));
        assert!(e.net.keep_answer(&lan[5], &granted));
        assert!(!e.net.keep_answer(&rr(1, vec![127, 0, 0, 1]), &granted));
    }

    #[test]
    fn log_rotates_at_its_size() {
        let dir = std::env::temp_dir().join(format!("vmm-netlog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("l.jsonl");
        let mut log = Log::open(&p).unwrap();
        log.max = 4096;
        for i in 0..400 {
            log.write(json!({"event": "x", "i": i}));
        }
        let a = std::fs::metadata(&p).unwrap().len();
        let b = std::fs::metadata(dir.join("l.jsonl.1")).unwrap().len();
        assert!(a <= 4096 && b <= 4096, "{a} {b}");
        for _ in 0..500 {
            log.refused(json!({"proto": "tcp"}));
        }
        let text = std::fs::read_to_string(&p).unwrap()
            + &std::fs::read_to_string(dir.join("l.jsonl.1")).unwrap();
        assert!(text.matches("\"refused\"").count() <= 60);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
