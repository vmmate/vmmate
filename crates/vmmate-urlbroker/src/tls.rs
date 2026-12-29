//! The server name (SNI, RFC 6066 §3) of a TLS ClientHello, for the relay's admission check
//! (block U4): a TLS connection to the Mac port reaches the guest only when the browser asked for
//! the launcher's pinned loopback name (Battle.net's localbattle.net), so a guest-named port cannot
//! terminate TLS for another site the browser was sent to.
//!
//! Only the first record is read, and the whole ClientHello must be in it (RFC 8446 §5.1 lets a
//! client split one, but browsers send it in one record of at most 2^14 bytes); every length is
//! checked against the bytes it claims, and anything that does not parse is refused.

/// A TLS record header: content type, legacy version, length.
pub const RECORD_HEADER: usize = 5;
/// The largest TLSPlaintext fragment (RFC 8446 §5.1).
pub const MAX_FRAGMENT: usize = 1 << 14;
const CONTENT_HANDSHAKE: u8 = 22;
const HANDSHAKE_CLIENT_HELLO: u8 = 1;
const EXT_SERVER_NAME: u16 = 0;
const NAME_TYPE_HOST_NAME: u8 = 0;
/// RFC 1035: a DNS name is at most 255 bytes.
const MAX_HOST: usize = 255;

/// Why a ClientHello carries no usable server name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The bytes are not one well-formed ClientHello record.
    Malformed,
    /// It parsed, without a server_name host_name.
    NoName,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Refusal::Malformed => "tls_malformed",
            Refusal::NoName => "tls_no_sni",
        }
    }
}

/// The size of the whole first record when `head` starts one that may hold a ClientHello (a
/// handshake record, version 3.x, 1 to [`MAX_FRAGMENT`] bytes long); None otherwise.
pub fn record_len(head: &[u8]) -> Option<usize> {
    let h = head.get(..RECORD_HEADER)?;
    if h[0] != CONTENT_HANDSHAKE || h[1] != 3 {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([h[3], h[4]]));
    (len > 0 && len <= MAX_FRAGMENT).then_some(RECORD_HEADER + len)
}

/// A reader over a byte slice whose every read checks the bytes left.
struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.0.len() {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }
    fn u24(&mut self) -> Option<usize> {
        self.take(3)
            .map(|b| (usize::from(b[0]) << 16) | (usize::from(b[1]) << 8) | usize::from(b[2]))
    }
    /// A vector with a one-byte (`wide` false) or two-byte length prefix.
    fn vec(&mut self, wide: bool) -> Option<&'a [u8]> {
        let n = if wide {
            usize::from(self.u16()?)
        } else {
            usize::from(self.u8()?)
        };
        self.take(n)
    }
}

/// The server name of the ClientHello in `record` (exactly one record, as [`record_len`] sized
/// it): an ASCII DNS name of letters, digits, `-` and `.`.
pub fn server_name(record: &[u8]) -> Result<&str, Refusal> {
    let bad = Refusal::Malformed;
    if record_len(record) != Some(record.len()) {
        return Err(bad);
    }
    let mut frag = Cursor(&record[RECORD_HEADER..]);
    if frag.u8() != Some(HANDSHAKE_CLIENT_HELLO) {
        return Err(bad);
    }
    let len = frag.u24().ok_or(bad)?;
    let mut hello = Cursor(frag.take(len).ok_or(bad)?);
    // the record holds the ClientHello and nothing after it
    if !frag.0.is_empty() {
        return Err(bad);
    }
    // legacy_version, random
    hello.take(2 + 32).ok_or(bad)?;
    let session = hello.vec(false).ok_or(bad)?;
    let suites = hello.vec(true).ok_or(bad)?;
    let compression = hello.vec(false).ok_or(bad)?;
    if session.len() > 32 || suites.is_empty() || suites.len() % 2 != 0 || compression.is_empty() {
        return Err(bad);
    }
    if hello.0.is_empty() {
        return Err(Refusal::NoName);
    }
    let mut exts = Cursor(hello.vec(true).ok_or(bad)?);
    if !hello.0.is_empty() {
        return Err(bad);
    }
    let mut seen = Vec::new();
    let mut name = None;
    while !exts.0.is_empty() {
        let ty = exts.u16().ok_or(bad)?;
        let data = exts.vec(true).ok_or(bad)?;
        // RFC 8446 §4.2: no extension type appears twice
        if seen.contains(&ty) {
            return Err(bad);
        }
        seen.push(ty);
        if ty == EXT_SERVER_NAME {
            name = Some(host_name(data)?);
        }
    }
    name.ok_or(Refusal::NoName)
}

/// The host_name of a server_name extension's ServerNameList (one per name type, RFC 6066 §3).
fn host_name(data: &[u8]) -> Result<&str, Refusal> {
    let bad = Refusal::Malformed;
    let mut ext = Cursor(data);
    let mut list = Cursor(ext.vec(true).ok_or(bad)?);
    if !ext.0.is_empty() || list.0.is_empty() {
        return Err(bad);
    }
    let mut host = None;
    while !list.0.is_empty() {
        let ty = list.u8().ok_or(bad)?;
        let name = list.vec(true).ok_or(bad)?;
        if ty != NAME_TYPE_HOST_NAME {
            continue;
        }
        let dns = !name.is_empty()
            && name.len() <= MAX_HOST
            && name
                .iter()
                .all(|&c| c.is_ascii_alphanumeric() || c == b'-' || c == b'.');
        if host.is_some() || !dns {
            return Err(bad);
        }
        host = Some(name);
    }
    let host = host.ok_or(Refusal::NoName)?;
    std::str::from_utf8(host).map_err(|_| bad)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn vec16(b: &[u8]) -> Vec<u8> {
        let mut v = (b.len() as u16).to_be_bytes().to_vec();
        v.extend_from_slice(b);
        v
    }

    /// A server_name extension naming `names` (name type, name).
    fn sni_ext(names: &[(u8, &[u8])]) -> Vec<u8> {
        let mut list = Vec::new();
        for (t, n) in names {
            list.push(*t);
            list.extend(vec16(n));
        }
        let mut e = EXT_SERVER_NAME.to_be_bytes().to_vec();
        e.extend(vec16(&vec16(&list)));
        e
    }

    /// One handshake record holding a ClientHello with `exts` (encoded extensions), the way a
    /// TLS 1.3 client sends it; `None`: no extensions block at all.
    fn hello(exts: Option<&[Vec<u8>]>) -> Vec<u8> {
        let mut h = vec![3, 3];
        h.extend([7u8; 32]);
        h.push(32);
        h.extend([9u8; 32]);
        h.extend(vec16(&[0x13, 0x01, 0x13, 0x02]));
        h.extend([1, 0]);
        if let Some(e) = exts {
            h.extend(vec16(&e.concat()));
        }
        let mut hs = vec![HANDSHAKE_CLIENT_HELLO];
        hs.extend(&(h.len() as u32).to_be_bytes()[1..]);
        hs.extend(h);
        let mut r = vec![CONTENT_HANDSHAKE, 3, 1];
        r.extend(vec16(&hs));
        r
    }

    fn versions() -> Vec<u8> {
        vec![0, 43, 0, 3, 2, 3, 4]
    }

    /// A ClientHello for `host`, after a supported_versions extension.
    pub(crate) fn hello_for(host: &str) -> Vec<u8> {
        hello(Some(&[versions(), sni_ext(&[(0, host.as_bytes())])]))
    }

    /// A ClientHello without a server_name extension (a client that connects to an IP literal).
    pub(crate) fn hello_without_name() -> Vec<u8> {
        hello(Some(&[versions()]))
    }

    #[test]
    fn reads_the_host_name() {
        let r = hello_for("localbattle.net");
        assert_eq!(record_len(&r), Some(r.len()));
        assert_eq!(server_name(&r), Ok("localbattle.net"));
        assert_eq!(server_name(&hello_for("evil.io")), Ok("evil.io"));
        // another name type next to the host name is skipped
        let both = hello(Some(&[sni_ext(&[(7, b"x"), (0, b"localbattle.net")])]));
        assert_eq!(server_name(&both), Ok("localbattle.net"));
    }

    /// A ClientHello Python's ssl module (OpenSSL 3.0.13) sent for
    /// `wrap_socket(server_hostname="localbattle.net")`, captured on a listener.
    #[test]
    fn reads_an_openssl_client_hello() {
        let r = decode_hex(include_str!("tls_openssl_hello.hex"));
        assert_eq!(record_len(&r), Some(r.len()));
        assert_eq!(server_name(&r), Ok("localbattle.net"));
    }

    #[test]
    fn refuses_hellos_without_one_name() {
        assert_eq!(server_name(&hello_without_name()), Err(Refusal::NoName));
        assert_eq!(server_name(&hello(None)), Err(Refusal::NoName));
        assert_eq!(
            server_name(&hello(Some(&[sni_ext(&[(7, b"x")])]))),
            Err(Refusal::NoName)
        );
        // two host names, a duplicate extension, names that are not DNS names, an empty list
        let long = [b'a'; 256];
        let cases: [&[Vec<u8>]; 6] = [
            &[sni_ext(&[(0, b"localbattle.net"), (0, b"evil.io")])],
            &[sni_ext(&[(0, b"a.b")]), sni_ext(&[(0, b"a.b")])],
            &[sni_ext(&[(0, b"evil.io\0.localbattle.net")])],
            &[sni_ext(&[(0, b"")])],
            &[sni_ext(&[(0, &long)])],
            &[sni_ext(&[])],
        ];
        for c in cases {
            let r = hello(Some(c));
            assert_eq!(server_name(&r), Err(Refusal::Malformed), "{r:?}");
        }
    }

    #[test]
    fn checks_every_length() {
        let r = hello_for("localbattle.net");
        // every cut refuses; every one-byte change parses or refuses without a panic
        for n in 0..r.len() {
            assert!(server_name(&r[..n]).is_err());
        }
        for i in 0..r.len() {
            for v in [0u8, 1, 0x7f, 0xff] {
                let mut m = r.clone();
                m[i] = v;
                let _ = server_name(&m);
            }
        }
        // bytes after the record, a record over 2^14, an empty one, another content type
        let mut long = r.clone();
        long.push(0);
        assert_eq!(server_name(&long), Err(Refusal::Malformed));
        // a byte after the hello inside the record (its length raised to cover it)
        let mut tail = r.clone();
        tail.push(0);
        let n = (tail.len() - RECORD_HEADER) as u16;
        tail[3..5].copy_from_slice(&n.to_be_bytes());
        assert_eq!(record_len(&tail), Some(tail.len()));
        assert_eq!(server_name(&tail), Err(Refusal::Malformed));
        assert_eq!(record_len(&[22, 3, 1, 0x40, 0x01]), None);
        assert_eq!(
            record_len(&[22, 3, 1, 0x40, 0x00]),
            Some(RECORD_HEADER + MAX_FRAGMENT)
        );
        assert_eq!(record_len(&[23, 3, 3, 0, 5]), None);
        assert_eq!(record_len(&[22, 2, 0, 0, 5]), None);
        assert_eq!(record_len(&[22, 3, 1, 0, 0]), None);
        assert_eq!(record_len(&[22, 3, 1, 0]), None);
    }

    fn decode_hex(s: &str) -> Vec<u8> {
        let s: Vec<u8> = s.bytes().filter(u8::is_ascii_hexdigit).collect();
        s.chunks(2)
            .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
            .collect()
    }
}
