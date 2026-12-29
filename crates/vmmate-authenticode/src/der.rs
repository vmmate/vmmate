//! A strict DER reader: one-byte tags, definite lengths in their shortest form, nothing past the
//! end of the enclosing value. Everything Authenticode signs is DER, and a signature is checked
//! over the exact bytes read here, so a lenient (BER) reading would only add ways to disagree.

use crate::Error;

/// Universal and context tags used here.
pub const BOOLEAN: u8 = 0x01;
pub const INTEGER: u8 = 0x02;
pub const BIT_STRING: u8 = 0x03;
pub const OCTET_STRING: u8 = 0x04;
pub const NULL: u8 = 0x05;
pub const OID: u8 = 0x06;
pub const UTF8_STRING: u8 = 0x0c;
pub const PRINTABLE_STRING: u8 = 0x13;
pub const IA5_STRING: u8 = 0x16;
pub const UTC_TIME: u8 = 0x17;
pub const GENERALIZED_TIME: u8 = 0x18;
pub const SEQUENCE: u8 = 0x30;
pub const SET: u8 = 0x31;
/// `[n]` constructed (EXPLICIT, or IMPLICIT of a constructed type).
pub const fn ctx(n: u8) -> u8 {
    0xa0 | n
}

/// One value: its tag, its content octets and its whole encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tlv<'a> {
    pub tag: u8,
    pub body: &'a [u8],
    pub raw: &'a [u8],
}

impl<'a> Tlv<'a> {
    /// A reader over this value's content.
    pub fn reader(&self) -> Reader<'a> {
        Reader::new(self.body)
    }

    /// This value must have `tag`.
    pub fn expect(self, tag: u8, what: &'static str) -> Result<Tlv<'a>, Error> {
        if self.tag == tag {
            Ok(self)
        } else {
            Err(Error::Malformed(what))
        }
    }
}

/// Reads consecutive values from a byte string.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf }
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The bytes not read yet.
    pub fn rest(&self) -> &'a [u8] {
        self.buf
    }

    /// The tag of the next value, if any.
    pub fn peek(&self) -> Option<u8> {
        self.buf.first().copied()
    }

    pub fn next(&mut self, what: &'static str) -> Result<Tlv<'a>, Error> {
        let bad = Error::Malformed(what);
        let b = self.buf;
        let (&tag, rest) = b.split_first().ok_or(bad.clone())?;
        if tag & 0x1f == 0x1f {
            return Err(bad);
        }
        let (&l0, rest) = rest.split_first().ok_or(bad.clone())?;
        let (len, rest) = if l0 < 0x80 {
            (usize::from(l0), rest)
        } else {
            let n = usize::from(l0 & 0x7f);
            if n == 0 || n > 4 || rest.len() < n || rest[0] == 0 {
                return Err(bad);
            }
            let len = rest[..n]
                .iter()
                .fold(0usize, |a, &x| (a << 8) | usize::from(x));
            if len < 0x80 {
                return Err(bad);
            }
            (len, &rest[n..])
        };
        if rest.len() < len {
            return Err(bad);
        }
        let head = b.len() - rest.len();
        let raw = &b[..head + len];
        self.buf = &rest[len..];
        Ok(Tlv {
            tag,
            body: &rest[..len],
            raw,
        })
    }

    /// The next value, which must have `tag`.
    pub fn expect(&mut self, tag: u8, what: &'static str) -> Result<Tlv<'a>, Error> {
        self.next(what)?.expect(tag, what)
    }

    /// The next value when it has `tag`, else nothing read.
    pub fn optional(&mut self, tag: u8, what: &'static str) -> Result<Option<Tlv<'a>>, Error> {
        if self.peek() == Some(tag) {
            self.next(what).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Nothing may follow.
    pub fn end(&self, what: &'static str) -> Result<(), Error> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(Error::Malformed(what))
        }
    }
}

/// The single value `buf` holds, with nothing after it.
pub fn single<'a>(buf: &'a [u8], tag: u8, what: &'static str) -> Result<Tlv<'a>, Error> {
    let mut r = Reader::new(buf);
    let v = r.expect(tag, what)?;
    r.end(what)?;
    Ok(v)
}

/// A non-negative INTEGER's magnitude, big-endian without the sign octet.
pub fn unsigned<'a>(v: &Tlv<'a>, what: &'static str) -> Result<&'a [u8], Error> {
    let b = v.expect(INTEGER, what)?.body;
    match b {
        [] => Err(Error::Malformed(what)),
        [x, ..] if x & 0x80 != 0 => Err(Error::Malformed(what)),
        [0, rest @ ..] if !rest.is_empty() => Ok(rest),
        _ => Ok(b),
    }
}

/// A small non-negative INTEGER.
pub fn small_int(v: &Tlv<'_>, what: &'static str) -> Result<u32, Error> {
    let b = unsigned(v, what)?;
    if b.len() > 4 {
        return Err(Error::Malformed(what));
    }
    Ok(b.iter().fold(0u32, |a, &x| (a << 8) | u32::from(x)))
}
