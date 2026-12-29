//! NDR 2.0 (DCE/RPC transfer syntax `8a885d04-1ceb-11c9-9fe8-08002b104860` v2), little-endian
//! only: the subset the interfaces served here use. Every length read from the wire is
//! checked against what is left in the buffer before anything is allocated, so a hostile
//! client can at most make a call fail.
//!
//! Alignment is relative to the start of the stub data, as NDR defines it.

/// Malformed or truncated stub data (the call fails with `RPC_X_BAD_STUB_DATA`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadStub;

pub type Result<T> = std::result::Result<T, BadStub>;

/// A context handle on the wire: attributes + UUID (all zero = NULL handle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord, Hash)]
pub struct Ctx {
    pub attributes: u32,
    pub uuid: [u8; 16],
}

impl Ctx {
    pub const NULL: Ctx = Ctx {
        attributes: 0,
        uuid: [0; 16],
    };
    #[cfg(test)]
    pub fn is_null(&self) -> bool {
        self.uuid == [0; 16]
    }
}

pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub fn align(&mut self, n: usize) -> Result<()> {
        let p = self.pos.next_multiple_of(n);
        if p > self.buf.len() {
            return Err(BadStub);
        }
        self.pos = p;
        Ok(())
    }

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.remaining() {
            return Err(BadStub);
        }
        let b = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(b)
    }

    #[cfg(test)]
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16> {
        self.align(2)?;
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }

    pub fn u32(&mut self) -> Result<u32> {
        self.align(4)?;
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    pub fn u64(&mut self) -> Result<u64> {
        self.align(8)?;
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }

    pub fn guid(&mut self) -> Result<[u8; 16]> {
        self.align(4)?;
        Ok(self.bytes(16)?.try_into().unwrap())
    }

    pub fn ctx(&mut self) -> Result<Ctx> {
        let attributes = self.u32()?;
        Ok(Ctx {
            attributes,
            uuid: self.bytes(16)?.try_into().unwrap(),
        })
    }

    /// A unique/full pointer's referent id: `true` if the pointee follows.
    pub fn ptr(&mut self) -> Result<bool> {
        Ok(self.u32()? != 0)
    }

    /// A conformant varying `[string]` of WCHARs (max count, offset, actual count, data);
    /// returns the characters without the terminating NUL.
    pub fn wstr(&mut self) -> Result<Vec<u16>> {
        let max = self.u32()? as usize;
        let offset = self.u32()? as usize;
        let actual = self.u32()? as usize;
        // remaining / 2, not actual * 2: a count near 2^31 wraps the product on 32-bit
        if offset != 0 || actual > max || actual > self.remaining() / 2 {
            return Err(BadStub);
        }
        let raw = self.bytes(actual * 2)?;
        let mut s: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        // A [string] is NUL-terminated within its counts; anything after the first NUL
        // is not part of the string.
        match s.iter().position(|&c| c == 0) {
            Some(n) => s.truncate(n),
            None => return Err(BadStub),
        }
        Ok(s)
    }

    /// `[unique] LPCWSTR`: None for a NULL pointer.
    pub fn unique_wstr(&mut self) -> Result<Option<Vec<u16>>> {
        if self.ptr()? {
            Ok(Some(self.wstr()?))
        } else {
            Ok(None)
        }
    }

    /// A conformant array of bytes (`[size_is(n)] BYTE *`): max count then data.
    pub fn conformant_bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.bytes(n)
    }
}

pub struct Writer {
    pub buf: Vec<u8>,
    /// Next referent id for embedded/unique pointers (non-zero, like Windows' 0x20000 + 4k).
    next_ref: u32,
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

impl Writer {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(64),
            next_ref: 0x0002_0000,
        }
    }

    pub fn align(&mut self, n: usize) {
        let p = self.buf.len().next_multiple_of(n);
        self.buf.resize(p, 0);
    }

    pub fn bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    #[cfg(test)]
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    #[cfg(test)]
    pub fn u16(&mut self, v: u16) {
        self.align(2);
        self.bytes(&v.to_le_bytes());
    }

    pub fn u32(&mut self, v: u32) {
        self.align(4);
        self.bytes(&v.to_le_bytes());
    }

    pub fn u64(&mut self, v: u64) {
        self.align(8);
        self.bytes(&v.to_le_bytes());
    }

    pub fn guid(&mut self, g: &[u8; 16]) {
        self.align(4);
        self.bytes(g);
    }

    pub fn ctx(&mut self, c: &Ctx) {
        self.u32(c.attributes);
        self.bytes(&c.uuid);
    }

    /// A unique pointer's referent id (0 = NULL).
    pub fn ptr(&mut self, present: bool) {
        if present {
            let r = self.next_ref;
            self.next_ref += 4;
            self.u32(r);
        } else {
            self.u32(0);
        }
    }

    /// A conformant varying `[string]` of WCHARs with its terminating NUL.
    pub fn wstr(&mut self, s: &[u16]) {
        let n = s.len() as u32 + 1;
        self.u32(n);
        self.u32(0);
        self.u32(n);
        for c in s {
            self.bytes(&c.to_le_bytes());
        }
        self.bytes(&[0, 0]);
    }

    /// A conformant varying string with an explicit maximum (`[out, string, size_is(max)]`).
    pub fn wstr_max(&mut self, s: &[u16], max: u32) {
        self.u32(max.max(s.len() as u32 + 1));
        self.u32(0);
        self.u32(s.len() as u32 + 1);
        for c in s {
            self.bytes(&c.to_le_bytes());
        }
        self.bytes(&[0, 0]);
    }

    /// A conformant array of bytes: max count then data.
    pub fn conformant_bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.bytes(b);
    }
}

/// UTF-16 from a str (for literals and registry names).
pub fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Lossy UTF-8 of UTF-16, for logs.
pub fn s(w: &[u16]) -> String {
    String::from_utf16_lossy(w)
}

/// Case-insensitive comparison of service/group names (ASCII folding plus Unicode simple
/// lowercasing via char conversion, like `wcsicmp` on the names Windows allows).
pub fn eq_icase(a: &[u16], b: &[u16]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(&x, &y)| {
            x == y
                || match (char::from_u32(x as u32), char::from_u32(y as u32)) {
                    (Some(p), Some(q)) => p.to_lowercase().eq(q.to_lowercase()),
                    _ => false,
                }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalars_align_relative_to_stub_start() {
        let mut wr = Writer::new();
        wr.u8(1);
        wr.u32(0x11223344);
        wr.u16(7);
        wr.u64(9);
        assert_eq!(
            wr.buf,
            [
                1, 0, 0, 0, 0x44, 0x33, 0x22, 0x11, 7, 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0
            ]
        );
        let mut r = Reader::new(&wr.buf);
        assert_eq!(r.u8(), Ok(1));
        assert_eq!(r.u32(), Ok(0x11223344));
        assert_eq!(r.u16(), Ok(7));
        assert_eq!(r.u64(), Ok(9));
        assert_eq!(r.remaining(), 0);
        assert_eq!(r.u8(), Err(BadStub));
    }

    #[test]
    fn strings_round_trip_and_reject_bad_counts() {
        let mut wr = Writer::new();
        wr.ptr(true);
        wr.wstr(&w("RpcSs"));
        wr.ptr(false);
        let mut r = Reader::new(&wr.buf);
        assert_eq!(r.unique_wstr(), Ok(Some(w("RpcSs"))));
        assert_eq!(r.unique_wstr(), Ok(None));
        // max 6, offset 0, actual 6, "RpcSs\0" = 12 bytes + 4 + 12 header + pad
        assert_eq!(&wr.buf[4..16], &[6, 0, 0, 0, 0, 0, 0, 0, 6, 0, 0, 0]);

        // actual > max
        let bad = [1u8, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0, 0];
        assert_eq!(Reader::new(&bad).wstr(), Err(BadStub));
        // non-zero offset
        let bad = [2u8, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, b'a', 0, 0, 0];
        assert_eq!(Reader::new(&bad).wstr(), Err(BadStub));
        // huge count, short buffer: no allocation, just an error
        let bad = [0xffu8, 0xff, 0xff, 0x7f, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0x7f];
        assert_eq!(Reader::new(&bad).wstr(), Err(BadStub));
        // not NUL-terminated
        let bad = [1u8, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, b'a', 0];
        assert_eq!(Reader::new(&bad).wstr(), Err(BadStub));
        // truncated after the first NUL (embedded NUL ends the string)
        let ok = [3u8, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, b'a', 0, 0, 0, b'b', 0];
        assert_eq!(Reader::new(&ok).wstr(), Ok(w("a")));
    }

    /// A string count whose byte size wraps a 32-bit usize (0x80000001 * 2 = 2) is refused,
    /// not read as one character (the i686 test build panicked on the multiplication).
    #[test]
    fn string_counts_never_wrap() {
        for count in [0x8000_0001u32, 0xffff_ffff, 0x7fff_ffff] {
            let c = count.to_le_bytes();
            let bad = [
                c[0], c[1], c[2], c[3], 0, 0, 0, 0, c[0], c[1], c[2], c[3], b'a', 0, 0, 0,
            ];
            assert_eq!(Reader::new(&bad).wstr(), Err(BadStub), "{count:#x}");
        }
    }

    #[test]
    fn context_handles_and_arrays() {
        let c = Ctx {
            attributes: 0,
            uuid: [7; 16],
        };
        let mut wr = Writer::new();
        wr.u8(0);
        wr.ctx(&c);
        wr.conformant_bytes(&[1, 2, 3]);
        let mut r = Reader::new(&wr.buf);
        r.u8().unwrap();
        assert_eq!(r.ctx(), Ok(c));
        assert_eq!(r.conformant_bytes(), Ok(&[1u8, 2, 3][..]));
        assert!(Ctx::NULL.is_null() && !c.is_null());
        let bad = [9u8, 0, 0, 0, 1, 2];
        assert_eq!(Reader::new(&bad).conformant_bytes(), Err(BadStub));
    }

    #[test]
    fn names_compare_case_insensitively() {
        assert!(eq_icase(&w("RpcSs"), &w("RPCSS")));
        assert!(eq_icase(&w("Ünï"), &w("üNÏ")));
        assert!(!eq_icase(&w("RpcSs"), &w("RpcS")));
        assert!(!eq_icase(&w("a"), &w("b")));
    }
}
