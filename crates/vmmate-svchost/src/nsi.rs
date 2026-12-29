// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - include/wine/nsi.h
//   Copyright 2021 Huw Davies
// - include/wine/server_protocol.h: no copyright line; generated from server/protocol.def
//   Copyright (C) 2001 Alexandre Julliard
// - dlls/nsiproxy.sys/device.c
//   Copyright 2021 Huw Davies
// - dlls/nsiproxy.sys/nsi.c
//   Copyright 2021 Huw Davies
// - dlls/nsiproxy.sys/ndis.c
//   Copyright 2003, 2006, 2011 Juan Lang
//   Copyright 2021 Huw Davies
// - dlls/nsiproxy.sys/ip.c
//   Copyright 2003, 2006, 2011 Juan Lang
//   Copyright 2021 Huw Davies
// - dlls/nsiproxy.sys/tcp.c
//   Copyright 2003, 2006, 2011 Juan Lang
//   Copyright 2007 TransGaming Technologies Inc.
//   Copyright 2021 Huw Davies
// - dlls/nsiproxy.sys/udp.c
//   Copyright 2003, 2006, 2011 Juan Lang
//   Copyright 2021 Huw Davies
//! The network store interface (`\Device\Nsi`), in place of Wine's nsiproxy.sys: the
//! tables iphlpapi, ws2_32 and dhcpcsvc read through nsi.dll (adapters, addresses,
//! routes, IP interfaces, TCP/UDP endpoints and statistics).
//!
//! The answers are the *sandbox's* network, computed here from a [`NetView`], not the
//! host's: VMMate environments have no IP egress (policy: unix sockets in the server dir
//! only), so the view is the loopback interface (127.0.0.1/8, ::1/128) and nothing else.
//! Wine's nsiproxy walks the host instead (`getifaddrs`, routing sysctls, the TCP/UDP
//! socket tables of every host process), which hands the app the Mac's interfaces, MAC
//! addresses and connections. No syscall is made to answer a query here.
//!
//! Wire format: Wine's private IOCTLs (`include/wine/nsi.h`): ENUMERATE_ALL (all records
//! of a table, in four arrays: keys, rw, dynamic, static), GET_ALL_PARAMETERS (one
//! record by key), GET_PARAMETER (a slice of one record's part), CHANGE_NOTIFICATION
//! (pending until cancelled: the sandbox's network never changes) and ICMP_ECHO
//! (icmp.rs: answered from this view, no socket). Record layouts are Wine's, checked against sizes
//! measured from its headers.

use crate::devproto::{
    IoctlBuf, Le, Outcome, Put, STATUS_BUFFER_OVERFLOW, STATUS_INVALID_PARAMETER, STATUS_NOT_FOUND,
    STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_SUCCESS,
};

const fn ctl(func: u32) -> u32 {
    (0x12 << 16) | (func << 2)
}
pub const IOCTL_NSIPROXY_WINE_ENUMERATE_ALL: u32 = ctl(0x400);
pub const IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS: u32 = ctl(0x401);
pub const IOCTL_NSIPROXY_WINE_GET_PARAMETER: u32 = ctl(0x402);
pub const IOCTL_NSIPROXY_WINE_ICMP_ECHO: u32 = ctl(0x403);
pub const IOCTL_NSIPROXY_WINE_CHANGE_NOTIFICATION: u32 = ctl(0x404);

/// NPI_MODULEID numbers (`NPI_MS_*_MODULEID`: GUID eb004a00+n-9b1a-11d4-9123-0050047759bc).
const NDIS: u32 = 0x11;
const IPV4: u32 = 0x00;
const IPV6: u32 = 0x01;
const UDP: u32 = 0x02;
const TCP: u32 = 0x03;

const MIB_IF_TYPE_LOOPBACK: u32 = 24;
const IF_MAX_STRING_SIZE: usize = 256;

/// Which NSI module a request names (None: not an MS module GUID).
fn module(m: &[u8]) -> Option<u32> {
    const TAIL: [u8; 12] = [
        0x1a, 0x9b, 0xd4, 0x11, 0x91, 0x23, 0x00, 0x50, 0x04, 0x77, 0x59, 0xbc,
    ];
    if m.u32_at(4)? != 1 || m.get(12..24)? != TAIL {
        return None;
    }
    let n = m.u32_at(8)?.checked_sub(0xeb00_4a00)?;
    (n <= 0x11).then_some(n)
}

/// One interface of the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Iface {
    pub index: u32,
    pub if_type: u32,
    pub alias: String,
    pub description: String,
    pub phys: Vec<u8>,
    pub mtu: u32,
    pub speed: u64,
    pub v4: Vec<([u8; 4], u8)>,
    pub v6: Vec<([u8; 16], u8)>,
    /// (prefix, prefix length, next hop).
    pub routes4: Vec<([u8; 4], u8, [u8; 4])>,
    pub routes6: Vec<([u8; 16], u8, [u8; 16])>,
}

impl Iface {
    pub fn luid(&self) -> u64 {
        (u64::from(self.index & 0xff_ffff) << 24) | (u64::from(self.if_type & 0xffff) << 48)
    }

    fn loopback(&self) -> bool {
        self.if_type == MIB_IF_TYPE_LOOPBACK
    }

    /// Wine's interface GUID: Data1 = index, Data4[2..8] = "NetDev".
    fn guid(&self) -> [u8; 16] {
        let mut g = [0u8; 16];
        g[0..4].copy_from_slice(&self.index.to_le_bytes());
        g[10..16].copy_from_slice(b"NetDev");
        g
    }
}

/// The network an environment sees.
#[derive(Debug, Clone)]
pub struct NetView {
    pub ifaces: Vec<Iface>,
    /// FILETIME of boot (address creation time).
    pub boot_time: u64,
    /// The environment's own TCP sockets (the wineserver's `get_tcp_connections`, which
    /// walks the sockets it holds: loopback namespace sockets and an egress
    /// environment's proxied connections). None: no rows (tests, unpinned engines).
    pub tcp: Option<TcpSource>,
    /// The environment's own UDP sockets (the wineserver's `get_udp_endpoints`). None: no
    /// rows (tests, unpinned engines).
    pub udp: Option<UdpSource>,
}

/// `union udp_endpoint` records (32 bytes each, Wine's server_protocol.h).
pub type UdpSource = fn() -> Vec<[u8; UDP_ENDPOINT_SIZE]>;
/// sizeof(union udp_endpoint).
pub const UDP_ENDPOINT_SIZE: usize = 32;

/// `union tcp_connection` records (60 bytes each, Wine's server_protocol.h) for a MIB TCP
/// state filter (0 = all).
pub type TcpSource = fn(u32) -> Vec<[u8; TCP_CONN_SIZE]>;
/// sizeof(union tcp_connection).
pub const TCP_CONN_SIZE: usize = 60;
const MIB_TCP_STATE_LISTEN: u32 = 2;
const MIB_TCP_STATE_ESTAB: u32 = 5;
const AF_INET: u16 = 2;
const AF_INET6: u16 = 23;

/// A SOCKADDR_INET (28 bytes) from one side of a `tcp_connection`: IPv4 address and port at
/// `a`/`a + 4`, or the IPv6 address, scope id and port at `a`/`a + 16`/`a + 20`. Address
/// and port bytes are copied as stored (network order).
fn sockaddr_inet(c: &[u8; TCP_CONN_SIZE], v6: bool, a: usize) -> [u8; 28] {
    let mut o = [0u8; 28];
    if v6 {
        o[0..2].copy_from_slice(&AF_INET6.to_le_bytes());
        o[2..4].copy_from_slice(&c[a + 20..a + 22]);
        o[8..24].copy_from_slice(&c[a..a + 16]);
        o[24..28].copy_from_slice(&c[a + 16..a + 20]);
    } else {
        o[0..2].copy_from_slice(&AF_INET.to_le_bytes());
        o[2..4].copy_from_slice(&c[a + 4..a + 6]);
        o[4..8].copy_from_slice(&c[a..a + 4]);
    }
    o
}

/// Whether the network view shows the virtual adapter: on unless `VMMATE_VIRTUAL_ADAPTER=0`,
/// and only with the loopback namespace (`VMMATE_NETNS=1`, which makes its addresses local).
pub fn virtual_adapter_wanted(switch: Option<&str>, netns: Option<&str>) -> bool {
    switch != Some("0") && netns == Some("1")
}

/// The virtual adapter's IPv4 address (vmmate-ntmem netns.rs `VIRTUAL_V4` holds the same:
/// the namespace treats it as local).
pub const VIRTUAL_V4: [u8; 4] = [192, 0, 2, 2];
/// Its gateway: in the routing table only; nothing answers there.
pub const VIRTUAL_GATEWAY: [u8; 4] = [192, 0, 2, 1];
/// Its link-local IPv6 address (netns.rs `VIRTUAL_V6`), EUI-64 of [`VIRTUAL_MAC`].
pub const VIRTUAL_V6: [u8; 16] = [
    0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0x00, 0x76, 0x6d, 0xff, 0xfe, 0x6d, 0x00, 0x02,
];
/// A locally administered MAC.
pub const VIRTUAL_MAC: [u8; 6] = [0x02, 0x76, 0x6d, 0x6d, 0x00, 0x02];
const MIB_IF_TYPE_ETHERNET: u32 = 6;

impl NetView {
    /// Add the virtual adapter: a
    /// non-loopback "Ethernet" interface the way an offline-but-configured PC shows one,
    /// 192.0.2.2/24 (TEST-NET-1, never routed) with a default route via 192.0.2.1 and a
    /// link-local IPv6 address. Apps and installers that want a visible network see one; the
    /// loopback namespace treats its own addresses as local and every other address
    /// (the gateway included) as unreachable, so no traffic leaves the environment.
    pub fn with_virtual_adapter(mut self) -> NetView {
        let mut fe80 = [0u8; 16];
        fe80[0] = 0xfe;
        fe80[1] = 0x80;
        let mut ff00 = [0u8; 16];
        ff00[0] = 0xff;
        self.ifaces.push(Iface {
            index: 2,
            if_type: MIB_IF_TYPE_ETHERNET,
            alias: "Ethernet".into(),
            description: "VMMate Virtual Ethernet Adapter".into(),
            phys: VIRTUAL_MAC.to_vec(),
            mtu: 1500,
            speed: 1_000_000_000,
            v4: vec![(VIRTUAL_V4, 24)],
            v6: vec![(VIRTUAL_V6, 64)],
            routes4: vec![
                ([0, 0, 0, 0], 0, VIRTUAL_GATEWAY),
                ([192, 0, 2, 0], 24, [0; 4]),
                (VIRTUAL_V4, 32, [0; 4]),
                ([192, 0, 2, 255], 32, [0; 4]),
                ([224, 0, 0, 0], 4, [0; 4]),
                ([255, 255, 255, 255], 32, [0; 4]),
            ],
            routes6: vec![
                (fe80, 64, [0; 16]),
                (VIRTUAL_V6, 128, [0; 16]),
                (ff00, 8, [0; 16]),
            ],
        });
        self
    }

    /// The sandbox's network: loopback only (no IP egress is allowed).
    pub fn sandbox(boot_time: u64) -> NetView {
        let mut v6 = [0u8; 16];
        v6[15] = 1;
        let mut ff00 = [0u8; 16];
        ff00[0] = 0xff;
        NetView {
            ifaces: vec![Iface {
                index: 1,
                if_type: MIB_IF_TYPE_LOOPBACK,
                alias: "Loopback Pseudo-Interface 1".into(),
                description: "Software Loopback Interface 1".into(),
                phys: Vec::new(),
                mtu: 16384,
                speed: 1_000_000_000,
                v4: vec![([127, 0, 0, 1], 8)],
                v6: vec![(v6, 128)],
                // Windows' loopback routes: the /8, the host and broadcast /32s, multicast
                // (which the namespace delivers locally) and the limited broadcast.
                routes4: vec![
                    ([127, 0, 0, 0], 8, [0; 4]),
                    ([127, 0, 0, 1], 32, [0; 4]),
                    ([127, 255, 255, 255], 32, [0; 4]),
                    ([224, 0, 0, 0], 4, [0; 4]),
                    ([255, 255, 255, 255], 32, [0; 4]),
                ],
                routes6: vec![(v6, 128, [0; 16]), (ff00, 8, [0; 16])],
            }],
            boot_time,
            tcp: None,
            udp: None,
        }
    }
}

/// A table: (module, id) -> sizes of key / rw / dynamic / static and what it supports.
struct Table {
    module: u32,
    id: u32,
    sizes: [usize; 4],
    enumerate: bool,
    get_all: bool,
    get_param: bool,
    /// Bytes of the key that identify a record (the rest is padding).
    key_cmp: usize,
}

const fn t(
    module: u32,
    id: u32,
    sizes: [usize; 4],
    ops: (bool, bool, bool),
    key_cmp: usize,
) -> Table {
    Table {
        module,
        id,
        sizes,
        enumerate: ops.0,
        get_all: ops.1,
        get_param: ops.2,
        key_cmp,
    }
}

const E: (bool, bool, bool) = (true, false, false);
const G: (bool, bool, bool) = (false, true, false);
const EG: (bool, bool, bool) = (true, true, false);

/// Wine's nsiproxy tables (ndis.c, ip.c, tcp.c, udp.c module tables).
const TABLES: &[Table] = &[
    t(NDIS, 0, [8, 1092, 216, 600], (true, true, true), 8), // ifinfo
    t(NDIS, 2, [4, 0, 0, 8], (false, false, true), 4),      // index -> luid
    t(IPV4, 2, [4, 16, 16, 0], G, 4),                       // compartment
    t(IPV4, 3, [0, 0, 2064, 0], G, 0),                      // icmp stats
    t(IPV4, 6, [0, 0, 216, 4], G, 0),                       // ip stats
    t(IPV4, 7, [8, 240, 88, 32], EG, 8),                    // ip interface
    t(IPV4, 10, [16, 28, 8, 8], EG, 12),                    // unicast
    t(IPV4, 11, [24, 32, 16, 0], E, 24),                    // neighbour
    t(IPV4, 16, [48, 32, 20, 8], E, 48),                    // forward
    t(IPV6, 2, [4, 16, 16, 0], G, 4),
    t(IPV6, 3, [0, 0, 2064, 0], G, 0),
    t(IPV6, 6, [0, 0, 216, 4], G, 0),
    t(IPV6, 7, [8, 240, 88, 32], EG, 8),
    t(IPV6, 10, [24, 28, 8, 8], EG, 24),
    t(IPV6, 11, [32, 32, 16, 0], E, 32),
    t(IPV6, 16, [72, 32, 32, 8], E, 72),
    t(TCP, 0, [2, 0, 104, 20], G, 0),  // stats
    t(TCP, 3, [56, 0, 24, 32], E, 56), // all connections
    t(TCP, 4, [56, 0, 24, 32], E, 56), // established
    t(TCP, 5, [56, 0, 24, 32], E, 56), // listening
    t(UDP, 0, [2, 0, 48, 0], G, 0),    // stats
    t(UDP, 1, [28, 0, 0, 32], E, 28),  // endpoints
];

fn table(module: u32, id: u32) -> Option<&'static Table> {
    TABLES.iter().find(|t| t.module == module && t.id == id)
}

/// One record: key, rw, dynamic, static.
type Record = [Vec<u8>; 4];

fn rec(t: &Table) -> Record {
    t.sizes.map(|n| vec![0u8; n])
}

fn counted_string(o: &mut Put, off: usize, s: &str) {
    let u: Vec<u16> = s.encode_utf16().take(IF_MAX_STRING_SIZE).collect();
    o.u16(off, (u.len() * 2) as u16);
    o.utf16(off + 2, &u);
}

fn phys_address(o: &mut Put, off: usize, b: &[u8]) {
    let b = &b[..b.len().min(32)];
    o.u16(off, b.len() as u16);
    o.bytes(off + 2, b);
}

impl NetView {
    /// Every record of a table, built from the view.
    fn records(&self, t: &Table) -> Vec<Record> {
        let mut out = Vec::new();
        match (t.module, t.id) {
            (NDIS, 0) => {
                for i in &self.ifaces {
                    let mut r = rec(t);
                    Put(&mut r[0]).u64(0, i.luid());
                    let mut o = Put(&mut r[1]);
                    o.u32(16, 1); // admin status up
                    counted_string(&mut o, 20, &i.alias);
                    phys_address(&mut o, 536, &i.phys);
                    let mut o = Put(&mut r[2]);
                    o.u32(0, 1); // IfOperStatusUp
                    o.u32(8, 1); // MediaConnectStateConnected
                    o.u32(16, i.mtu);
                    o.u64(24, i.speed);
                    o.u64(32, i.speed);
                    let mut o = Put(&mut r[3]);
                    o.u32(0, i.index);
                    counted_string(&mut o, 4, &i.description);
                    o.u32(520, i.if_type);
                    o.u32(524, if i.loopback() { 1 } else { 2 }); // NET_IF_ACCESS_*
                    o.u32(532, 1); // NET_IF_CONNECTION_DEDICATED
                    o.bytes(536, &i.guid());
                    o.u16(552, u16::from(!i.loopback()));
                    phys_address(&mut o, 554, &i.phys);
                    o.u32(588, u32::from(!i.loopback())); // flags.hw
                    out.push(r);
                }
            }
            (NDIS, 2) => {
                for i in &self.ifaces {
                    let mut r = rec(t);
                    Put(&mut r[0]).u32(0, i.index);
                    Put(&mut r[3]).u64(0, i.luid());
                    out.push(r);
                }
            }
            (IPV4 | IPV6, 2) => {
                let v4 = t.module == IPV4;
                let mut r = rec(t);
                Put(&mut r[0]).u32(0, 1);
                let mut o = Put(&mut r[1]);
                o.u32(0, 1); // not forwarding (iphlpapi: Forwarding = this + 1 = MIB_IP_NOT_FORWARDING)
                o.u32(8, 64); // default TTL / hop limit
                let mut o = Put(&mut r[2]);
                o.u32(0, self.ifaces.len() as u32);
                let (routes, addrs): (usize, usize) = if v4 {
                    (
                        self.ifaces.iter().map(|i| i.routes4.len()).sum(),
                        self.ifaces.iter().map(|i| i.v4.len()).sum(),
                    )
                } else {
                    (
                        self.ifaces.iter().map(|i| i.routes6.len()).sum(),
                        self.ifaces.iter().map(|i| i.v6.len()).sum(),
                    )
                };
                o.u32(4, routes as u32);
                o.u32(12, addrs as u32);
                out.push(r);
            }
            (IPV4 | IPV6, 3) => out.push(rec(t)),
            (IPV4 | IPV6, 6) => {
                let mut r = rec(t);
                Put(&mut r[3]).u32(0, 60); // reassembly timeout
                out.push(r);
            }
            (IPV4 | IPV6, 7) => {
                let v6 = t.module == IPV6;
                for i in &self.ifaces {
                    if (v6 && i.v6.is_empty()) || (!v6 && i.v4.is_empty()) {
                        continue;
                    }
                    let mut r = rec(t);
                    Put(&mut r[0]).u64(0, i.luid());
                    let mut o = Put(&mut r[1]);
                    o.u32(36, 1000); // retransmit time
                    o.u32(40, 600_000); // path MTU discovery timeout
                    o.u32(
                        44,
                        if i.loopback() {
                            0
                        } else if v6 {
                            1
                        } else {
                            3
                        },
                    ); // DAD transmits
                    o.u32(48, if v6 { 1 } else { 2 }); // LinkLocalAlwaysOn / LinkLocalDelayed
                    o.u32(52, if v6 { 0 } else { 6500 });
                    o.u32(120, i.mtu);
                    o.u32(124, 64); // site prefix length
                    let mut o = Put(&mut r[2]);
                    o.u32(0, i.index);
                    o.u32(16, 1); // connected
                    out.push(r);
                }
            }
            (IPV4, 10) | (IPV6, 10) => {
                for i in &self.ifaces {
                    let addrs: Vec<(Vec<u8>, u8)> = if t.module == IPV4 {
                        i.v4.iter().map(|(a, p)| (a.to_vec(), *p)).collect()
                    } else {
                        i.v6.iter().map(|(a, p)| (a.to_vec(), *p)).collect()
                    };
                    for (addr, prefix) in addrs {
                        let mut r = rec(t);
                        let mut o = Put(&mut r[0]);
                        o.u64(0, i.luid());
                        o.bytes(8, &addr);
                        let mut o = Put(&mut r[1]);
                        o.u32(0, u32::MAX); // preferred lifetime: infinite
                        o.u32(4, u32::MAX); // valid lifetime: infinite
                        let origin = if i.loopback() { 2 } else { 1 }; // WellKnown / Manual
                        o.u32(8, origin);
                        o.u32(12, origin);
                        o.u32(16, u32::from(prefix));
                        Put(&mut r[2]).u32(4, 4); // IpDadStatePreferred
                        // scope id: a link-local address's is its interface index
                        if addr.len() == 16 && addr[0] == 0xfe && addr[1] & 0xc0 == 0x80 {
                            Put(&mut r[2]).u32(0, i.index);
                        }
                        Put(&mut r[3]).u64(0, self.boot_time);
                        out.push(r);
                    }
                }
            }
            (IPV4, 16) => {
                for i in &self.ifaces {
                    for (prefix, len, hop) in &i.routes4 {
                        let mut r = rec(t);
                        let mut o = Put(&mut r[0]);
                        o.bytes(4, prefix);
                        o.u8(8, *len);
                        o.u64(24, i.luid());
                        o.u64(32, i.luid());
                        o.bytes(40, hop);
                        route_rw(&mut r[1], i, hop.iter().any(|&b| b != 0));
                        Put(&mut r[3]).u32(4, i.index);
                        out.push(r);
                    }
                }
            }
            (IPV6, 16) => {
                for i in &self.ifaces {
                    for (prefix, len, hop) in &i.routes6 {
                        let mut r = rec(t);
                        let mut o = Put(&mut r[0]);
                        o.bytes(4, prefix);
                        o.u8(20, *len);
                        o.u64(40, i.luid());
                        o.u64(48, i.luid());
                        o.bytes(56, hop);
                        route_rw(&mut r[1], i, hop.iter().any(|&b| b != 0));
                        Put(&mut r[3]).u32(4, i.index);
                        out.push(r);
                    }
                }
            }
            (TCP, 0) => {
                let mut r = rec(t);
                let mut o = Put(&mut r[3]);
                o.u32(0, 4); // MIB_TCP_RTO_VANJ
                o.u32(4, 200);
                o.u32(8, 120_000);
                o.u32(12, u32::MAX); // no connection limit
                out.push(r);
            }
            (UDP, 0) => {
                // dwNumAddrs: the endpoints the UDP table lists.
                let mut r = rec(t);
                let n = self.udp.map(|f| f().len()).unwrap_or(0);
                Put(&mut r[2]).u32(24, n as u32);
                out.push(r);
            }
            // TCP connections: the environment's own sockets, as the wineserver holds them
            // (Steam's WebUI transport checks the owning pid of its loopback peer).
            (TCP, 3..=5) => {
                let filter = match t.id {
                    4 => MIB_TCP_STATE_ESTAB,
                    5 => MIB_TCP_STATE_LISTEN,
                    _ => 0,
                };
                for c in self.tcp.map(|f| f(filter)).unwrap_or_default() {
                    let family = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                    let v6 = family == AF_INET6 as u32;
                    if !v6 && family != AF_INET as u32 {
                        continue;
                    }
                    let mut r = rec(t);
                    let (local, remote) = if v6 { (12, 36) } else { (12, 20) };
                    r[0][0..28].copy_from_slice(&sockaddr_inet(&c, v6, local));
                    r[0][28..56].copy_from_slice(&sockaddr_inet(&c, v6, remote));
                    r[2][0..4].copy_from_slice(&c[8..12]); // state
                    r[3][12..16].copy_from_slice(&c[4..8]); // owning pid
                    out.push(r);
                }
            }
            // UDP endpoints: the environment's own sockets, as the wineserver holds them.
            (UDP, 1) => {
                for e in self.udp.map(|f| f()).unwrap_or_default() {
                    let family = u32::from_le_bytes([e[0], e[1], e[2], e[3]]);
                    let mut r = rec(t);
                    let mut k = Put(&mut r[0]);
                    if family == u32::from(AF_INET) {
                        k.u16(0, AF_INET);
                        k.bytes(2, &e[12..14]); // port (network order, low half of a u32)
                        k.bytes(4, &e[8..12]);
                    } else if family == u32::from(AF_INET6) {
                        k.u16(0, AF_INET6);
                        k.bytes(2, &e[28..30]);
                        k.bytes(8, &e[8..24]);
                        // Scope id: only link-local addresses have one (Wine looks it up in
                        // the address table): the one the server reports, else 0.
                        if e[8] == 0xfe && e[9] & 0xc0 == 0x80 {
                            k.bytes(24, &e[24..28]);
                        }
                    } else {
                        continue;
                    }
                    r[3][0..4].copy_from_slice(&e[4..8]); // owning pid
                    out.push(r);
                }
            }
            // Neighbours: none to show.
            _ => {}
        }
        out
    }
}

fn route_rw(rw: &mut [u8], i: &Iface, gateway: bool) {
    let mut o = Put(rw);
    o.u32(4, u32::MAX); // valid lifetime
    o.u32(8, u32::MAX); // preferred lifetime
    o.u32(12, 256); // metric
    // a route through a gateway is configured (MIB_IPPROTO_NETMGMT), on-link ones are local
    o.u32(16, if gateway { 3 } else { 2 });
    o.u8(20, u8::from(i.loopback()));
    o.u8(21, 1); // autoconf
    o.u8(23, 1); // immortal
}

/// The request header shared by the three table IOCTLs: module, table.
fn lookup(input: &[u8], table_off: usize) -> Option<&'static Table> {
    table(module(input.get(0..24)?)?, input.u32_at(table_off)?)
}

pub struct Nsi {
    pub view: NetView,
}

impl Nsi {
    pub fn new(view: NetView) -> Nsi {
        Nsi { view }
    }

    /// An IOCTL on `\Device\Nsi`. CHANGE_NOTIFICATION is answered by the caller (it stays
    /// pending); here it is only validated.
    pub fn ioctl(&self, code: u32, mut b: IoctlBuf) -> Outcome {
        let (status, info) = match code {
            IOCTL_NSIPROXY_WINE_ENUMERATE_ALL => self.enumerate_all(b.input, &mut b.out),
            IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS => self.get_all(b.input, &mut b.out),
            IOCTL_NSIPROXY_WINE_GET_PARAMETER => self.get_parameter(b.input, &mut b.out),
            // Pends and completes later: DevHost routes it to `icmp_echo`.
            IOCTL_NSIPROXY_WINE_ICMP_ECHO => (STATUS_NOT_SUPPORTED, 0),
            _ => {
                crate::log::gap_once("nsi", &format!("ioctl {code:#x}"));
                (STATUS_NOT_SUPPORTED, 0)
            }
        };
        b.finish(status, info)
    }

    /// An ICMP_ECHO request (icmp.rs) with an output buffer of `out_len` bytes.
    pub fn icmp_echo(&self, input: &[u8], out_len: usize) -> crate::icmp::Echo {
        crate::icmp::echo(&self.view, input, out_len)
    }

    /// Whether a CHANGE_NOTIFICATION request is well formed (nsi.dll sends 48 bytes).
    pub fn notification_ok(input: &[u8]) -> bool {
        input.len() >= 28
    }

    fn enumerate_all(&self, input: &[u8], out: &mut [u8]) -> (u32, u32) {
        if input.len() != 56 {
            return (STATUS_INVALID_PARAMETER, 0);
        }
        let sizes: Vec<u32> = (0..4).filter_map(|i| input.u32_at(36 + 4 * i)).collect();
        let Some(count) = input.u32_at(52) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        let per: u64 = sizes.iter().map(|&s| u64::from(s)).sum();
        if (out.len() as u64) < per.saturating_mul(u64::from(count)).saturating_add(4) {
            return (STATUS_INVALID_PARAMETER, 0);
        }
        let Some(t) = lookup(input, 32).filter(|t| t.enumerate) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        for (i, &s) in sizes.iter().enumerate() {
            if s != 0 && s as usize != t.sizes[i] {
                return (STATUS_INVALID_PARAMETER, 0);
            }
        }
        let want = sizes.iter().any(|&s| s != 0);
        let recs = self.view.records(t);
        let n = recs.len() as u32;
        let mut o = Put(out);
        // Arrays follow the count, each `count` (as asked) records long.
        let mut base = 4usize;
        for (part, &s) in sizes.iter().enumerate() {
            let s = s as usize;
            if s != 0 {
                for (k, r) in recs.iter().take(count as usize).enumerate() {
                    o.bytes(base + k * s, &r[part]);
                }
            }
            base += s * count as usize;
        }
        let len = o.0.len() as u32;
        if !want || n <= count {
            o.u32(0, n);
            (STATUS_SUCCESS, len)
        } else {
            o.u32(0, count);
            (STATUS_BUFFER_OVERFLOW, len)
        }
    }

    /// The record whose key matches `key` (tables without a key have one record).
    fn find(&self, t: &Table, key: &[u8]) -> Option<Record> {
        let recs = self.view.records(t);
        if t.key_cmp == 0 {
            return recs.into_iter().next();
        }
        recs.into_iter()
            .find(|r| r[0].get(..t.key_cmp) == key.get(..t.key_cmp))
    }

    fn get_all(&self, input: &[u8], out: &mut [u8]) -> (u32, u32) {
        let Some(key_size) = input.u32_at(32) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        let Some(key) = input.get(48..).and_then(|k| k.get(..key_size as usize)) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        let sizes: Vec<u32> = (0..3).filter_map(|i| input.u32_at(36 + 4 * i)).collect();
        if sizes.len() != 3 || (out.len() as u64) < sizes.iter().map(|&s| u64::from(s)).sum::<u64>()
        {
            return (STATUS_INVALID_PARAMETER, 0);
        }
        let Some(t) = lookup(input, 28).filter(|t| t.get_all) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        if key_size as usize != t.sizes[0] {
            return (STATUS_INVALID_PARAMETER, 0);
        }
        for (i, &s) in sizes.iter().enumerate() {
            if s != 0 && s as usize != t.sizes[i + 1] {
                return (STATUS_INVALID_PARAMETER, 0);
            }
        }
        if t.module <= IPV6 && t.id == 2 && key.u32_at(0) != Some(1) {
            return (STATUS_NOT_SUPPORTED, 0); // only compartment 1
        }
        let Some(r) = self.find(t, key) else {
            let st = if t.module == NDIS {
                STATUS_OBJECT_NAME_NOT_FOUND
            } else {
                STATUS_NOT_FOUND
            };
            return (st, 0);
        };
        let mut o = Put(out);
        let mut at = 0;
        for (i, &s) in sizes.iter().enumerate() {
            if s != 0 {
                o.bytes(at, &r[i + 1]);
            }
            at += s as usize;
        }
        (STATUS_SUCCESS, o.0.len() as u32)
    }

    fn get_parameter(&self, input: &[u8], out: &mut [u8]) -> (u32, u32) {
        let (Some(key_size), Some(ptype), Some(offset)) =
            (input.u32_at(32), input.u32_at(36), input.u32_at(40))
        else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        let Some(key) = input.get(44..).and_then(|k| k.get(..key_size as usize)) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        let Some(t) = lookup(input, 28).filter(|t| t.get_param) else {
            return (STATUS_INVALID_PARAMETER, 0);
        };
        if ptype > 2 || key_size as usize != t.sizes[0] {
            return (STATUS_INVALID_PARAMETER, 0);
        }
        let part = ptype as usize + 1;
        let (offset, len) = (offset as usize, out.len());
        if offset.saturating_add(len) > t.sizes[part] {
            return (STATUS_INVALID_PARAMETER, 0);
        }
        let Some(r) = self.find(t, key) else {
            return (STATUS_OBJECT_NAME_NOT_FOUND, 0);
        };
        out.copy_from_slice(&r[part][offset..offset + len]);
        (STATUS_SUCCESS, len as u32)
    }
}

/// Measured from Wine's headers (mingw, x86_64): the record sizes the tables use.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::devproto::Outcome;

    fn module_id(n: u32) -> [u8; 24] {
        let mut m = [0u8; 24];
        let mut o = Put(&mut m);
        o.u16(0, 24);
        o.u32(4, 1);
        o.u32(8, 0xeb00_4a00 + n);
        o.bytes(
            12,
            &[
                0x1a, 0x9b, 0xd4, 0x11, 0x91, 0x23, 0x00, 0x50, 0x04, 0x77, 0x59, 0xbc,
            ],
        );
        m
    }

    fn enum_req(m: u32, table: u32, sizes: [u32; 4], count: u32) -> Vec<u8> {
        let mut q = vec![0u8; 56];
        q[..24].copy_from_slice(&module_id(m));
        let mut o = Put(&mut q);
        o.u32(24, 1);
        o.u32(32, table);
        for (i, s) in sizes.iter().enumerate() {
            o.u32(36 + 4 * i, *s);
        }
        o.u32(52, count);
        q
    }

    fn call(n: &Nsi, code: u32, q: &[u8], out: u32) -> (u32, u32, Vec<u8>) {
        let Outcome::Done { status, info, out } =
            n.ioctl(code, IoctlBuf::split(code, q, out).unwrap());
        (status, info, out)
    }

    fn nsi() -> Nsi {
        Nsi::new(NetView::sandbox(0x01dc_0000_0000_0000))
    }

    const IFINFO: [u32; 4] = [8, 1092, 216, 600];

    #[test]
    fn adapter_list_is_loopback_only() {
        let n = nsi();
        // iphlpapi first asks for the count only (all sizes 0).
        let (st, _, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
            &enum_req(NDIS, 0, [0; 4], 0),
            4,
        );
        assert_eq!((st, out.u32_at(0)), (STATUS_SUCCESS, Some(1)));
        // NsiAllocateAndGetTable: 64 slots.
        let per: u32 = IFINFO.iter().sum();
        let (st, info, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
            &enum_req(NDIS, 0, IFINFO, 64),
            4 + per * 64,
        );
        assert_eq!(
            (st, info, out.u32_at(0)),
            (STATUS_SUCCESS, 4 + per * 64, Some(1))
        );
        let luid = out.u64_at(4).unwrap();
        assert_eq!(luid, (1 << 24) | (24 << 48));
        let rw = 4 + 8 * 64;
        let alias_len = out.u16_at(rw + 20).unwrap() as usize;
        let alias: Vec<u16> = out[rw + 22..rw + 22 + alias_len]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert_eq!(
            String::from_utf16(&alias).unwrap(),
            "Loopback Pseudo-Interface 1"
        );
        let st_off = 4 + (8 + 1092 + 216) * 64;
        assert_eq!(out.u32_at(st_off), Some(1)); // if_index
        assert_eq!(out.u32_at(st_off + 520), Some(MIB_IF_TYPE_LOOPBACK));
        assert_eq!(&out[st_off + 546..st_off + 552], b"NetDev");
        // Too small a count: overflow, count unchanged.
        let none = NetView {
            ifaces: vec![n.view.ifaces[0].clone(), {
                let mut i = n.view.ifaces[0].clone();
                i.index = 2;
                i
            }],
            boot_time: 0,
            tcp: None,
            udp: None,
        };
        let two = Nsi::new(none);
        let (st, _, out) = call(
            &two,
            IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
            &enum_req(NDIS, 0, [8, 0, 0, 0], 1),
            12,
        );
        assert_eq!((st, out.u32_at(0)), (STATUS_BUFFER_OVERFLOW, Some(1)));
    }

    #[test]
    fn enumerate_rejects_bad_requests() {
        let n = nsi();
        for (q, out) in [
            (enum_req(NDIS, 0, [8, 1, 0, 0], 1), 64), // wrong rw size
            (enum_req(NDIS, 0, IFINFO, 64), 100),     // output too small
            (enum_req(NDIS, 9, [8, 0, 0, 0], 1), 64), // no such table
            (enum_req(0x20, 0, [8, 0, 0, 0], 1), 64), // no such module
            (enum_req(NDIS, 2, [4, 0, 0, 8], 1), 64), // index table: no enumerate
            (enum_req(NDIS, 0, [8, 0, 0, 0], u32::MAX), 64), // huge count
            (enum_req(NDIS, 0, [u32::MAX; 4], u32::MAX), 64), // overflowing sizes
            (enum_req(NDIS, 0, [8, 0, 0, 0], 1)[..55].to_vec(), 64),
        ] {
            assert_eq!(
                call(&n, IOCTL_NSIPROXY_WINE_ENUMERATE_ALL, &q, out).0,
                STATUS_INVALID_PARAMETER
            );
        }
    }

    #[test]
    fn addresses_and_routes() {
        let n = nsi();
        let (st, _, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
            &enum_req(IPV4, 10, [16, 28, 8, 8], 4),
            4 + 60 * 4,
        );
        assert_eq!((st, out.u32_at(0)), (STATUS_SUCCESS, Some(1)));
        assert_eq!(&out[4 + 8..4 + 12], &[127, 0, 0, 1]);
        assert_eq!(out.u32_at(4 + 64 + 16), Some(8)); // on-link prefix
        let (_, _, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
            &enum_req(IPV6, 10, [24, 0, 0, 0], 2),
            52,
        );
        assert_eq!(out.u32_at(0), Some(1));
        assert_eq!(out[4 + 8 + 15], 1);
        let (_, _, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
            &enum_req(IPV4, 16, [48, 32, 20, 8], 1),
            4 + 108,
        );
        assert_eq!((out.u32_at(0), out[4 + 4], out[4 + 8]), (Some(1), 127, 8));
        assert_eq!(out.u32_at(4 + 48 + 32 + 20 + 4), Some(1)); // static if_index
        let (_, _, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
            &enum_req(IPV6, 16, [72, 32, 32, 8], 1),
            4 + 144,
        );
        assert_eq!((out.u32_at(0), out[4 + 20]), (Some(1), 128));
        for (m, tb, k) in [(TCP, 3, 56), (TCP, 5, 56), (UDP, 1, 28), (IPV4, 11, 24)] {
            let (st, _, out) = call(
                &n,
                IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
                &enum_req(m, tb, [k, 0, 0, 0], 8),
                4 + k * 8,
            );
            assert_eq!((st, out.u32_at(0)), (STATUS_SUCCESS, Some(0)));
        }
    }

    fn get_all_req(m: u32, table: u32, key: &[u8], sizes: [u32; 3]) -> Vec<u8> {
        let mut q = vec![0u8; 48];
        q[..24].copy_from_slice(&module_id(m));
        let mut o = Put(&mut q);
        o.u32(28, table);
        o.u32(32, key.len() as u32);
        for (i, s) in sizes.iter().enumerate() {
            o.u32(36 + 4 * i, *s);
        }
        q.extend_from_slice(key);
        q
    }

    #[test]
    fn get_all_parameters_by_key() {
        let n = nsi();
        let luid = n.view.ifaces[0].luid().to_le_bytes();
        let (st, info, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
            &get_all_req(NDIS, 0, &luid, [1092, 216, 600]),
            1908,
        );
        assert_eq!((st, info), (STATUS_SUCCESS, 1908));
        assert_eq!(out.u32_at(1092 + 16), Some(16384)); // mtu
        assert_eq!(out.u32_at(1092 + 216), Some(1));
        let other = 99u64.to_le_bytes();
        assert_eq!(
            call(
                &n,
                IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
                &get_all_req(NDIS, 0, &other, [0, 216, 0]),
                216
            )
            .0,
            STATUS_OBJECT_NAME_NOT_FOUND
        );
        // Compartment 1 counts; others are not supported.
        let (st, _, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
            &get_all_req(IPV4, 2, &1u32.to_le_bytes(), [16, 16, 0]),
            32,
        );
        assert_eq!(
            (st, out.u32_at(16), out.u32_at(20), out.u32_at(28)),
            (STATUS_SUCCESS, Some(1), Some(5), Some(1)) // Windows' five loopback routes
        );
        assert_eq!(
            call(
                &n,
                IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
                &get_all_req(IPV4, 2, &2u32.to_le_bytes(), [16, 0, 0]),
                16
            )
            .0,
            STATUS_NOT_SUPPORTED
        );
        // Unicast by (luid, address), padding ignored.
        let mut k = [0u8; 16];
        k[..8].copy_from_slice(&luid);
        k[8..12].copy_from_slice(&[127, 0, 0, 1]);
        k[12] = 0xee;
        let (st, _, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
            &get_all_req(IPV4, 10, &k, [28, 8, 8]),
            44,
        );
        assert_eq!((st, out.u32_at(16)), (STATUS_SUCCESS, Some(8)));
        k[11] = 2;
        assert_eq!(
            call(
                &n,
                IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
                &get_all_req(IPV4, 10, &k, [28, 0, 0]),
                28
            )
            .0,
            STATUS_NOT_FOUND
        );
        // Keyless statistics; wrong key size; truncated key; short output.
        assert_eq!(
            call(
                &n,
                IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
                &get_all_req(IPV4, 6, &[], [0, 216, 4]),
                220
            )
            .0,
            STATUS_SUCCESS
        );
        assert_eq!(
            call(
                &n,
                IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
                &get_all_req(TCP, 0, &[2, 0], [0, 104, 20]),
                124
            )
            .0,
            STATUS_SUCCESS
        );
        assert_eq!(
            call(
                &n,
                IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
                &get_all_req(NDIS, 0, &[1; 4], [0, 216, 0]),
                216
            )
            .0,
            STATUS_INVALID_PARAMETER
        );
        let mut q = get_all_req(NDIS, 0, &luid, [0, 216, 0]);
        q.truncate(50);
        assert_eq!(
            call(&n, IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS, &q, 216).0,
            STATUS_INVALID_PARAMETER
        );
        assert_eq!(
            call(
                &n,
                IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
                &get_all_req(NDIS, 0, &luid, [0, 216, 0]),
                100
            )
            .0,
            STATUS_INVALID_PARAMETER
        );
        let mut q = get_all_req(NDIS, 0, &luid, [0, 216, 0]);
        Put(&mut q).u32(32, u32::MAX);
        assert_eq!(
            call(&n, IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS, &q, 216).0,
            STATUS_INVALID_PARAMETER
        );
    }

    /// i686 (wine32): `48 + key_size as usize` wrapped on a 32-bit usize and panicked in debug
    /// builds (WT1). Every key size near u32::MAX is refused on both request kinds.
    #[test]
    fn huge_key_sizes_refused() {
        let n = nsi();
        let luid = n.view.ifaces[0].luid().to_le_bytes();
        for k in [u32::MAX, u32::MAX - 43, u32::MAX - 47, u32::MAX - 48] {
            let mut q = get_all_req(NDIS, 0, &luid, [0, 216, 0]);
            Put(&mut q).u32(32, k);
            assert_eq!(
                call(&n, IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS, &q, 216).0,
                STATUS_INVALID_PARAMETER,
                "get_all key_size {k:#x}"
            );
            let mut q = get_param_req(NDIS, 0, &luid, 1, 0);
            Put(&mut q).u32(32, k);
            assert_eq!(
                call(&n, IOCTL_NSIPROXY_WINE_GET_PARAMETER, &q, 4).0,
                STATUS_INVALID_PARAMETER,
                "get_parameter key_size {k:#x}"
            );
        }
    }

    fn get_param_req(m: u32, table: u32, key: &[u8], ptype: u32, offset: u32) -> Vec<u8> {
        let mut q = vec![0u8; 44];
        q[..24].copy_from_slice(&module_id(m));
        let mut o = Put(&mut q);
        o.u32(28, table);
        o.u32(32, key.len() as u32);
        o.u32(36, ptype);
        o.u32(40, offset);
        q.extend_from_slice(key);
        q
    }

    #[test]
    fn get_parameter_slices() {
        let n = nsi();
        // ConvertInterfaceIndexToLuid.
        let (st, _, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_GET_PARAMETER,
            &get_param_req(NDIS, 2, &1u32.to_le_bytes(), 2, 0),
            8,
        );
        assert_eq!(
            (st, out.u64_at(0)),
            (STATUS_SUCCESS, Some(n.view.ifaces[0].luid()))
        );
        assert_eq!(
            call(
                &n,
                IOCTL_NSIPROXY_WINE_GET_PARAMETER,
                &get_param_req(NDIS, 2, &7u32.to_le_bytes(), 2, 0),
                8
            )
            .0,
            STATUS_OBJECT_NAME_NOT_FOUND
        );
        // ConvertInterfaceLuidToIndex (static if_index) and the GUID.
        let luid = n.view.ifaces[0].luid().to_le_bytes();
        let (_, _, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_GET_PARAMETER,
            &get_param_req(NDIS, 0, &luid, 2, 0),
            4,
        );
        assert_eq!(out.u32_at(0), Some(1));
        let (_, _, out) = call(
            &n,
            IOCTL_NSIPROXY_WINE_GET_PARAMETER,
            &get_param_req(NDIS, 0, &luid, 2, 536),
            16,
        );
        assert_eq!(&out[10..], b"NetDev");
        // Out of the record, bad type, unsupported table.
        for (q, o) in [
            (get_param_req(NDIS, 0, &luid, 2, 590), 16),
            (get_param_req(NDIS, 0, &luid, 3, 0), 4),
            (get_param_req(NDIS, 0, &luid, 2, u32::MAX), 4),
            (get_param_req(IPV4, 10, &[0; 16], 0, 0), 4),
        ] {
            assert_eq!(
                call(&n, IOCTL_NSIPROXY_WINE_GET_PARAMETER, &q, o).0,
                STATUS_INVALID_PARAMETER
            );
        }
    }

    #[test]
    fn hostile_inputs_never_panic() {
        let n = nsi();
        let mut seed = 0x1234_5678u32;
        for len in 0..200usize {
            let mut q = vec![0u8; len];
            for b in q.iter_mut() {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                *b = (seed >> 16) as u8;
            }
            if len >= 24 {
                q[..24].copy_from_slice(&module_id(NDIS));
            }
            for code in [
                IOCTL_NSIPROXY_WINE_ENUMERATE_ALL,
                IOCTL_NSIPROXY_WINE_GET_ALL_PARAMETERS,
                IOCTL_NSIPROXY_WINE_GET_PARAMETER,
                IOCTL_NSIPROXY_WINE_ICMP_ECHO,
            ] {
                for out in [0, 4, 64, 4096] {
                    let _ = call(&n, code, &q, out);
                }
            }
        }
    }
    /// The virtual adapter: a second, Ethernet interface with its address, a default route
    /// via the gateway and a link-local IPv6 address; off without the namespace or with
    /// VMMATE_VIRTUAL_ADAPTER=0.
    #[test]
    fn virtual_adapter_view() {
        assert!(virtual_adapter_wanted(None, Some("1")));
        assert!(virtual_adapter_wanted(Some("1"), Some("1")));
        assert!(!virtual_adapter_wanted(Some("0"), Some("1")));
        assert!(!virtual_adapter_wanted(None, Some("0")));
        assert!(!virtual_adapter_wanted(None, None));
        let v = NetView::sandbox(0).with_virtual_adapter();
        assert_eq!(v.ifaces.len(), 2);
        let ifs = v.records(table(NDIS, 0).unwrap());
        assert_eq!(ifs.len(), 2);
        assert_eq!(ifs[1][3].u32_at(520), Some(MIB_IF_TYPE_ETHERNET));
        let u6 = v.records(table(IPV6, 10).unwrap());
        let ll = u6.iter().find(|r| r[0][8..24] == VIRTUAL_V6).unwrap();
        assert_eq!(ll[2].u32_at(0), Some(2)); // link-local scope id = interface index
        let uni = v.records(table(IPV4, 10).unwrap());
        assert!(uni.iter().any(|r| r[0][8..12] == VIRTUAL_V4));
        let routes = v.records(table(IPV4, 16).unwrap());
        // the default route: prefix 0/0 with the gateway as next hop, on interface 2
        assert!(routes.iter().any(|r| r[0][4..8] == [0; 4]
            && r[0][8] == 0
            && r[0][40..44] == VIRTUAL_GATEWAY
            && r[3].u32_at(4) == Some(2)));
        let r6 = v.records(table(IPV6, 16).unwrap());
        assert!(
            r6.iter()
                .any(|r| r[0][4] == 0xfe && r[0][5] == 0x80 && r[0][20] == 64)
        );
        // an echo to the adapter's own address answers; the gateway does not
        let mut q = vec![0u8; 84];
        q[0..2].copy_from_slice(&2u16.to_le_bytes());
        q[28..30].copy_from_slice(&2u16.to_le_bytes());
        q[32..36].copy_from_slice(&VIRTUAL_V4);
        q[64] = 64;
        q[76..80].copy_from_slice(&1000u32.to_le_bytes());
        let n = Nsi::new(v);
        let crate::icmp::Echo::Later { after_ms, .. } = n.icmp_echo(&q, 100) else {
            panic!()
        };
        assert_eq!(after_ms, 0);
        q[32..36].copy_from_slice(&VIRTUAL_GATEWAY);
        let crate::icmp::Echo::Later { after_ms, .. } = n.icmp_echo(&q, 100) else {
            panic!()
        };
        assert_eq!(after_ms, 1000);
    }

    /// The UDP endpoint table lists the wineserver's sockets: key = local SOCKADDR_INET,
    /// static = owning pid (iphlpapi's GetExtendedUdpTable UDP_TABLE_OWNER_PID).
    #[test]
    fn udp_table_comes_from_the_server() {
        fn src() -> Vec<[u8; UDP_ENDPOINT_SIZE]> {
            let mut a = [0u8; UDP_ENDPOINT_SIZE];
            a[0..4].copy_from_slice(&2u32.to_le_bytes()); // AF_INET
            a[4..8].copy_from_slice(&0x1234u32.to_le_bytes());
            a[8..12].copy_from_slice(&[127, 0, 0, 1]);
            a[12..14].copy_from_slice(&3702u16.to_be_bytes());
            let mut b = [0u8; UDP_ENDPOINT_SIZE];
            b[0..4].copy_from_slice(&23u32.to_le_bytes()); // AF_INET6
            b[4..8].copy_from_slice(&0x99u32.to_le_bytes());
            b[23] = 1; // ::1
            b[28..30].copy_from_slice(&1900u16.to_be_bytes());
            let mut c = [0u8; UDP_ENDPOINT_SIZE];
            c[0..4].copy_from_slice(&1u32.to_le_bytes()); // not IP: skipped
            vec![a, b, c]
        }
        let mut view = NetView::sandbox(0);
        view.udp = Some(src);
        let n = Nsi::new(view);
        let recs = n.view.records(table(UDP, 1).unwrap());
        assert_eq!(recs.len(), 2);
        assert_eq!(&recs[0][0][0..2], &2u16.to_le_bytes());
        assert_eq!(&recs[0][0][2..4], &3702u16.to_be_bytes());
        assert_eq!(&recs[0][0][4..8], &[127, 0, 0, 1]);
        assert_eq!(&recs[0][3][0..4], &0x1234u32.to_le_bytes());
        assert_eq!(&recs[1][0][0..2], &23u16.to_le_bytes());
        assert_eq!(&recs[1][0][2..4], &1900u16.to_be_bytes());
        assert_eq!(recs[1][0][23], 1);
        assert_eq!(&recs[1][3][0..4], &0x99u32.to_le_bytes());
        assert!(
            Nsi::new(NetView::sandbox(0))
                .view
                .records(table(UDP, 1).unwrap())
                .is_empty()
        );
    }

    /// The TCP connection tables list what the wineserver reports, Windows' way.
    #[test]
    fn tcp_tables_come_from_the_server() {
        fn src(filter: u32) -> Vec<[u8; TCP_CONN_SIZE]> {
            let mut c = [0u8; TCP_CONN_SIZE];
            c[0..4].copy_from_slice(&2u32.to_le_bytes()); // AF_INET
            c[4..8].copy_from_slice(&0x1234u32.to_le_bytes()); // owner
            c[8..12].copy_from_slice(&5u32.to_le_bytes()); // ESTAB
            c[12..16].copy_from_slice(&[127, 0, 0, 1]);
            c[16..18].copy_from_slice(&50000u16.to_be_bytes());
            c[20..24].copy_from_slice(&[127, 0, 0, 1]);
            c[24..26].copy_from_slice(&55205u16.to_be_bytes());
            if filter == 2 { vec![] } else { vec![c] }
        }
        let mut view = NetView::sandbox(0);
        view.tcp = Some(src);
        let n = Nsi::new(view);
        let t = table(TCP, 3).unwrap();
        let recs = n.view.records(t);
        assert_eq!(recs.len(), 1);
        let k = &recs[0][0];
        assert_eq!(&k[0..2], &2u16.to_le_bytes());
        assert_eq!(&k[2..4], &50000u16.to_be_bytes());
        assert_eq!(&k[4..8], &[127, 0, 0, 1]);
        assert_eq!(&k[30..32], &55205u16.to_be_bytes());
        assert_eq!(&recs[0][2][0..4], &5u32.to_le_bytes());
        assert_eq!(&recs[0][3][12..16], &0x1234u32.to_le_bytes());
        assert!(n.view.records(table(TCP, 5).unwrap()).is_empty());
        // Without a source (tests, unpinned engines): no rows, as before.
        assert!(Nsi::new(NetView::sandbox(0)).view.records(t).is_empty());
    }
}
