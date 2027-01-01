//! The broker's wire formats (docs/designs/network.md "Protocol"). Everything here parses bytes
//! a guest controls, so it is pure, bounded and never panics; the tests feed it mutated and
//! random input (`fuzz_*`).
//!
//! Requests: one line (at most [`MAX_LINE`] bytes) per Unix stream connection to the broker's
//! socket; `U` also carries one descriptor (SCM_RIGHTS).
//!
//! - `R <name>`: IPv4 addresses for a name (the Steam-era request, engine patch 0039).
//! - `A <name> [<app>]`: IPv4 and IPv6 addresses for a name.
//! - `C <ip> <port> [4|6 [<app>]]`: a TCP connection; the third field is the guest socket's
//!   family (6: a dual-mode IPv6 socket, which gets an IPv6 host socket). The internet broker
//!   refuses the two-field form (patch 0038's, which never says when the socket goes: the
//!   broker could keep no duplicate, so the kill switch could not cut it).
//! - `X <id>`: the guest closed the TCP connection `id` (only its requester may say so).
//! - `L`: look at the policy file now (the controller, after a change; harmless from anyone).
//! - `U 4|6 <port> [<app>]` + a descriptor: a UDP association for the guest socket bound to
//!   namespace port `port`; the descriptor is a datagram socket the guest connected to that
//!   socket's namespace name, on which the broker delivers replies. The reply is
//!   `OK <tag>` (16 hex digits, the association's [`Tag`]) with the channel's descriptor.
//! - `P 4|6 <port> <ip> <peer port>` / `P 4|6 <port> -`: the guest socket's UDP connect (its
//!   no-address sends go to that peer) or disconnect.
//!
//! UDP datagrams between the guest and the broker carry a [`HDR_LEN`]-byte header naming the
//! destination (guest to broker) or the source (broker to guest, with the association's tag).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Longest request line, newline included.
pub const MAX_LINE: usize = 320;
/// Longest app name kept (the Windows image's file name, lowercased).
pub const MAX_APP: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Resolve4(String),
    Resolve {
        name: String,
        app: String,
    },
    Connect {
        ip: IpAddr,
        port: u16,
        v6_socket: bool,
        app: String,
        /// The engine tells the broker when the socket goes (`X`): engine lane patch 0001's
        /// requests name the family; patch 0038's (`C <ipv4> <port>`) do not.
        notifies: bool,
    },
    Closed(u64),
    Reload,
    Udp {
        v6: bool,
        port: u16,
        app: String,
    },
    Peer {
        v6: bool,
        port: u16,
        peer: Option<SocketAddr>,
    },
}

/// An app name as the engine sends it, made safe for logs and matching: ASCII letters, digits
/// and `._+-` only, lowercased, at most [`MAX_APP`] bytes; anything else is `?`.
pub fn app_name(s: &str) -> String {
    let s = s.trim();
    if s.is_empty()
        || s.len() > MAX_APP
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return "?".into();
    }
    s.to_ascii_lowercase()
}

fn family(s: &str) -> Option<bool> {
    match s {
        "4" => Some(false),
        "6" => Some(true),
        _ => None,
    }
}

fn port(s: &str) -> Option<u16> {
    // strict: digits only, no sign, no leading zeros
    if s.is_empty()
        || s.len() > 5
        || !s.bytes().all(|b| b.is_ascii_digit())
        || (s.len() > 1 && s.starts_with('0'))
    {
        return None;
    }
    s.parse().ok()
}

/// Parse one request line (without or with its newline).
pub fn parse(line: &[u8]) -> Option<Request> {
    if line.len() > MAX_LINE {
        return None;
    }
    let line = std::str::from_utf8(line).ok()?;
    let line = line.strip_suffix('\n').unwrap_or(line);
    if line.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let mut it = line.split(' ');
    let verb = it.next()?;
    let f: Vec<&str> = it.collect();
    if f.iter().any(|s| s.is_empty()) {
        return None;
    }
    let app = |i: usize| f.get(i).map(|s| app_name(s)).unwrap_or_else(|| "?".into());
    match (verb, f.len()) {
        ("R", 1) => Some(Request::Resolve4(f[0].to_string())),
        ("A", 1 | 2) => Some(Request::Resolve {
            name: f[0].to_string(),
            app: app(1),
        }),
        ("C", 2..=4) => Some(Request::Connect {
            ip: f[0].parse().ok()?,
            port: port(f[1])?,
            v6_socket: match f.get(2) {
                Some(s) => family(s)?,
                None => false,
            },
            app: app(3),
            notifies: f.len() >= 3,
        }),
        ("L", 0) => Some(Request::Reload),
        ("X", 1) => Some(Request::Closed(f[0].parse().ok()?)),
        ("U", 2 | 3) => Some(Request::Udp {
            v6: family(f[0])?,
            port: port(f[1]).filter(|&p| p != 0)?,
            app: app(2),
        }),
        ("P", 3) if f[2] == "-" => Some(Request::Peer {
            v6: family(f[0])?,
            port: port(f[1]).filter(|&p| p != 0)?,
            peer: None,
        }),
        ("P", 4) => Some(Request::Peer {
            v6: family(f[0])?,
            port: port(f[1]).filter(|&p| p != 0)?,
            peer: Some(SocketAddr::new(f[2].parse().ok()?, port(f[3])?)),
        }),
        _ => None,
    }
}

/// The UDP header's length.
pub const HDR_LEN: usize = 32;
const MAGIC: [u8; 2] = *b"MV";
const VERSION: u8 = 2;

/// An association's tag: 8 random bytes the broker puts in every header it delivers, so the
/// engine's receive accepts a header only from the broker (review finding 11, 2026-10-27:
/// before, any unnamed sender's datagram with a well-formed header was taken as the broker's,
/// and its address as the far address).
pub type Tag = [u8; 8];

/// A UDP header: the far address of a datagram, or `None` for "the association's connected
/// peer" (a send without an address on a connected socket).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpHdr(pub Option<SocketAddr>);

impl UdpHdr {
    /// Layout: "MV", version 2, family (0 = connected peer, 4, 6), port (big-endian),
    /// 2 reserved bytes, 16 address bytes (IPv4 in the first 4), the association's 8-byte tag
    /// (zero from the guest: its channel is its own socketpair).
    pub fn encode(&self, tag: Tag) -> [u8; HDR_LEN] {
        let mut b = [0u8; HDR_LEN];
        b[..2].copy_from_slice(&MAGIC);
        b[2] = VERSION;
        if let Some(a) = self.0 {
            b[4..6].copy_from_slice(&a.port().to_be_bytes());
            match a.ip() {
                IpAddr::V4(v4) => {
                    b[3] = 4;
                    b[8..12].copy_from_slice(&v4.octets());
                }
                IpAddr::V6(v6) => {
                    b[3] = 6;
                    b[8..24].copy_from_slice(&v6.octets());
                }
            }
        }
        b[24..32].copy_from_slice(&tag);
        b
    }

    /// Decode a header (the tag is not checked: the broker reads the guest's own channel).
    pub fn decode(b: &[u8]) -> Option<UdpHdr> {
        if b.len() < HDR_LEN || b[..2] != MAGIC || b[2] != VERSION || b[6..8] != [0, 0] {
            return None;
        }
        let port = u16::from_be_bytes([b[4], b[5]]);
        match b[3] {
            0 if port == 0 && b[8..24].iter().all(|&x| x == 0) => Some(UdpHdr(None)),
            4 if b[12..24].iter().all(|&x| x == 0) => Some(UdpHdr(Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(b[8], b[9], b[10], b[11])),
                port,
            )))),
            6 => {
                let mut o = [0u8; 16];
                o.copy_from_slice(&b[8..24]);
                Some(UdpHdr(Some(SocketAddr::new(
                    IpAddr::V6(Ipv6Addr::from(o)),
                    port,
                ))))
            }
            _ => None,
        }
    }
}

/// The `U` reply's tag in hex (16 digits).
pub fn tag_hex(t: &Tag) -> String {
    t.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------- DNS (the proxy on the virtual adapter's 192.0.2.1:53) ----------

/// A DNS question: name (lowercased, without the final dot), type, class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub id: u16,
    /// The client's flags word (RD is echoed).
    pub flags: u16,
    pub name: String,
    pub qtype: u16,
    pub qclass: u16,
    /// Where the question ends in the query (the answer section starts there).
    pub end: usize,
}

pub const QTYPE_A: u16 = 1;
pub const QTYPE_AAAA: u16 = 28;
pub const QTYPE_ANY: u16 = 255;
pub const RCODE_FORMERR: u16 = 1;
pub const RCODE_SERVFAIL: u16 = 2;
pub const RCODE_NXDOMAIN: u16 = 3;
pub const RCODE_NOTIMP: u16 = 4;
pub const RCODE_REFUSED: u16 = 5;

/// Parse a standard query with exactly one question (no compression in the question, as every
/// resolver sends). Additional records (EDNS OPT) are ignored. None: not a query we answer
/// (the caller replies FORMERR when at least the id is there).
pub fn parse_query(q: &[u8]) -> Option<Question> {
    if q.len() < 12 || q.len() > 4096 {
        return None;
    }
    let id = u16::from_be_bytes([q[0], q[1]]);
    let flags = u16::from_be_bytes([q[2], q[3]]);
    // QR must be 0 (query), opcode 0 (standard query)
    if flags & 0x8000 != 0 || (flags >> 11) & 0xf != 0 {
        return None;
    }
    let qd = u16::from_be_bytes([q[4], q[5]]);
    let an = u16::from_be_bytes([q[6], q[7]]);
    let ns = u16::from_be_bytes([q[8], q[9]]);
    if qd != 1 || an != 0 || ns != 0 {
        return None;
    }
    let mut p = 12;
    let mut name = String::new();
    loop {
        let l = *q.get(p)? as usize;
        p += 1;
        if l == 0 {
            break;
        }
        if l > 63 || name.len() + l + 1 > 254 {
            return None;
        }
        let label = q.get(p..p + l)?;
        if !label
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&String::from_utf8_lossy(label).to_ascii_lowercase());
        p += l;
    }
    let qtype = u16::from_be_bytes([*q.get(p)?, *q.get(p + 1)?]);
    let qclass = u16::from_be_bytes([*q.get(p + 2)?, *q.get(p + 3)?]);
    Some(Question {
        id,
        flags,
        name,
        qtype,
        qclass,
        end: p + 4,
    })
}

/// One answer record: type, TTL and RDATA in wire form (names inside RDATA uncompressed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rr {
    pub rtype: u16,
    pub ttl: u32,
    pub rdata: Vec<u8>,
}

/// A response to `query` (whose question section is copied) with `rcode` and `answers`, each
/// owned by the question's name (a compression pointer to offset 12). Truncated (TC set) to
/// `max` bytes at a record boundary.
pub fn build_response(
    query: &[u8],
    qn: &Question,
    rcode: u16,
    answers: &[Rr],
    max: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(&qn.id.to_be_bytes());
    // QR, opcode 0, AA 0, TC (set below), RD echoed, RA 1, rcode
    let flags = 0x8000 | (qn.flags & 0x0100) | 0x0080 | (rcode & 0xf);
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes()); // ancount, patched below
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&query[12..qn.end.min(query.len())]);
    let mut n = 0u16;
    let mut tc = false;
    for rr in answers {
        let need = 12 + rr.rdata.len();
        if out.len() + need > max || rr.rdata.len() > 0xffff {
            tc = true;
            break;
        }
        out.extend_from_slice(&[0xc0, 0x0c]);
        out.extend_from_slice(&rr.rtype.to_be_bytes());
        out.extend_from_slice(&qn.qclass.to_be_bytes());
        out.extend_from_slice(&rr.ttl.to_be_bytes());
        out.extend_from_slice(&(rr.rdata.len() as u16).to_be_bytes());
        out.extend_from_slice(&rr.rdata);
        n += 1;
    }
    out[6..8].copy_from_slice(&n.to_be_bytes());
    if tc {
        out[2] |= 0x02;
    }
    out
}

/// An error response for a query we could not parse: the id and opcode echoed, no question.
pub fn build_error(query: &[u8], rcode: u16) -> Option<Vec<u8>> {
    if query.len() < 4 {
        return None;
    }
    let mut out = vec![0u8; 12];
    out[0..2].copy_from_slice(&query[0..2]);
    let flags =
        0x8000 | (u16::from_be_bytes([query[2], query[3]]) & 0x7900) | 0x0080 | (rcode & 0xf);
    out[2..4].copy_from_slice(&flags.to_be_bytes());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_parse_strictly() {
        assert_eq!(
            parse(b"R store.steampowered.com\n"),
            Some(Request::Resolve4("store.steampowered.com".into()))
        );
        assert_eq!(
            parse(b"A example.com firefox.exe\n"),
            Some(Request::Resolve {
                name: "example.com".into(),
                app: "firefox.exe".into()
            })
        );
        assert_eq!(
            parse(b"C 93.184.215.14 443\n"),
            Some(Request::Connect {
                ip: "93.184.215.14".parse().unwrap(),
                port: 443,
                v6_socket: false,
                app: "?".into(),
                notifies: false
            })
        );
        assert_eq!(
            parse(b"C 2606:4700::1 443 6 Curl.EXE\n"),
            Some(Request::Connect {
                ip: "2606:4700::1".parse().unwrap(),
                port: 443,
                v6_socket: true,
                app: "curl.exe".into(),
                notifies: true
            })
        );
        assert_eq!(parse(b"X 17\n"), Some(Request::Closed(17)));
        assert_eq!(
            parse(b"U 4 49152 game.exe\n"),
            Some(Request::Udp {
                v6: false,
                port: 49152,
                app: "game.exe".into()
            })
        );
        assert_eq!(
            parse(b"P 6 50000 1.1.1.1 53\n"),
            Some(Request::Peer {
                v6: true,
                port: 50000,
                peer: Some("1.1.1.1:53".parse().unwrap())
            })
        );
        assert_eq!(
            parse(b"P 4 50000 -\n"),
            Some(Request::Peer {
                v6: false,
                port: 50000,
                peer: None
            })
        );
        // an odd app name is kept as "?", never refused or passed on
        assert_eq!(
            parse(b"A example.com ../../etc\n"),
            Some(Request::Resolve {
                name: "example.com".into(),
                app: "?".into()
            })
        );
        for bad in [
            &b"C 1.1.1.1 0443\n"[..],
            b"C 1.1.1.1 65536\n",
            b"C 1.1.1.1 -1\n",
            b"C 1.1.1.1 +80\n",
            b"C 1.1.1.1  80\n",
            b"C 1.1.1.1 80 5\n",
            b"C nonsense 80\n",
            b"U 4 0\n",
            b"U 5 80\n",
            b"P 4 80 1.1.1.1\n",
            b"X -1\n",
            b"Q x\n",
            b"",
            b"\n",
            b"R a\tb\n",
            b"R \xff\n",
        ] {
            assert_eq!(parse(bad), None, "{:?}", String::from_utf8_lossy(bad));
        }
        assert_eq!(parse(&[b'R'; MAX_LINE + 1]), None);
    }

    #[test]
    fn udp_header_round_trips() {
        for a in [
            Some("1.2.3.4:53".parse::<SocketAddr>().unwrap()),
            Some("[2606:4700::1111]:443".parse().unwrap()),
            None,
        ] {
            let h = UdpHdr(a);
            assert_eq!(UdpHdr::decode(&h.encode([0; 8])), Some(h));
            assert_eq!(UdpHdr::decode(&h.encode([7; 8])), Some(h));
        }
        let b = UdpHdr(None).encode(*b"12345678");
        assert_eq!(&b[24..], b"12345678");
        assert_eq!(tag_hex(&[0, 1, 0xab, 0xff, 0, 0, 0, 9]), "0001abff00000009");
        let mut b = UdpHdr(Some("1.2.3.4:53".parse().unwrap())).encode([0; 8]);
        b[0] = b'X';
        assert_eq!(UdpHdr::decode(&b), None);
        let mut b = UdpHdr(Some("1.2.3.4:53".parse().unwrap())).encode([0; 8]);
        b[2] = 1; // the old version
        assert_eq!(UdpHdr::decode(&b), None);
        let mut b = UdpHdr(Some("1.2.3.4:53".parse().unwrap())).encode([0; 8]);
        b[20] = 1; // junk after an IPv4 address
        assert_eq!(UdpHdr::decode(&b), None);
        assert_eq!(UdpHdr::decode(&[0u8; 10]), None);
    }

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for l in name.split('.') {
            q.push(l.len() as u8);
            q.extend_from_slice(l.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&1u16.to_be_bytes());
        q
    }

    #[test]
    fn dns_query_and_response() {
        let q = query("Example.COM", QTYPE_A);
        let qn = parse_query(&q).unwrap();
        assert_eq!(qn.name, "example.com");
        assert_eq!(qn.qtype, QTYPE_A);
        assert_eq!(qn.end, q.len());
        let r = build_response(
            &q,
            &qn,
            0,
            &[Rr {
                rtype: QTYPE_A,
                ttl: 60,
                rdata: vec![93, 184, 215, 14],
            }],
            512,
        );
        assert_eq!(&r[0..2], &[0x12, 0x34]);
        assert_eq!(r[2] & 0x80, 0x80); // QR
        assert_eq!(r[2] & 0x01, 0x01); // RD echoed
        assert_eq!(u16::from_be_bytes([r[6], r[7]]), 1);
        assert_eq!(&r[r.len() - 4..], &[93, 184, 215, 14]);
        // truncation at a record boundary
        let many: Vec<Rr> = (0..100)
            .map(|i| Rr {
                rtype: QTYPE_A,
                ttl: 1,
                rdata: vec![1, 1, 1, i],
            })
            .collect();
        let r = build_response(&q, &qn, 0, &many, 512);
        assert!(r.len() <= 512);
        assert_eq!(r[2] & 0x02, 0x02);
        // not queries
        let mut resp = q.clone();
        resp[2] |= 0x80;
        assert!(parse_query(&resp).is_none());
        let mut two = q.clone();
        two[5] = 2;
        assert!(parse_query(&two).is_none());
        assert!(build_error(&two, RCODE_FORMERR).is_some());
        assert!(build_error(&[1, 2], RCODE_FORMERR).is_none());
        // a compression pointer in the question is refused, not followed
        let mut ptr = q[..12].to_vec();
        ptr.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1]);
        assert!(parse_query(&ptr).is_none());
    }

    /// Deterministic xorshift for the fuzz tests (no external crates).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn mutate(r: &mut Rng, seed: &[u8]) -> Vec<u8> {
        let mut v = seed.to_vec();
        for _ in 0..(1 + r.next() % 4) {
            let op = r.next() % 5;
            let at = if v.is_empty() {
                0
            } else {
                (r.next() as usize) % v.len()
            };
            match op {
                0 if !v.is_empty() => v[at] = r.next() as u8,
                1 => v.insert(at.min(v.len()), r.next() as u8),
                2 if !v.is_empty() => {
                    v.remove(at);
                }
                3 if !v.is_empty() => v[at] ^= 1 << (r.next() % 8),
                _ => v.truncate(at),
            }
        }
        v
    }

    /// Mutation fuzzing of every parser the guest reaches: they never panic, and whatever they
    /// accept is well-formed (round trip, bounds).
    #[test]
    fn fuzz_request_lines() {
        let seeds: &[&[u8]] = &[
            b"R store.steampowered.com\n",
            b"A example.com firefox.exe\n",
            b"C 93.184.215.14 443 4 curl.exe\n",
            b"C ::ffff:1.2.3.4 80 6\n",
            b"X 12345\n",
            b"U 6 65535 a.exe\n",
            b"P 4 50000 8.8.8.8 53\n",
            b"P 4 50000 -\n",
        ];
        let mut r = Rng(0x9e37_79b9_7f4a_7c15);
        for i in 0..200_000 {
            let s = seeds[i % seeds.len()];
            let m = mutate(&mut r, s);
            if let Some(req) = parse(&m) {
                match req {
                    Request::Connect { port, app, .. } => {
                        assert!(port > 0 || m.windows(2).any(|w| w == b" 0"));
                        assert!(app.len() <= MAX_APP);
                    }
                    Request::Udp { port, app, .. } => {
                        assert_ne!(port, 0);
                        assert!(app.len() <= MAX_APP);
                    }
                    Request::Resolve { app, .. } => assert!(app.len() <= MAX_APP),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn fuzz_udp_headers_and_dns() {
        let mut r = Rng(0x2545_f491_4f6c_dd1d);
        let hseeds = [
            UdpHdr(Some("1.2.3.4:53".parse().unwrap()))
                .encode([0; 8])
                .to_vec(),
            UdpHdr(Some("[2606:4700::1111]:443".parse().unwrap()))
                .encode([0; 8])
                .to_vec(),
            UdpHdr(None).encode([0; 8]).to_vec(),
        ];
        for i in 0..200_000 {
            let m = mutate(&mut r, &hseeds[i % 3]);
            if let Some(h) = UdpHdr::decode(&m) {
                // what decodes re-encodes to the same bytes (the tag kept)
                let mut tag = [0u8; 8];
                tag.copy_from_slice(&m[24..32]);
                assert_eq!(&h.encode(tag)[..], &m[..HDR_LEN]);
            }
        }
        let dseeds = [
            query("example.com", QTYPE_A),
            query("_sip._udp.example.org", 33),
            query("a.b.c.d.e", QTYPE_AAAA),
        ];
        for i in 0..200_000 {
            let m = mutate(&mut r, &dseeds[i % 3]);
            if let Some(q) = parse_query(&m) {
                assert!(q.end <= m.len());
                assert!(q.name.len() <= 253);
                let resp = build_response(
                    &m,
                    &q,
                    0,
                    &[Rr {
                        rtype: 1,
                        ttl: 5,
                        rdata: vec![1, 2, 3, 4],
                    }],
                    512,
                );
                assert!(resp.len() <= 512.max(q.end + 16));
                // our own response parses as a response with the same question
                assert_eq!(&resp[12..q.end], &m[12..q.end]);
            } else {
                let _ = build_error(&m, RCODE_FORMERR);
            }
        }
        // random bytes too
        for _ in 0..50_000 {
            let n = (r.next() % 64) as usize;
            let v: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
            let _ = parse(&v);
            let _ = UdpHdr::decode(&v);
            let _ = parse_query(&v);
        }
    }
}
