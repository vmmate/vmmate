//! Where a Windows app may send traffic in an `internet` environment (docs/designs/network.md
//! "Destination policy"): the public internet, never this Mac, its loopback services, the LAN,
//! link-local or cloud-metadata addresses, unless the person granted the environment the LAN.
//!
//! The check runs on the address the broker is about to connect or send to (never on a name),
//! so DNS answers that point at private addresses (DNS rebinding) cannot reach the LAN either.
//! Addresses that carry an IPv4 address inside an IPv6 one (v4-mapped, v4-compatible, NAT64,
//! 6to4, Teredo) are judged by the IPv4 address they lead to.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What an address is, for the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// A global unicast address: the internet.
    Public,
    /// RFC 1918, RFC 6598 (carrier-grade NAT, also Tailscale's range), IPv6 unique-local
    /// (fc00::/7) and site-local (fec0::/10): another machine on the LAN or a VPN.
    Private,
    /// 127/8, ::1: this Mac's own loopback services.
    Loopback,
    /// 169.254/16 (cloud metadata 169.254.169.254 included), fe80::/10.
    LinkLocal,
    /// 224/4, 255.255.255.255, ff00::/8: never carried (LAN discovery is the LAN grant's,
    /// not built yet: network.md).
    Multicast,
    /// 0/8, documentation, benchmarking, reserved and other special ranges: nothing to reach.
    Reserved,
}

impl Class {
    pub fn name(self) -> &'static str {
        match self {
            Class::Public => "public",
            Class::Private => "private",
            Class::Loopback => "loopback",
            Class::LinkLocal => "link-local",
            Class::Multicast => "multicast",
            Class::Reserved => "reserved",
        }
    }
}

/// Classify an IPv4 address.
pub fn classify_v4(ip: Ipv4Addr) -> Class {
    let o = ip.octets();
    match o {
        [127, ..] => Class::Loopback,
        [10, ..] | [192, 168, ..] => Class::Private,
        [172, b, ..] if (16..=31).contains(&b) => Class::Private,
        [100, b, ..] if (64..=127).contains(&b) => Class::Private,
        [169, 254, ..] => Class::LinkLocal,
        [a, ..] if a & 0xf0 == 0xe0 => Class::Multicast,
        [255, 255, 255, 255] => Class::Multicast,
        [0, ..] => Class::Reserved,
        // IETF protocol assignments (192.0.0.0/24; the virtual adapter's 192.0.2.0/24 below)
        [192, 0, 0, _] => Class::Reserved,
        // documentation: TEST-NET-1/2/3
        [192, 0, 2, _] | [198, 51, 100, _] | [203, 0, 113, _] => Class::Reserved,
        // benchmarking 198.18.0.0/15
        [198, 18 | 19, ..] => Class::Reserved,
        // 6to4 relay anycast (deprecated), AS112
        [192, 88, 99, _] => Class::Reserved,
        // 240.0.0.0/4 reserved
        [a, ..] if a >= 240 => Class::Reserved,
        _ => Class::Public,
    }
}

/// The IPv4 address an IPv6 address leads to, if it embeds one in a well-known way:
/// v4-mapped (::ffff:0:0/96), v4-compatible (::/96, deprecated), NAT64 (64:ff9b::/96, and a
/// /96 inside the local-use 64:ff9b:1::/48, RFC 8215), 6to4 (2002::/16), Teredo (2001::/32, the
/// client address, which is stored inverted).
///
/// The local-use NAT64 prefix may also be used with a shorter prefix length, which puts the
/// IPv4 address in other octets (RFC 6052 section 2.2, around the "u" octet 8): such an address
/// (octets 6-11 not all zero) has no single reading, so it embeds nothing here and is
/// classified as reserved (refused), never by the octets a /96 would use.
pub fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = ip.segments();
    let o = ip.octets();
    let tail = Ipv4Addr::new(o[12], o[13], o[14], o[15]);
    if s[..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff {
        return Some(tail);
    }
    if s[..6] == [0; 6] && (s[6] != 0 || s[7] > 1) {
        return Some(tail);
    }
    if s[0] == 0x64 && s[1] == 0xff9b && (s[2..6] == [0; 4] || (s[2] == 1 && s[3..6] == [0; 3])) {
        return Some(tail);
    }
    if s[0] == 0x2002 {
        return Some(Ipv4Addr::new(o[2], o[3], o[4], o[5]));
    }
    if s[0] == 0x2001 && s[1] == 0 {
        return Some(Ipv4Addr::new(!o[12], !o[13], !o[14], !o[15]));
    }
    None
}

/// Classify an IPv6 address (an embedded IPv4 address decides when there is one: the
/// stricter of the two).
pub fn classify_v6(ip: Ipv6Addr) -> Class {
    let s = ip.segments();
    let own = if ip.is_loopback() {
        Class::Loopback
    } else if ip.is_unspecified() {
        Class::Reserved
    } else if s[0] & 0xff00 == 0xff00 {
        Class::Multicast
    } else if s[0] & 0xffc0 == 0xfe80 {
        Class::LinkLocal
    } else if s[0] & 0xfe00 == 0xfc00 || s[0] & 0xffc0 == 0xfec0 {
        Class::Private
    } else if (s[0] == 0x2001 && s[1] == 0x0db8) || s[0] == 0x3fff {
        // documentation (2001:db8::/32, 3fff::/20)
        Class::Reserved
    } else if s[0] == 0x0100 && s[1..4] == [0, 0, 0] {
        // discard-only 100::/64
        Class::Reserved
    } else if s[0] == 0x2001 && s[1] < 0x0200 && s[1] != 0 {
        // IETF protocol assignments 2001::/23 (Teredo 2001::/32 is judged by its client below)
        Class::Reserved
    } else if s[0] & 0xe000 != 0x2000 && embedded_v4(ip).is_none() {
        // outside global unicast 2000::/3
        Class::Reserved
    } else {
        Class::Public
    };
    match embedded_v4(ip) {
        Some(v4) => stricter(own, classify_v4(v4)),
        None => own,
    }
}

fn stricter(a: Class, b: Class) -> Class {
    if a == Class::Public { b } else { a }
}

/// Classify any address.
pub fn classify(ip: IpAddr) -> Class {
    match ip {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => classify_v6(v6),
    }
}

/// The address with v4-mapped IPv6 turned into IPv4 (one canonical form for logs and checks).
pub fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// What the person granted the environment beyond the internet (network.md "Grants").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reach {
    /// The LAN grant: private and link-local unicast destinations (never loopback, never this
    /// Mac's own addresses, never cloud metadata, never multicast).
    pub lan: bool,
}

/// Cloud instance metadata endpoints (AWS, GCP, Azure, Oracle, Alibaba share 169.254.169.254;
/// AWS also fd00:ec2::254): refused even with the LAN grant.
pub fn is_metadata(ip: IpAddr) -> bool {
    match canonical(ip) {
        IpAddr::V4(v4) => {
            v4 == Ipv4Addr::new(169, 254, 169, 254) || v4 == Ipv4Addr::new(100, 100, 100, 200)
        }
        IpAddr::V6(v6) => v6 == Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254),
    }
}

/// Ports never reached even on the internet: none. (A port allowlist would break games and
/// apps; the policy is about where, not which service. SMTP 25 is left to providers.)
/// Port 0 is not a destination.
fn port_ok(port: u16) -> bool {
    port != 0
}

/// The decision for one destination: Ok, or the reason it is refused.
pub fn check(ip: IpAddr, port: u16, reach: Reach, host: &HostAddrs) -> Result<(), &'static str> {
    let ip = canonical(ip);
    // the IPv4 address an IPv6 one leads to (NAT64, 6to4, v4-compatible, Teredo) is judged as
    // that address: metadata and this Mac's own addresses included, not only the class
    let inner = match ip {
        IpAddr::V6(v6) => embedded_v4(v6).map(IpAddr::V4),
        IpAddr::V4(_) => None,
    };
    if !port_ok(port) {
        return Err("port 0");
    }
    if is_metadata(ip) || inner.is_some_and(is_metadata) {
        return Err("cloud metadata address");
    }
    if classify(ip) == Class::Loopback {
        return Err("this Mac's loopback");
    }
    if host.is_own(ip) || inner.is_some_and(|v4| host.is_own(v4)) {
        return Err("this Mac's own address");
    }
    // a network this Mac is on is the LAN whatever its addresses look like (a global IPv6
    // /64, a public IPv4 subnet, a VPN's prefix), and its directed broadcast is a broadcast
    // (security review 2, 2026-10-28)
    if host.is_broadcast(ip) || inner.is_some_and(|v4| host.is_broadcast(v4)) {
        return Err("multicast or broadcast");
    }
    let on_link = host.on_mac_network(ip) || inner.is_some_and(|v4| host.on_mac_network(v4));
    match classify(ip) {
        Class::Public if on_link && !reach.lan => Err("on this Mac's network (no LAN grant)"),
        Class::Public => Ok(()),
        Class::Private | Class::LinkLocal if reach.lan => Ok(()),
        Class::Private => Err("LAN address (no LAN grant)"),
        Class::LinkLocal => Err("link-local address (no LAN grant)"),
        Class::Loopback => Err("this Mac's loopback"),
        Class::Multicast => Err("multicast or broadcast"),
        Class::Reserved => Err("reserved or special-purpose address"),
    }
}

/// What this Mac's interfaces and routes say about where the LAN is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Every address on an interface (loopback included).
    pub own: Vec<IpAddr>,
    /// The networks of the non-loopback interfaces (address, prefix length): the LAN, a VPN's
    /// range, a public subnet the Mac is on.
    pub nets: Vec<(IpAddr, u8)>,
    /// Next hops: route gateways and point-to-point peers (a router outside the prefix).
    pub gateways: Vec<IpAddr>,
}

impl Snapshot {
    fn on_network(&self, ip: IpAddr) -> bool {
        self.gateways.contains(&ip) || self.nets.iter().any(|&(n, len)| in_prefix(ip, n, len))
    }

    fn is_broadcast(&self, ip: IpAddr) -> bool {
        let IpAddr::V4(v4) = ip else {
            return false;
        };
        self.nets.iter().any(|&(n, len)| match n {
            IpAddr::V4(n) if len <= 30 => {
                let mask = u32::MAX << (32 - u32::from(len));
                u32::from(v4) == (u32::from(n) & mask) | !mask
            }
            _ => false,
        })
    }
}

/// Whether `ip` lies in `net`/`len` (same family only).
pub fn in_prefix(ip: IpAddr, net: IpAddr, len: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) if len <= 32 => {
            let mask = if len == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(len))
            };
            u32::from(a) & mask == u32::from(n) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(n)) if len <= 128 => {
            let mask = if len == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(len))
            };
            u128::from(a) & mask == u128::from(n) & mask
        }
        _ => false,
    }
}

/// This Mac's own interface addresses (a public IPv6 or IPv4 address of the Mac reaches its
/// own services as loopback does), the networks it is on and its next hops ([`Snapshot`]). Re-read when the kernel reports an address or interface
/// change on a routing socket ([`HostAddrs::watch`]: the broker's thread marks the cache
/// stale at once), and at least every few seconds otherwise.
///
/// Not covered (network.md "Threat model"): the router's WAN address. A connect to it can
/// hairpin (NAT loopback) to a port the router forwards into the LAN, possibly to this Mac;
/// the Mac does not know that address, so the broker cannot refuse it.
pub struct HostAddrs {
    cache: Mutex<(Instant, Snapshot)>,
    ttl: Duration,
    fixed: Option<Snapshot>,
    stale: Arc<AtomicBool>,
    reads: AtomicU64,
    /// Bumped whenever a re-read finds a different snapshot.
    generation: AtomicU64,
    #[cfg(test)]
    test_snap: Mutex<Option<Snapshot>>,
}

impl Default for HostAddrs {
    fn default() -> Self {
        Self::new()
    }
}

impl HostAddrs {
    pub fn new() -> Self {
        HostAddrs {
            cache: Mutex::new((
                Instant::now() - Duration::from_secs(3600),
                Snapshot::default(),
            )),
            ttl: Duration::from_secs(5),
            fixed: None,
            stale: Arc::new(AtomicBool::new(true)),
            reads: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            #[cfg(test)]
            test_snap: Mutex::new(None),
        }
    }

    /// A fixed list of own addresses, on no network (tests).
    pub fn fixed(list: Vec<IpAddr>) -> Self {
        Self::fixed_snapshot(Snapshot {
            own: list,
            ..Snapshot::default()
        })
    }

    /// A fixed snapshot (tests).
    pub fn fixed_snapshot(snap: Snapshot) -> Self {
        HostAddrs {
            fixed: Some(snap),
            ..Self::new()
        }
    }

    /// The next check re-reads the interfaces.
    pub fn mark_stale(&self) {
        self.stale.store(true, Ordering::Release);
    }

    /// How many times the interfaces were read (tests).
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// Watch the kernel's routing socket (PF_ROUTE: no privilege, no privacy prompt) and mark
    /// the cache stale on every address or interface change, so a new LAN or public address
    /// of this Mac is refused from the moment it exists, not up to the cache's age later. The
    /// thread ends with the last owner of this cache.
    pub fn watch(&self) {
        if self.fixed.is_some() {
            return;
        }
        let weak = Arc::downgrade(&self.stale);
        // SAFETY: a new routing socket of ours, owned below.
        let fd = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_UNSPEC) };
        if fd < 0 {
            return;
        }
        // SAFETY: fd is ours.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: fcntl and setsockopt on our own descriptor.
        unsafe {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            let tv = libc::timeval {
                tv_sec: 2,
                tv_usec: 0,
            };
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&raw const tv).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            );
        }
        let _ = std::thread::Builder::new()
            .name("routes".into())
            .spawn(move || {
                let mut buf = vec![0u8; 8192];
                loop {
                    // SAFETY: read into our buffer from our socket.
                    let n =
                        unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                    let Some(stale) = weak.upgrade() else {
                        return;
                    };
                    if n > 0 && route_msg_changes_addrs(&buf[..n as usize], interface_name) {
                        stale.store(true, Ordering::Release);
                    }
                }
            });
    }

    fn with_cache<R>(&self, f: impl FnOnce(&Snapshot) -> R, poisoned: R) -> R {
        #[cfg(test)]
        if let Ok(t) = self.test_snap.lock()
            && let Some(snap) = &*t
        {
            return f(snap);
        }
        if let Some(snap) = &self.fixed {
            return f(snap);
        }
        let Ok(mut c) = self.cache.lock() else {
            return poisoned;
        };
        if self.stale.swap(false, Ordering::AcqRel) || c.0.elapsed() > self.ttl {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let now = snapshot();
            if now != c.1 {
                self.generation.fetch_add(1, Ordering::AcqRel);
            }
            *c = (Instant::now(), now);
        }
        f(&c.1)
    }

    /// Re-read the interfaces and routes if due (stale, or older than the cache's age) and
    /// return the snapshot's generation: a change means connections may now lead somewhere
    /// the policy refuses (the Mac joined a network, a VPN came up).
    pub fn refresh(&self) -> u64 {
        self.with_cache(|_| (), ());
        self.generation.load(Ordering::Acquire)
    }

    /// Put a snapshot in place of the Mac's (tests: its networks change under a running
    /// broker).
    #[cfg(test)]
    pub fn set_test_snapshot(&self, snap: Snapshot) {
        if let Ok(mut t) = self.test_snap.lock() {
            *t = Some(snap);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Whether `ip` is on a network this Mac is on (an interface's prefix) or one of its next
    /// hops. A poisoned cache says yes (fail closed).
    pub fn on_mac_network(&self, ip: IpAddr) -> bool {
        let ip = canonical(ip);
        self.with_cache(|s| s.on_network(ip), true)
    }

    /// Whether `ip` is the directed broadcast address of an IPv4 network this Mac is on.
    pub fn is_broadcast(&self, ip: IpAddr) -> bool {
        let ip = canonical(ip);
        self.with_cache(|s| s.is_broadcast(ip), true)
    }

    /// Whether this Mac has a public IPv6 address (else IPv6 destinations cannot be reached:
    /// the broker answers names with IPv4 only and refuses IPv6 at once, as Windows'
    /// AI_ADDRCONFIG and a missing route do, instead of letting connects hang).
    pub fn has_public_v6(&self) -> bool {
        self.with_cache(
            |s| {
                s.own
                    .iter()
                    .any(|ip| ip.is_ipv6() && classify(*ip) == Class::Public)
            },
            false,
        )
    }

    pub fn is_own(&self, ip: IpAddr) -> bool {
        let ip = canonical(ip);
        // a poisoned cache refuses (fail closed)
        self.with_cache(|s| s.own.contains(&ip), true)
    }
}

/// Whether a routing socket's messages (`rt_msghdr` and kin, back to back) report an address,
/// interface or route change: RTM_NEWADDR, RTM_DELADDR, RTM_IFINFO (an interface up or down),
/// and RTM_ADD, RTM_DELETE, RTM_CHANGE of a gateway route (a new router: review 2).
pub fn route_msg_changes_addrs(mut b: &[u8], name_of: impl Fn(u16) -> Option<String>) -> bool {
    while b.len() >= 4 {
        let len = usize::from(u16::from_ne_bytes([b[0], b[1]]));
        let (version, kind) = (b[2], i32::from(b[3]));
        if len < 4 || len > b.len() {
            return false;
        }
        if i32::from(version) == libc::RTM_VERSION {
            if matches!(
                kind,
                libc::RTM_NEWADDR | libc::RTM_DELADDR | libc::RTM_IFINFO
            ) {
                return true;
            }
            // routes come and go all the time (ARP and neighbour entries); gateway routes move
            // the next hops, and every route of a tunnel may change what a VPN carries
            if matches!(kind, libc::RTM_ADD | libc::RTM_DELETE | libc::RTM_CHANGE)
                && len >= 12
                && (i32::from_ne_bytes([b[8], b[9], b[10], b[11]]) & libc::RTF_GATEWAY != 0
                    || name_of(u16::from_ne_bytes([b[4], b[5]])).is_some_and(|n| is_tunnel(&n)))
            {
                return true;
            }
        }
        b = &b[len..];
    }
    false
}

/// Every address on this Mac's interfaces (getifaddrs; the broker runs outside the sandbox).
pub fn interface_addrs() -> Vec<IpAddr> {
    snapshot().own
}

/// The shortest prefixes taken as a network this Mac is on: a mask shorter than these (an odd
/// tunnel's) would cover much of the internet.
const MIN_V4_PREFIX: u8 = 8;
const MIN_V6_PREFIX: u8 = 32;

/// Read the interfaces (getifaddrs) and the gateway routes (sysctl NET_RT_FLAGS).
pub fn snapshot() -> Snapshot {
    let mut s = Snapshot::default();
    // SAFETY: getifaddrs fills a list we walk read-only and free with freeifaddrs; every
    // sockaddr is read within its own sa_len.
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) == 0 {
            let mut p = head;
            while !p.is_null() {
                let flags = (*p).ifa_flags;
                if let Some(ip) = sa_ip((*p).ifa_addr) {
                    s.own.push(ip);
                    let lo = flags & libc::IFF_LOOPBACK as u32 != 0;
                    if !lo
                        && classify(ip) != Class::LinkLocal
                        && let Some(len) = sa_prefix((*p).ifa_netmask, ip.is_ipv6())
                        && len
                            >= if ip.is_ipv6() {
                                MIN_V6_PREFIX
                            } else {
                                MIN_V4_PREFIX
                            }
                    {
                        s.nets.push((ip, len));
                    }
                    if !lo
                        && flags & libc::IFF_POINTOPOINT as u32 != 0
                        && let Some(peer) = sa_ip((*p).ifa_dstaddr)
                    {
                        s.gateways.push(peer);
                    }
                }
                p = (*p).ifa_next;
            }
            libc::freeifaddrs(head);
        }
    }
    let r = parse_routes(&route_dump(), interface_name);
    for g in r.gateways {
        if !s.gateways.contains(&g) {
            s.gateways.push(g);
        }
    }
    for n in r.tunnel_nets {
        if !s.nets.contains(&n) {
            s.nets.push(n);
        }
    }
    s
}

fn interface_name(index: u16) -> Option<String> {
    let mut b = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: if_indextoname writes at most IF_NAMESIZE bytes, NUL included.
    let p = unsafe { libc::if_indextoname(u32::from(index), b.as_mut_ptr()) };
    if p.is_null() {
        return None;
    }
    // SAFETY: NUL-terminated within `b`.
    Some(
        unsafe { std::ffi::CStr::from_ptr(b.as_ptr()) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// Whether an interface is a VPN's (a tunnel: what it routes is a remote network).
///
/// By name: macOS gives tunnels no interface type of their own (utun is IFT_OTHER, as are
/// other virtual interfaces), so the names are what tells them apart: utun (Network Extension
/// VPNs, WireGuard, Tailscale), ipsec, ppp, tun/tap (tuntaposx, OpenVPN), feth (fake ethernet
/// pairs some VPNs and VMs use), gif (IPv6-in-IPv4) and stf (6to4).
pub fn is_tunnel(name: &str) -> bool {
    ["utun", "ipsec", "ppp", "tun", "tap", "feth", "gif", "stf"]
        .iter()
        .any(|p| {
            name.strip_prefix(p)
                .is_some_and(|n| n.bytes().all(|c| c.is_ascii_digit()))
        })
}

/// The address of a sockaddr (AF_INET, AF_INET6), read within its sa_len.
///
/// # Safety
/// `sa` is null or points at a sockaddr of at least `sa_len` readable bytes.
unsafe fn sa_ip(sa: *const libc::sockaddr) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    // SAFETY: the caller's contract.
    let b = unsafe { std::slice::from_raw_parts(sa.cast::<u8>(), usize::from((*sa).sa_len)) };
    sockaddr_bytes_ip(b)
}

/// The address in a sockaddr's bytes (BSD layout: sa_len, sa_family, then the address).
pub fn sockaddr_bytes_ip(b: &[u8]) -> Option<IpAddr> {
    match i32::from(*b.get(1)?) {
        libc::AF_INET if b.len() >= 8 => Some(IpAddr::V4(Ipv4Addr::new(b[4], b[5], b[6], b[7]))),
        libc::AF_INET6 if b.len() >= 24 => {
            let mut o = [0u8; 16];
            o.copy_from_slice(&b[8..24]);
            Some(IpAddr::V6(Ipv6Addr::from(o)))
        }
        _ => None,
    }
}

/// The prefix length of a netmask sockaddr. The kernel trims a netmask's trailing zero bytes
/// (sa_len 7 for 255.255.255.0, its family sometimes 0), so the bytes past sa_len are zeros.
///
/// # Safety
/// As [`sa_ip`].
unsafe fn sa_prefix(sa: *const libc::sockaddr, v6: bool) -> Option<u8> {
    if sa.is_null() {
        return None;
    }
    // SAFETY: the caller's contract.
    let b = unsafe { std::slice::from_raw_parts(sa.cast::<u8>(), usize::from((*sa).sa_len)) };
    netmask_prefix(b, v6)
}

/// [`sa_prefix`] on bytes; None for a mask that is not contiguous ones.
pub fn netmask_prefix(b: &[u8], v6: bool) -> Option<u8> {
    let (at, n) = if v6 { (8, 16) } else { (4, 4) };
    let mut m = [0u8; 16];
    for (i, d) in m.iter_mut().take(n).enumerate() {
        *d = b.get(at + i).copied().unwrap_or(0);
    }
    let bits = u128::from_be_bytes(m) >> (128 - 8 * n as u32);
    let width = 8 * n as u32;
    let ones = (bits << (128 - width)).leading_ones();
    // contiguous: nothing set after the leading ones
    // the bits after the leading ones (all 128 of them for an empty IPv6 mask: no shift by
    // the full width)
    let rest = if ones >= width {
        0
    } else {
        bits & 1u128.checked_shl(width - ones).unwrap_or(0).wrapping_sub(1)
    };
    (rest == 0).then_some(ones as u8)
}

/// The routing table (NET_RT_DUMP), as the kernel gives it.
fn route_dump() -> Vec<u8> {
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_DUMP, 0];
    let mut len: libc::size_t = 0;
    // SAFETY: sysctl sizes the buffer, then fills at most `len` bytes of it.
    unsafe {
        if libc::sysctl(
            mib.as_mut_ptr(),
            6,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return Vec::new();
        }
        len += len / 4 + 1024; // routes added meanwhile
        let mut buf = vec![0u8; len];
        if libc::sysctl(
            mib.as_mut_ptr(),
            6,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return Vec::new();
        }
        buf.truncate(len);
        buf
    }
}

/// What the routing table adds to a [`Snapshot`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Routes {
    /// The gateways of gateway routes (the default router, also outside every prefix).
    pub gateways: Vec<IpAddr>,
    /// The destinations a VPN routes through its tunnel (a split tunnel's corporate ranges,
    /// public addresses included): the remote LAN (security re-review, 2026-10-28). Not a
    /// default route (/0, nor 0/1 + 128/1, ::/1 + 8000::/1, nor anything shorter than the
    /// minimum prefixes: a full tunnel carries the internet), not a host route the kernel
    /// cloned for a destination it sent to (RTF_WASCLONED: every site a full tunnel reached),
    /// not multicast or link-local.
    pub tunnel_nets: Vec<(IpAddr, u8)>,
}

/// Parse a route dump (rt_msghdr, then the sockaddrs `rtm_addrs` names, each padded to 4
/// bytes); `name_of` names an interface index.
pub fn parse_routes(mut b: &[u8], name_of: impl Fn(u16) -> Option<String>) -> Routes {
    let hdr = std::mem::size_of::<libc::rt_msghdr>();
    let mut out = Routes::default();
    let mut tunnel_routes: std::collections::HashMap<u16, Vec<(IpAddr, u8)>> =
        std::collections::HashMap::new();
    while b.len() >= 4 {
        let len = usize::from(u16::from_ne_bytes([b[0], b[1]]));
        if len < hdr || len > b.len() {
            break;
        }
        let msg = &b[..len];
        let index = u16::from_ne_bytes([msg[4], msg[5]]);
        let flags = i32::from_ne_bytes([msg[8], msg[9], msg[10], msg[11]]);
        let addrs = i32::from_ne_bytes([msg[12], msg[13], msg[14], msg[15]]);
        let (mut dst, mut mask): (Option<IpAddr>, Option<&[u8]>) = (None, None);
        let mut at = hdr;
        for bit in 0..libc::RTAX_MAX {
            if addrs & (1 << bit) == 0 {
                continue;
            }
            let Some(&sl) = msg.get(at) else {
                break;
            };
            let sl = usize::from(sl);
            let sa = &msg[at.min(msg.len())..(at + sl).min(msg.len())];
            match 1 << bit {
                libc::RTA_DST => dst = sockaddr_bytes_ip(sa),
                libc::RTA_NETMASK => mask = Some(sa),
                libc::RTA_GATEWAY => {
                    if flags & libc::RTF_GATEWAY != 0
                        && let Some(ip) = sockaddr_bytes_ip(sa)
                        && !ip.is_unspecified()
                        && !out.gateways.contains(&ip)
                    {
                        out.gateways.push(ip);
                    }
                }
                _ => {}
            }
            at += if sl == 0 { 4 } else { sl.div_ceil(4) * 4 };
        }
        if let Some(d) = dst
            && flags & libc::RTF_WASCLONED == 0
            && !matches!(
                classify(d),
                Class::Multicast | Class::LinkLocal | Class::Loopback
            )
            && name_of(index).is_some_and(|n| is_tunnel(&n))
        {
            let full = if d.is_ipv6() { 128 } else { 32 };
            let len = if flags & libc::RTF_HOST != 0 {
                Some(full)
            } else {
                // no netmask on a network route: the default route
                mask.map_or(Some(0), |m| netmask_prefix(m, d.is_ipv6()))
            };
            if let Some(len) = len {
                tunnel_routes.entry(index).or_default().push((d, len));
            }
        }
        b = &b[len..];
    }
    // per tunnel: one that carries much of the internet is a full tunnel, whatever shape its
    // routes have (WireGuard's "exclude private IPs" swaps the default route for some thirty
    // public prefixes): none of its routes is the LAN. Of the others, the routes at least as
    // long as the minimum prefixes are.
    let mut ifaces: Vec<_> = tunnel_routes.into_iter().collect();
    ifaces.sort_by_key(|(i, _)| *i);
    for (_, routes) in ifaces {
        if carries_the_internet(&routes) {
            continue;
        }
        for (d, len) in routes {
            if len
                >= if d.is_ipv6() {
                    MIN_V6_PREFIX
                } else {
                    MIN_V4_PREFIX
                }
                && !out.tunnel_nets.contains(&(d, len))
            {
                out.tunnel_nets.push((d, len));
            }
        }
    }
    out
}

/// Whether a tunnel's routes together cover more than an eighth of the IPv4 space or of the
/// global IPv6 space (2000::/3): a full tunnel, not a remote LAN.
pub fn carries_the_internet(routes: &[(IpAddr, u8)]) -> bool {
    let (g0, g1) = (0x2000u128 << 112, (0x4000u128 << 112) - 1);
    let mut v4: Vec<(u128, u128)> = Vec::new();
    let mut v6: Vec<(u128, u128)> = Vec::new();
    for &(d, len) in routes {
        match d {
            IpAddr::V4(a) if len <= 32 => {
                let host = u32::MAX.checked_shr(u32::from(len)).unwrap_or(0);
                let start = u32::from(a) & !host;
                v4.push((u128::from(start), u128::from(start | host)));
            }
            IpAddr::V6(a) if len <= 128 => {
                let host = u128::MAX.checked_shr(u32::from(len)).unwrap_or(0);
                let (start, last) = (u128::from(a) & !host, u128::from(a) | host);
                let (s, l) = (start.max(g0), last.min(g1));
                if s <= l {
                    v6.push((s, l));
                }
            }
            _ => {}
        }
    }
    covered(v4) > 1u128 << 29 || covered(v6) > 1u128 << 122
}

/// The number of addresses a set of inclusive ranges covers (overlaps counted once).
fn covered(mut r: Vec<(u128, u128)>) -> u128 {
    r.sort_unstable();
    let mut total = 0u128;
    let mut cur: Option<(u128, u128)> = None;
    for (s, l) in r {
        cur = match cur {
            Some((cs, cl)) if s <= cl.saturating_add(1) => Some((cs, cl.max(l))),
            Some((cs, cl)) => {
                total = total.saturating_add(cl - cs + 1);
                Some((s, l))
            }
            None => Some((s, l)),
        };
    }
    if let Some((cs, cl)) = cur {
        total = total.saturating_add((cl - cs).saturating_add(1));
    }
    total
}

/// Names never resolved without the LAN grant: they are answered by multicast DNS or a LAN
/// resolver (`.local`, single labels, `home.arpa`, `.lan`, `.internal`), or are reverse
/// lookups of private ranges. Resolving them could make macOS ask the person about local
/// network access (network.md "No privacy prompts"), and they name the LAN.
pub fn local_only_name(name: &str) -> bool {
    let n = name.trim_end_matches('.').to_ascii_lowercase();
    if !n.contains('.') {
        return true;
    }
    const SUFFIXES: &[&str] = &[
        "local",
        "home.arpa",
        "lan",
        "internal",
        "localhost",
        "localdomain",
        "intranet",
        "corp",
        "home",
        "254.169.in-addr.arpa",
        "10.in-addr.arpa",
        "168.192.in-addr.arpa",
        "127.in-addr.arpa",
        "0.in-addr.arpa",
        "d.f.ip6.arpa",
        "c.f.ip6.arpa",
        "8.e.f.ip6.arpa",
        "9.e.f.ip6.arpa",
        "a.e.f.ip6.arpa",
        "b.e.f.ip6.arpa",
    ];
    if SUFFIXES.iter().any(|s| {
        n == *s
            || (n.len() > s.len() && n.ends_with(s) && n.as_bytes()[n.len() - s.len() - 1] == b'.')
    }) {
        return true;
    }
    // 172.16-31.in-addr.arpa (RFC 1918), 100.64-127.in-addr.arpa (RFC 6598: carrier-grade
    // NAT, Tailscale's addresses; Tailscale's IPv6 fd7a:115c:a1e0::/48 is under d.f.ip6.arpa)
    for (zone, lo, hi) in [
        (".172.in-addr.arpa", 16, 31),
        (".100.in-addr.arpa", 64, 127),
    ] {
        if let Some(rest) = n.strip_suffix(zone)
            && let Some(b) = rest.rsplit('.').next().and_then(|b| b.parse::<u8>().ok())
        {
            return (lo..=hi).contains(&b);
        }
    }
    false
}

/// A DNS name as Windows apps send it: LDH labels (underscores allowed for SRV-style names),
/// 1-63 bytes each, at most 253 in all.
pub fn valid_name(name: &str) -> bool {
    let n = name.strip_suffix('.').unwrap_or(name);
    !n.is_empty()
        && n.len() <= 253
        && n.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse().unwrap())
    }
    fn v6(s: &str) -> IpAddr {
        IpAddr::V6(s.parse().unwrap())
    }

    #[test]
    fn ipv4_classes() {
        assert_eq!(classify(v4("93.184.215.14")), Class::Public);
        assert_eq!(classify(v4("1.1.1.1")), Class::Public);
        assert_eq!(classify(v4("8.8.8.8")), Class::Public);
        for p in [
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.1.1",
        ] {
            assert_eq!(classify(v4(p)), Class::Private, "{p}");
        }
        assert_eq!(classify(v4("172.15.0.1")), Class::Public);
        assert_eq!(classify(v4("172.32.0.1")), Class::Public);
        assert_eq!(classify(v4("100.63.0.1")), Class::Public);
        assert_eq!(classify(v4("127.0.0.1")), Class::Loopback);
        assert_eq!(classify(v4("127.200.1.1")), Class::Loopback);
        assert_eq!(classify(v4("169.254.169.254")), Class::LinkLocal);
        assert_eq!(classify(v4("224.0.0.251")), Class::Multicast);
        assert_eq!(classify(v4("239.255.255.250")), Class::Multicast);
        assert_eq!(classify(v4("255.255.255.255")), Class::Multicast);
        for r in [
            "0.0.0.0",
            "0.1.2.3",
            "192.0.2.1",
            "192.0.2.2",
            "198.51.100.1",
            "203.0.113.9",
            "198.18.0.1",
            "240.0.0.1",
            "192.0.0.8",
        ] {
            assert_eq!(classify(v4(r)), Class::Reserved, "{r}");
        }
    }

    #[test]
    fn ipv6_classes_and_embedded_ipv4() {
        assert_eq!(classify(v6("2606:4700:4700::1111")), Class::Public);
        assert_eq!(classify(v6("2a00:1450:4001:80b::200e")), Class::Public);
        assert_eq!(classify(v6("::1")), Class::Loopback);
        assert_eq!(classify(v6("::")), Class::Reserved);
        assert_eq!(classify(v6("fe80::1")), Class::LinkLocal);
        assert_eq!(classify(v6("fdc2:6417:c820:45eb::1")), Class::Private);
        assert_eq!(classify(v6("fec0::1")), Class::Private);
        assert_eq!(classify(v6("ff02::fb")), Class::Multicast);
        assert_eq!(classify(v6("2001:db8::1")), Class::Reserved);
        assert_eq!(classify(v6("100::1")), Class::Reserved);
        // v4-mapped, NAT64, 6to4, Teredo lead to an IPv4 address that decides
        assert_eq!(classify(v6("::ffff:192.168.1.1")), Class::Private);
        assert_eq!(classify(v6("::ffff:127.0.0.1")), Class::Loopback);
        assert_eq!(classify(v6("::ffff:1.1.1.1")), Class::Public);
        assert_eq!(classify(v6("64:ff9b::a00:1")), Class::Private);
        assert_eq!(classify(v6("64:ff9b::808:808")), Class::Public);
        assert_eq!(classify(v6("2002:c0a8:0101::1")), Class::Private);
        assert_eq!(classify(v6("2002:0808:0808::1")), Class::Public);
        // Teredo client 192.168.1.1 stored inverted: 3f57:fefe
        assert_eq!(
            classify(v6("2001:0:4136:e378:8000:63bf:3f57:fefe")),
            Class::Private
        );
        assert_eq!(classify(v6("::127.0.0.1")), Class::Loopback);
        assert_eq!(classify(v6("::a00:1")), Class::Private);
    }

    #[test]
    fn policy_refuses_lan_mac_and_metadata() {
        let host = HostAddrs::fixed(vec![
            v4("192.168.1.23"),
            v4("203.0.114.7"),
            v6("2a01:4f8::7"),
        ]);
        let none = Reach::default();
        let lan = Reach { lan: true };
        assert!(check(v4("93.184.215.14"), 443, none, &host).is_ok());
        assert!(check(v4("93.184.215.14"), 0, none, &host).is_err());
        assert!(check(v4("192.168.1.1"), 80, none, &host).is_err());
        assert!(check(v4("192.168.1.1"), 80, lan, &host).is_ok());
        assert!(check(v6("fe80::1"), 80, lan, &host).is_ok());
        // never, whatever the grant
        for (ip, why) in [
            (v4("127.0.0.1"), "loopback"),
            (v6("::1"), "loopback"),
            (v6("::ffff:127.0.0.1"), "loopback"),
            (v4("169.254.169.254"), "metadata"),
            (v6("fd00:ec2::254"), "metadata"),
            (v4("192.168.1.23"), "own"),
            (v6("::ffff:192.168.1.23"), "own"),
            (v4("203.0.114.7"), "own public"),
            (v6("2a01:4f8::7"), "own v6"),
            (v4("224.0.0.251"), "mdns"),
            (v4("255.255.255.255"), "broadcast"),
            (v4("0.0.0.0"), "any"),
            (v4("192.0.2.1"), "virtual gateway"),
        ] {
            assert!(check(ip, 443, lan, &host).is_err(), "{why}: {ip}");
        }
    }

    #[test]
    fn local_only_names() {
        for n in [
            "printer.local",
            "PRINTER.LOCAL.",
            "nas",
            "router.home.arpa",
            "box.lan",
            "1.1.168.192.in-addr.arpa",
            "4.3.20.172.in-addr.arpa",
            "x.internal",
            // review finding 9: carrier-grade NAT and Tailscale reverse names, 0/8
            "1.0.64.100.in-addr.arpa",
            "200.100.100.100.in-addr.arpa",
            "9.9.127.100.in-addr.arpa",
            "1.2.3.0.in-addr.arpa",
        ] {
            assert!(local_only_name(n), "{n}");
        }
        for n in [
            "example.com",
            "www.google.com",
            "4.3.2.172.in-addr.arpa",
            "8.8.8.8.in-addr.arpa",
            "1.0.63.100.in-addr.arpa",
            "1.0.128.100.in-addr.arpa",
            "1.1.1.10.in-addr.arpa.example.com",
            "localhost.example.com",
        ] {
            assert!(!local_only_name(n), "{n}");
        }
        assert!(valid_name("_ldap._tcp.example.com"));
        assert!(valid_name("example.com."));
        assert!(!valid_name("a..b"));
        assert!(!valid_name("exa mple.com"));
        assert!(!valid_name(&"a".repeat(64)));
        assert!(!valid_name(""));
    }

    /// Review finding 5 (2026-10-27): an IPv6 address that leads to an IPv4 address is judged
    /// as that address for metadata and this Mac's own addresses too, not only its class.
    #[test]
    fn embedded_ipv4_reaches_neither_metadata_nor_the_mac() {
        let host = HostAddrs::fixed(vec![v4("192.168.1.23"), v4("203.0.114.7")]);
        let lan = Reach { lan: true };
        for (ip, why) in [
            ("64:ff9b::a9fe:a9fe", "NAT64 metadata"),
            ("2002:a9fe:a9fe::1", "6to4 metadata"),
            ("::169.254.169.254", "v4-compatible metadata"),
            ("64:ff9b::6464:64c8", "NAT64 Alibaba metadata"),
            ("64:ff9b::cb00:7207", "NAT64 to the Mac's public address"),
            ("2002:cb00:7207::1", "6to4 to the Mac's public address"),
            ("::203.0.114.7", "v4-compatible to the Mac"),
            ("64:ff9b::c0a8:117", "NAT64 to the Mac's LAN address"),
        ] {
            assert!(check(v6(ip), 443, lan, &host).is_err(), "{why}: {ip}");
        }
        assert!(check(v6("64:ff9b::808:808"), 443, lan, &host).is_ok());
        // the local-use NAT64 prefix: a /96 inside it reads the last four octets; any other
        // use of it (the IPv4 address elsewhere, RFC 6052) is refused, never misread
        assert_eq!(classify(v6("64:ff9b:1::a00:1")), Class::Private);
        assert_eq!(classify(v6("64:ff9b:1::808:808")), Class::Public);
        // a /48 layout of 10.0.0.1 (octets 6-7 and 9-10) whose last octets read as 8.8.8.8:
        // no single reading, reserved
        assert_eq!(classify(v6("64:ff9b:1:a00:1:100:808:808")), Class::Reserved);
        assert!(check(v6("64:ff9b:1:a00:1:100:808:808"), 80, lan, &host).is_err());
    }

    /// Review finding 10: an address change reported by the kernel is seen at once.
    #[test]
    fn host_addresses_are_reread_when_marked_stale() {
        let h = HostAddrs {
            ttl: Duration::from_secs(3600),
            ..HostAddrs::new()
        };
        h.is_own(v4("127.0.0.1"));
        h.is_own(v4("127.0.0.1"));
        assert_eq!(h.reads(), 1, "cached");
        h.mark_stale();
        h.is_own(v4("127.0.0.1"));
        assert_eq!(h.reads(), 2, "re-read after a change");
        // routing messages: rt_msglen, version, type
        let msg = |kind: i32| {
            let mut m = vec![0u8; 20];
            m[..2].copy_from_slice(&20u16.to_ne_bytes());
            m[2] = libc::RTM_VERSION as u8;
            m[3] = kind as u8;
            m
        };
        assert!(route_msg_changes_addrs(&msg(libc::RTM_NEWADDR), |_| None));
        assert!(route_msg_changes_addrs(&msg(libc::RTM_DELADDR), |_| None));
        assert!(route_msg_changes_addrs(&msg(libc::RTM_IFINFO), |_| None));
        assert!(!route_msg_changes_addrs(&msg(libc::RTM_GET), |_| None));
        let mut two = msg(libc::RTM_GET);
        two.extend(msg(libc::RTM_NEWADDR));
        assert!(route_msg_changes_addrs(&two, |_| None));
        assert!(!route_msg_changes_addrs(&[0, 0, 5, 12], |_| None));
        assert!(!route_msg_changes_addrs(&[200, 0, 5, 12], |_| None));
        // the watcher starts and ends with its cache
        let w = HostAddrs::new();
        w.watch();
        drop(w);
    }

    #[test]
    fn ipv6_reach_follows_the_macs_addresses() {
        assert!(
            !HostAddrs::fixed(vec![v4("192.168.1.2"), v6("fdc2::1"), v6("fe80::1")])
                .has_public_v6()
        );
        assert!(HostAddrs::fixed(vec![v6("2a01:4f8::7")]).has_public_v6());
    }

    /// Security review 2 (2026-10-28): a network the Mac is on is the LAN whatever its
    /// addresses look like (a global IPv6 /64, a public IPv4 subnet), so are its next hops,
    /// and a subnet's directed broadcast is never carried.
    #[test]
    fn the_macs_own_networks_are_the_lan() {
        let host = HostAddrs::fixed_snapshot(Snapshot {
            own: vec![v4("81.2.69.10"), v6("2a01:4f8:1:2::10")],
            nets: vec![(v4("81.2.69.10"), 24), (v6("2a01:4f8:1:2::10"), 64)],
            gateways: vec![v4("81.2.68.1")],
        });
        let lan = Reach { lan: true };
        let none = Reach::default();
        for ip in [
            "81.2.69.20",
            "81.2.68.1",
            "2a01:4f8:1:2::99",
            "64:ff9b::5102:4514", // NAT64 of 81.2.69.20
            "::ffff:81.2.69.20",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert_eq!(
                check(ip, 80, none, &host),
                Err("on this Mac's network (no LAN grant)"),
                "{ip}"
            );
            assert_eq!(check(ip, 80, lan, &host), Ok(()), "{ip} with the LAN grant");
        }
        for ip in ["81.2.69.255", "64:ff9b::5102:45ff"] {
            let ip: IpAddr = ip.parse().unwrap();
            for r in [none, lan] {
                assert_eq!(
                    check(ip, 80, r, &host),
                    Err("multicast or broadcast"),
                    "{ip}"
                );
            }
        }
        // next door is the internet
        for ip in ["81.2.70.1", "2a01:4f8:1:3::1", "93.184.215.14"] {
            assert_eq!(check(ip.parse().unwrap(), 80, none, &host), Ok(()), "{ip}");
        }
        // the Mac itself stays refused with the grant
        assert!(check(v4("81.2.69.10"), 80, lan, &host).is_err());
    }

    #[test]
    fn prefixes_netmasks_and_route_dumps_parse() {
        assert!(in_prefix(v4("10.1.2.3"), v4("10.1.0.0"), 16));
        assert!(!in_prefix(v4("10.2.0.1"), v4("10.1.0.0"), 16));
        assert!(!in_prefix(v4("10.1.2.3"), v6("::a01:203"), 16));
        assert!(in_prefix(v6("2a01::1"), v6("2a01::ffff"), 64));
        // netmasks as getifaddrs gives them: trailing zero bytes trimmed, family sometimes 0
        assert_eq!(
            netmask_prefix(&[7, 0, 0, 0, 255, 255, 255], false),
            Some(24)
        );
        assert_eq!(
            netmask_prefix(&[8, 2, 0, 0, 255, 255, 255, 255], false),
            Some(32)
        );
        assert_eq!(netmask_prefix(&[5, 0, 0, 0, 255], false), Some(8));
        assert_eq!(netmask_prefix(&[0], false), Some(0));
        assert_eq!(netmask_prefix(&[8, 2, 0, 0, 255, 0, 255, 0], false), None);
        // empty masks of both widths (an IPv6 one shifted by all 128 bits in debug builds)
        assert_eq!(netmask_prefix(&[28, 30], true), Some(0));
        assert_eq!(netmask_prefix(&[0u8; 28], true), Some(0));
        let mut odd = vec![28u8, 30, 0, 0, 0, 0, 0, 0];
        odd.extend([0u8, 0, 0, 1]);
        assert_eq!(netmask_prefix(&odd, true), None);
        let mut m6 = vec![16u8, 30, 0, 0, 0, 0, 0, 0];
        m6.extend([255u8; 8]);
        assert_eq!(netmask_prefix(&m6, true), Some(64));
        // a route dump: one gateway route (dst 0.0.0.0, gateway 192.0.2.254), one direct
        let hdr = std::mem::size_of::<libc::rt_msghdr>();
        let msg = |flags: i32, gw: &[u8]| {
            let mut m = vec![0u8; hdr];
            m[2] = libc::RTM_VERSION as u8;
            m[8..12].copy_from_slice(&flags.to_ne_bytes());
            m[12..16].copy_from_slice(&(libc::RTA_DST | libc::RTA_GATEWAY).to_ne_bytes());
            m.extend([16u8, libc::AF_INET as u8, 0, 0, 0, 0, 0, 0]);
            m.extend([0u8; 8]);
            m.extend(gw);
            let n = m.len() as u16;
            m[..2].copy_from_slice(&n.to_ne_bytes());
            m
        };
        let mut dump = msg(
            libc::RTF_GATEWAY | libc::RTF_UP,
            &[
                16,
                libc::AF_INET as u8,
                0,
                0,
                192,
                0,
                2,
                254,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ],
        );
        dump.extend(msg(
            libc::RTF_UP,
            &[
                20,
                libc::AF_LINK as u8,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ],
        ));
        let none = |_| None;
        assert_eq!(parse_routes(&dump, none).gateways, vec![v4("192.0.2.254")]);
        assert_eq!(parse_routes(&dump[..10], none), Routes::default());
        // gateway route changes mark the cache stale; host routes without a gateway do not
        let mut add = msg(libc::RTF_GATEWAY, &[]);
        add[3] = libc::RTM_ADD as u8;
        assert!(route_msg_changes_addrs(&add, |_| None));
        let mut arp = msg(libc::RTF_UP, &[]);
        arp[3] = libc::RTM_ADD as u8;
        assert!(!route_msg_changes_addrs(&arp, |_| None));
    }

    /// Security re-review (2026-10-28): what a VPN routes through its tunnel is the remote
    /// LAN, public addresses included; its default routes (a full tunnel), the host routes the
    /// kernel cloned for each destination, multicast and other interfaces' routes are not.
    #[test]
    fn split_tunnel_destinations_are_the_lan() {
        let hdr = std::mem::size_of::<libc::rt_msghdr>();
        let sa4 = |ip: &str| {
            let o = v4(ip);
            let IpAddr::V4(o) = o else { unreachable!() };
            let mut b = vec![16u8, libc::AF_INET as u8, 0, 0];
            b.extend(o.octets());
            b.extend([0u8; 8]);
            b
        };
        let sa6 = |ip: &str| {
            let IpAddr::V6(o) = v6(ip) else {
                unreachable!()
            };
            let mut b = vec![28u8, libc::AF_INET6 as u8, 0, 0, 0, 0, 0, 0];
            b.extend(o.octets());
            b.extend([0u8; 4]);
            b
        };
        let mask4 = |len: u32| {
            let m = if len == 0 { 0 } else { u32::MAX << (32 - len) };
            let mut b = vec![8u8, 0, 0, 0];
            b.extend(m.to_be_bytes());
            b
        };
        let mask6 = |len: u32| {
            let m = if len == 0 {
                0
            } else {
                u128::MAX << (128 - len)
            };
            let mut b = vec![24u8, 0, 0, 0, 0, 0, 0, 0];
            b.extend(&m.to_be_bytes()[..16]);
            b
        };
        let route = |index: u16, flags: i32, dst: Vec<u8>, mask: Option<Vec<u8>>| {
            let mut m = vec![0u8; hdr];
            m[2] = libc::RTM_VERSION as u8;
            m[4..6].copy_from_slice(&index.to_ne_bytes());
            m[8..12].copy_from_slice(&(flags | libc::RTF_UP).to_ne_bytes());
            let mut addrs = libc::RTA_DST | libc::RTA_GATEWAY;
            m.extend(&dst);
            // the gateway: the interface itself (AF_LINK), padded
            m.extend([20u8, libc::AF_LINK as u8]);
            m.extend([0u8; 18]);
            if let Some(mk) = mask {
                addrs |= libc::RTA_NETMASK;
                m.extend(&mk);
                m.resize(m.len().div_ceil(4) * 4, 0);
            }
            m[12..16].copy_from_slice(&addrs.to_ne_bytes());
            let n = m.len() as u16;
            m[..2].copy_from_slice(&n.to_ne_bytes());
            m
        };
        // utun4: a split tunnel; tun0, gif0: full tunnels of the shapes VPNs use (the /1
        // pairs, a default route with /2s), whose corporate routes then count for nothing;
        // en0: not a tunnel
        let (utun, en, tun, gif) = (9u16, 4u16, 11u16, 12u16);
        let mut dump = Vec::new();
        for r in [
            route(utun, 0, sa4("81.5.0.0"), Some(mask4(16))),
            route(utun, 0, sa6("2a00:1450::"), Some(mask6(32))),
            route(
                utun,
                libc::RTF_HOST | libc::RTF_WASCLONED,
                sa4("93.184.215.14"),
                None,
            ),
            route(utun, libc::RTF_HOST, sa4("81.6.1.1"), None),
            route(utun, 0, sa4("224.0.0.0"), Some(mask4(4))),
            route(tun, 0, sa4("0.0.0.0"), Some(mask4(1))),
            route(tun, 0, sa4("128.0.0.0"), Some(mask4(1))),
            route(tun, 0, sa4("81.8.0.0"), Some(mask4(16))),
            route(tun, 0, sa6("::"), Some(mask6(1))),
            route(tun, 0, sa6("8000::"), Some(mask6(1))),
            route(gif, 0, sa4("0.0.0.0"), None),
            route(gif, 0, sa4("64.0.0.0"), Some(mask4(2))),
            route(gif, 0, sa4("81.9.0.0"), Some(mask4(16))),
            route(en, 0, sa4("81.7.0.0"), Some(mask4(16))),
        ] {
            dump.extend(r);
        }
        let names = |i: u16| match i {
            9 => Some("utun4".to_string()),
            4 => Some("en0".to_string()),
            11 => Some("tun0".to_string()),
            12 => Some("gif0".to_string()),
            _ => None,
        };
        let r = parse_routes(&dump, names);
        assert_eq!(
            r.tunnel_nets,
            vec![
                (v4("81.5.0.0"), 16),
                (v6("2a00:1450::"), 32),
                (v4("81.6.1.1"), 32)
            ]
        );
        assert!(
            r.gateways.is_empty(),
            "interface routes have no gateway address"
        );
        let host = HostAddrs::fixed_snapshot(Snapshot {
            nets: r.tunnel_nets,
            ..Snapshot::default()
        });
        for ip in ["81.5.3.4", "81.6.1.1", "2a00:1450:4001::1"] {
            assert_eq!(
                check(ip.parse().unwrap(), 443, Reach::default(), &host),
                Err("on this Mac's network (no LAN grant)"),
                "{ip}"
            );
            assert_eq!(
                check(ip.parse().unwrap(), 443, Reach { lan: true }, &host),
                Ok(())
            );
        }
        for ip in [
            "81.7.0.1",
            "81.8.0.1",
            "81.9.0.1",
            "93.184.215.14",
            "8.8.8.8",
            "2606:4700::1",
        ] {
            assert_eq!(
                check(ip.parse().unwrap(), 443, Reach::default(), &host),
                Ok(()),
                "{ip}"
            );
        }
    }

    /// Re-review of 5d25e551: WireGuard's "exclude private IPs" replaces the default route
    /// with these public prefixes (the official AllowedIPs list, plus ::/0); taken as the LAN
    /// they would cut the person off from most of the internet. A tunnel that carries that
    /// much is a full tunnel: none of its routes is the LAN.
    #[test]
    fn wireguard_excluding_private_ips_is_a_full_tunnel() {
        const ALLOWED: &[&str] = &[
            "0.0.0.0/5",
            "8.0.0.0/7",
            "11.0.0.0/8",
            "12.0.0.0/6",
            "16.0.0.0/4",
            "32.0.0.0/3",
            "64.0.0.0/2",
            "128.0.0.0/3",
            "160.0.0.0/5",
            "168.0.0.0/6",
            "172.0.0.0/12",
            "172.32.0.0/11",
            "172.64.0.0/10",
            "172.128.0.0/9",
            "173.0.0.0/8",
            "174.0.0.0/7",
            "176.0.0.0/4",
            "192.0.0.0/9",
            "192.128.0.0/11",
            "192.160.0.0/13",
            "192.169.0.0/16",
            "192.170.0.0/15",
            "192.172.0.0/14",
            "192.176.0.0/12",
            "192.192.0.0/10",
            "193.0.0.0/8",
            "194.0.0.0/7",
            "196.0.0.0/6",
            "200.0.0.0/5",
            "208.0.0.0/4",
            "::/0",
        ];
        let routes: Vec<(IpAddr, u8)> = ALLOWED
            .iter()
            .map(|p| {
                let (a, l) = p.split_once('/').unwrap();
                (a.parse().unwrap(), l.parse().unwrap())
            })
            .collect();
        assert!(carries_the_internet(&routes));
        // only the IPv4 part, or only the IPv6 default: each alone is a full tunnel
        assert!(carries_the_internet(&routes[..routes.len() - 1]));
        assert!(carries_the_internet(&[(v6("::"), 0)]));
        // through a route dump: nothing of it is the LAN, and the internet stays reachable
        let hdr = std::mem::size_of::<libc::rt_msghdr>();
        let mut dump = Vec::new();
        for &(d, len) in &routes {
            let mut m = vec![0u8; hdr];
            m[2] = libc::RTM_VERSION as u8;
            m[4..6].copy_from_slice(&7u16.to_ne_bytes());
            m[8..12].copy_from_slice(&libc::RTF_UP.to_ne_bytes());
            m[12..16].copy_from_slice(&(libc::RTA_DST | libc::RTA_NETMASK).to_ne_bytes());
            match d {
                IpAddr::V4(a) => {
                    m.extend([16u8, libc::AF_INET as u8, 0, 0]);
                    m.extend(a.octets());
                    m.extend([0u8; 8]);
                    let mk = if len == 0 {
                        0
                    } else {
                        u32::MAX << (32 - u32::from(len))
                    };
                    m.extend([8u8, 0, 0, 0]);
                    m.extend(mk.to_be_bytes());
                }
                IpAddr::V6(a) => {
                    m.extend([28u8, libc::AF_INET6 as u8, 0, 0, 0, 0, 0, 0]);
                    m.extend(a.octets());
                    m.extend([0u8; 4]);
                    let mk = u128::MAX.checked_shl(128 - u32::from(len)).unwrap_or(0);
                    m.extend([24u8, 0, 0, 0, 0, 0, 0, 0]);
                    m.extend(mk.to_be_bytes());
                }
            }
            let n = m.len() as u16;
            m[..2].copy_from_slice(&n.to_ne_bytes());
            dump.extend(m);
        }
        let r = parse_routes(&dump, |_| Some("utun3".to_string()));
        assert!(r.tunnel_nets.is_empty(), "{:?}", r.tunnel_nets);
        let host = HostAddrs::fixed_snapshot(Snapshot {
            nets: r.tunnel_nets,
            ..Snapshot::default()
        });
        for ip in [
            "11.1.1.1",
            "173.194.0.1",
            "193.0.0.1",
            "208.67.222.222",
            "2606:4700::1",
        ] {
            assert_eq!(
                check(ip.parse().unwrap(), 443, Reach::default(), &host),
                Ok(()),
                "{ip}"
            );
        }
        // a corporate split tunnel is not a full one: a /8, a few /16s, a /32 of IPv6
        let corp = [
            (v4("10.0.0.0"), 8),
            (v4("81.5.0.0"), 16),
            (v4("81.6.0.0"), 16),
            (v6("2a00:1450::"), 32),
        ];
        assert!(!carries_the_internet(&corp));
        // overlaps count once: 16 copies of a /4 are still a sixteenth
        assert!(!carries_the_internet(&vec![(v4("16.0.0.0"), 4); 16]));
        // exactly an eighth is not more than one; just past it is
        assert!(!carries_the_internet(&[
            (v4("16.0.0.0"), 4),
            (v4("32.0.0.0"), 4)
        ]));
        assert!(carries_the_internet(&[
            (v4("16.0.0.0"), 4),
            (v4("32.0.0.0"), 4),
            (v4("48.0.0.1"), 32)
        ]));
    }

    #[test]
    fn tunnel_names() {
        for n in [
            "utun0", "utun12", "ipsec0", "ppp0", "tun3", "tap0", "feth1", "gif0", "stf0",
        ] {
            assert!(is_tunnel(n), "{n}");
        }
        for n in [
            "en0",
            "bridge100",
            "lo0",
            "awdl0",
            "llw0",
            "anpi0",
            "tunnel",
            "utunx",
            "tapir0",
        ] {
            assert!(!is_tunnel(n), "{n}");
        }
        // any route change on a tunnel marks the snapshot stale (a VPN's routes); on other
        // interfaces only gateway routes do
        let hdr = std::mem::size_of::<libc::rt_msghdr>();
        let msg = |index: u16| {
            let mut m = vec![0u8; hdr];
            m[..2].copy_from_slice(&(hdr as u16).to_ne_bytes());
            m[2] = libc::RTM_VERSION as u8;
            m[3] = libc::RTM_ADD as u8;
            m[4..6].copy_from_slice(&index.to_ne_bytes());
            m
        };
        let names = |i: u16| Some(if i == 9 { "utun4" } else { "en0" }.to_string());
        assert!(route_msg_changes_addrs(&msg(9), names));
        assert!(!route_msg_changes_addrs(&msg(4), names));
    }

    #[test]
    fn host_addresses_are_read() {
        // the Mac has at least its loopback interface
        let all = interface_addrs();
        assert!(all.contains(&v4("127.0.0.1")), "{all:?}");
        let h = HostAddrs::new();
        assert!(h.is_own(v4("127.0.0.1")));
        // every IPv4 address of a non-loopback interface lies in a network of the snapshot,
        // and loopback is never one
        let snap = snapshot();
        assert!(snap.nets.iter().all(|&(n, _)| !n.is_loopback()), "{snap:?}");
        for &(n, len) in &snap.nets {
            assert!(snap.on_network(n), "{n}/{len}");
        }
    }
}
