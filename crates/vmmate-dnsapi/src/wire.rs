// SPDX-License-Identifier: LGPL-2.1-or-later
//! The DNS wire format (RFC 1035 §4): the query we send and the checks an answer must pass before it
//! is handed to dnsapi.dll, whose own parser (record.c) reads the records. Every length and count is
//! checked against the bytes present; names are at most 255 bytes with labels of at most 63;
//! compression pointers must point before themselves and past the header, so every walk ends.

pub const HEADER_LEN: usize = 12;
pub const MAX_NAME: usize = 255;
pub const MAX_LABEL: usize = 63;
pub const CLASS_IN: u16 = 1;

pub const RCODE_NOERROR: u8 = 0;
pub const RCODE_FORMERR: u8 = 1;
pub const RCODE_SERVFAIL: u8 = 2;
pub const RCODE_NXDOMAIN: u8 = 3;
pub const RCODE_NOTIMP: u8 = 4;
pub const RCODE_REFUSED: u8 = 5;

/// A name that cannot be encoded (res_mkquery fails on it)
#[derive(Debug, PartialEq, Eq)]
pub struct BadName;

/// Encodes a presentation-form name (`www.example.com`, with or without the trailing dot, `\\.`
/// and `\\DDD` escapes as res_mkquery's dn_comp takes them) into wire labels, lowercase kept as
/// given. `""` and `"."` are the root.
pub fn encode_name(name: &[u8]) -> Result<Vec<u8>, BadName> {
    let mut out = Vec::with_capacity(name.len() + 2);
    if name == b"." || name.is_empty() {
        out.push(0);
        return Ok(out);
    }
    let mut label: Vec<u8> = Vec::with_capacity(MAX_LABEL);
    let mut i = 0;
    let mut ended = false;
    while i < name.len() {
        let c = name[i];
        i += 1;
        match c {
            b'.' => {
                if label.is_empty() {
                    return Err(BadName);
                }
                push_label(&mut out, &label)?;
                label.clear();
                ended = i == name.len();
            }
            b'\\' => {
                let rest = name.get(i..).unwrap_or_default();
                let d = rest
                    .iter()
                    .take(3)
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                if d == 3 {
                    let v = rest
                        .iter()
                        .take(3)
                        .fold(0u32, |a, b| a * 10 + u32::from(b - b'0'));
                    if v > 255 {
                        return Err(BadName);
                    }
                    label.push(v as u8);
                    i += 3;
                } else if let Some(&lit) = rest.first() {
                    label.push(lit);
                    i += 1;
                } else {
                    return Err(BadName);
                }
                if label.len() > MAX_LABEL {
                    return Err(BadName);
                }
            }
            _ => {
                label.push(c);
                if label.len() > MAX_LABEL {
                    return Err(BadName);
                }
            }
        }
    }
    if !ended {
        push_label(&mut out, &label)?;
    }
    out.push(0);
    if out.len() > MAX_NAME {
        return Err(BadName);
    }
    Ok(out)
}

fn push_label(out: &mut Vec<u8>, label: &[u8]) -> Result<(), BadName> {
    if label.is_empty() || label.len() > MAX_LABEL || out.len() + 1 + label.len() + 1 > MAX_NAME {
        return Err(BadName);
    }
    out.push(label.len() as u8);
    out.extend_from_slice(label);
    Ok(())
}

/// A standard query (opcode 0) for one question of class IN; RD when `recurse`.
pub fn encode_query(id: u16, qname: &[u8], qtype: u16, recurse: bool) -> Vec<u8> {
    let mut m = Vec::with_capacity(HEADER_LEN + qname.len() + 4);
    m.extend_from_slice(&id.to_be_bytes());
    m.push(if recurse { 0x01 } else { 0x00 });
    m.push(0);
    m.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    m.extend_from_slice(qname);
    m.extend_from_slice(&qtype.to_be_bytes());
    m.extend_from_slice(&CLASS_IN.to_be_bytes());
    m
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub id: u16,
    pub qr: bool,
    pub opcode: u8,
    pub tc: bool,
    pub rcode: u8,
    pub qdcount: u16,
    pub ancount: u16,
    pub nscount: u16,
    pub arcount: u16,
}

pub fn header(m: &[u8]) -> Option<Header> {
    let h = m.get(..HEADER_LEN)?;
    let w = |i: usize| u16::from_be_bytes([h[i], h[i + 1]]);
    Some(Header {
        id: w(0),
        qr: h[2] & 0x80 != 0,
        opcode: (h[2] >> 3) & 0x0f,
        tc: h[2] & 0x02 != 0,
        rcode: h[3] & 0x0f,
        qdcount: w(4),
        ancount: w(6),
        nscount: w(8),
        arcount: w(10),
    })
}

/// Reads the name at `off`: its uncompressed wire form, lowercased, and the offset after it.
pub fn read_name(m: &[u8], off: usize) -> Option<(Vec<u8>, usize)> {
    let mut out = Vec::with_capacity(32);
    let mut pos = off;
    let mut after = None;
    let mut hops = 0;
    loop {
        let len = *m.get(pos)?;
        match len & 0xc0 {
            0x00 => {
                let n = usize::from(len);
                if n == 0 {
                    out.push(0);
                    if out.len() > MAX_NAME {
                        return None;
                    }
                    return Some((out, after.unwrap_or(pos + 1)));
                }
                let label = m.get(pos + 1..pos + 1 + n)?;
                out.push(len);
                out.extend(label.iter().map(u8::to_ascii_lowercase));
                if out.len() + 1 > MAX_NAME {
                    return None;
                }
                pos += 1 + n;
            }
            0xc0 => {
                let lo = *m.get(pos + 1)?;
                let target = usize::from(len & 0x3f) << 8 | usize::from(lo);
                hops += 1;
                // never into the header: no name starts there, and cut() rewrites its counts
                if target >= pos || target < HEADER_LEN || hops > 128 {
                    return None;
                }
                after.get_or_insert(pos + 2);
                pos = target;
            }
            _ => return None,
        }
    }
}

/// Whether `resp` answers `query` (same ID, a response, and the same question, the name compared
/// case-insensitively), as res_send's checks require before it takes an answer. An error response
/// without its question (qdcount 0, FORMERR from some servers) is taken too.
pub fn answers(resp: &[u8], query: &[u8]) -> bool {
    let (Some(r), Some(q)) = (header(resp), header(query)) else {
        return false;
    };
    if r.id != q.id || !r.qr || r.opcode != q.opcode {
        return false;
    }
    // some servers drop the question from a FORMERR answer; any other answer must carry it, as
    // glibc's res_queriesmatch requires (a forged NXDOMAIN without it is refused)
    if r.qdcount == 0 && r.rcode == RCODE_FORMERR {
        return true;
    }
    if r.qdcount != 1 {
        return false;
    }
    let (Some((rn, ro)), Some((qn, qo))) =
        (read_name(resp, HEADER_LEN), read_name(query, HEADER_LEN))
    else {
        return false;
    };
    rn == qn && resp.get(ro..ro + 4).is_some() && resp.get(ro..ro + 4) == query.get(qo..qo + 4)
}

/// One resource record's place in a message
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rr {
    pub name: Vec<u8>,
    pub rtype: u16,
    pub class: u16,
    pub ttl: u32,
    pub rdata: std::ops::Range<usize>,
}

fn questions_end(m: &[u8], h: &Header) -> Option<usize> {
    let mut pos = HEADER_LEN;
    for _ in 0..h.qdcount {
        let (_, p) = read_name(m, pos)?;
        m.get(p..p + 4)?;
        pos = p + 4;
    }
    Some(pos)
}

/// Walks the whole message: every question and record within the bytes present. Returns the
/// records of all three sections in order, or None for a malformed message. The query path takes
/// only answers that walk (a malformed one counts as no answer), and cuts oversize ones with it.
pub fn walk(m: &[u8]) -> Option<(Header, Vec<Rr>)> {
    let h = header(m)?;
    let mut pos = questions_end(m, &h)?;
    let total = usize::from(h.ancount) + usize::from(h.nscount) + usize::from(h.arcount);
    let mut rrs = Vec::with_capacity(total.min(m.len() / 11));
    for _ in 0..total {
        let (name, p) = read_name(m, pos)?;
        let f = m.get(p..p + 10)?;
        let rdlen = usize::from(u16::from_be_bytes([f[8], f[9]]));
        let start = p + 10;
        m.get(start..start + rdlen)?;
        rrs.push(Rr {
            name,
            rtype: u16::from_be_bytes([f[0], f[1]]),
            class: u16::from_be_bytes([f[2], f[3]]),
            ttl: u32::from_be_bytes([f[4], f[5], f[6], f[7]]),
            rdata: start..start + rdlen,
        });
        pos = start + rdlen;
    }
    Some((h, rrs))
}

/// A message longer than `size` cut after its last whole record that fits, with the section counts
/// lowered to the records kept and TC set, so dnsapi.dll parses what fits instead of failing the
/// whole answer. None when the message does not walk or its questions do not fit.
pub fn cut(m: &[u8], size: usize) -> Option<Vec<u8>> {
    let (h, rrs) = walk(m)?;
    let qend = questions_end(m, &h)?;
    if qend > size {
        return None;
    }
    let kept = rrs.iter().take_while(|r| r.rdata.end <= size).count();
    let end = kept.checked_sub(1).map_or(qend, |i| rrs[i].rdata.end);
    let an = usize::from(h.ancount).min(kept);
    let ns = usize::from(h.nscount).min(kept - an);
    let ar = kept - an - ns;
    let mut out = m[..end].to_vec();
    out[2] |= 0x02;
    for (i, n) in [(6, an), (8, ns), (10, ar)] {
        out[i..i + 2].copy_from_slice(&(n as u16).to_be_bytes());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_encode_like_dn_comp() {
        assert_eq!(
            encode_name(b"www.Example.com").unwrap(),
            b"\x03www\x07Example\x03com\x00"
        );
        assert_eq!(
            encode_name(b"www.example.com.").unwrap(),
            encode_name(b"www.example.com").unwrap()
        );
        assert_eq!(encode_name(b"").unwrap(), b"\x00");
        assert_eq!(encode_name(b".").unwrap(), b"\x00");
        assert_eq!(encode_name(b"a\\.b.c").unwrap(), b"\x03a.b\x01c\x00");
        assert_eq!(encode_name(b"\\065b").unwrap(), b"\x02Ab\x00");
        assert_eq!(encode_name(b"a..b"), Err(BadName));
        assert_eq!(encode_name(b".a"), Err(BadName));
        assert_eq!(encode_name(b"a\\"), Err(BadName));
        assert_eq!(encode_name(b"\\256"), Err(BadName));
        assert_eq!(encode_name(&[b'a'; 64]), Err(BadName));
        assert!(encode_name(&[b'a'; 63]).is_ok());
        let long = [
            [b'a'; 63].as_slice(),
            b".",
            &[b'b'; 63],
            b".",
            &[b'c'; 63],
            b".",
            &[b'd'; 61],
        ]
        .concat();
        assert_eq!(encode_name(&long).unwrap().len(), 255);
        let too_long = [long.as_slice(), b"d"].concat();
        assert_eq!(encode_name(&too_long), Err(BadName));
    }

    #[test]
    fn compression_pointers_only_go_back() {
        let mut m = vec![0u8; HEADER_LEN];
        m.extend_from_slice(b"\x03FOO\x00");
        m.extend_from_slice(&[0xc0, 12]);
        assert_eq!(read_name(&m, 17), Some((b"\x03foo\x00".to_vec(), 19)));
        let mut loop_m = vec![0u8; HEADER_LEN];
        loop_m.extend_from_slice(&[0xc0, 12]);
        assert_eq!(read_name(&loop_m, 12), None);
        let mut hdr = vec![0u8; HEADER_LEN];
        hdr.extend_from_slice(&[0xc0, 6]);
        assert_eq!(read_name(&hdr, 12), None, "a pointer into the header");
        let mut fwd = vec![0u8; HEADER_LEN];
        fwd.extend_from_slice(&[0xc0, 14, 0]);
        assert_eq!(read_name(&fwd, 12), None);
        assert_eq!(read_name(&[0u8; 13][..], 12), Some((vec![0], 13)));
        assert_eq!(read_name(&[0x40u8; 13][..], 12), None);
    }

    #[test]
    fn answers_checks_id_and_question() {
        let q = encode_query(0x1234, &encode_name(b"a.example").unwrap(), 1, true);
        let mut r = q.clone();
        r[2] |= 0x80;
        assert!(answers(&r, &q));
        r[HEADER_LEN + 1] = b'A';
        assert!(answers(&r, &q), "names compare case-insensitively");
        let mut bad_id = r.clone();
        bad_id[1] ^= 1;
        assert!(!answers(&bad_id, &q));
        let mut bad_type = r.clone();
        let n = bad_type.len();
        bad_type[n - 3] = 28;
        assert!(!answers(&bad_type, &q));
        let mut not_resp = r.clone();
        not_resp[2] &= 0x7f;
        assert!(!answers(&not_resp, &q));
        let mut formerr = r[..HEADER_LEN].to_vec();
        formerr[3] = RCODE_FORMERR;
        formerr[5] = 0;
        assert!(answers(&formerr, &q));
        let mut nxdomain = formerr.clone();
        nxdomain[3] = RCODE_NXDOMAIN;
        assert!(
            !answers(&nxdomain, &q),
            "only FORMERR may drop the question"
        );
        assert!(!answers(&r[..HEADER_LEN + 3], &q));
    }

    #[test]
    fn walk_bounds_every_record() {
        let q = encode_query(7, &encode_name(b"x").unwrap(), 1, true);
        let mut m = q.clone();
        m[2] |= 0x80;
        m[7] = 1;
        m.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 10, 0, 0, 1]);
        let (h, rrs) = walk(&m).unwrap();
        assert_eq!(h.ancount, 1);
        assert_eq!(rrs[0].name, b"\x01x\x00");
        assert_eq!(rrs[0].ttl, 60);
        assert_eq!(&m[rrs[0].rdata.clone()], &[10, 0, 0, 1]);
        assert!(walk(&m[..m.len() - 1]).is_none());
        assert_eq!(
            cut(&m, m.len()),
            Some({
                let mut t = m.clone();
                t[2] |= 0x02;
                t
            })
        );
        let c = cut(&m, m.len() - 1).unwrap();
        assert_eq!(
            (c.len(), header(&c).unwrap().ancount, header(&c).unwrap().tc),
            (q.len(), 0, true)
        );
        assert!(walk(&c).is_some());
        assert_eq!(cut(&m, q.len() - 1), None, "the question must fit");
        m[7] = 0xff;
        assert!(walk(&m).is_none());
    }
}
