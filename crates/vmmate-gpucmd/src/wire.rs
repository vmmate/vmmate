//! Wire primitives: little-endian scalar encoding through a [`Sink`], bounds-checked
//! decoding through a [`Reader`], and [`List`], a counted array that is a native slice on
//! the producer side and a validated byte view on the consumer side (no allocation).

use core::fmt;

/// Why a record could not be decoded. The record's framing was fine (the consumer skipped
/// past it); only its contents are rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Opcode not known to this protocol version.
    UnknownOpcode(u16),
    /// Record flags carry bits this version does not define.
    BadFlags { opcode: u16, flags: u16 },
    /// Payload ended before a field.
    Truncated { opcode: u16 },
    /// Payload has bytes after the last field.
    TrailingBytes { opcode: u16 },
    /// A field holds a value outside its domain (enum, bool, data kind...).
    BadValue { opcode: u16, field: &'static str },
    /// An array count exceeds the D3D11 limit for that field.
    TooMany {
        opcode: u16,
        field: &'static str,
        count: u32,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// Byte sink the encoder writes to: a length counter, a `Vec`, or the ring itself.
pub trait Sink {
    fn put(&mut self, bytes: &[u8]);
    fn u8(&mut self, v: u8) {
        self.put(&[v]);
    }
    fn bool(&mut self, v: bool) {
        self.put(&[v as u8]);
    }
    fn u32(&mut self, v: u32) {
        self.put(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.put(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.put(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.put(&v.to_le_bytes());
    }
}

/// Counts encoded bytes (first pass of an encode: the record length).
#[derive(Default)]
pub struct Counter(pub usize);

impl Sink for Counter {
    #[inline]
    fn put(&mut self, bytes: &[u8]) {
        self.0 = self.0.saturating_add(bytes.len());
    }
}

impl Sink for alloc::vec::Vec<u8> {
    fn put(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }
}

/// Bounds-checked little-endian reader over one record payload. Every accessor returns
/// `Truncated` instead of reading past the end; nothing here can panic.
#[derive(Clone)]
pub struct Reader<'a> {
    bytes: &'a [u8],
    opcode: u16,
}

impl<'a> Reader<'a> {
    #[inline(always)]
    pub fn new(bytes: &'a [u8], opcode: u16) -> Self {
        Reader { bytes, opcode }
    }
    #[inline(always)]
    pub fn opcode(&self) -> u16 {
        self.opcode
    }
    #[inline(always)]
    pub fn remaining(&self) -> &'a [u8] {
        self.bytes
    }
    #[inline(always)]
    fn truncated(&self) -> DecodeError {
        DecodeError::Truncated {
            opcode: self.opcode,
        }
    }
    #[inline(always)]
    pub fn bad(&self, field: &'static str) -> DecodeError {
        DecodeError::BadValue {
            opcode: self.opcode,
            field,
        }
    }
    #[inline(always)]
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if n > self.bytes.len() {
            return Err(self.truncated());
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }
    /// Borrows `N` bytes from the reader in one bounds check without copying them onto the stack.
    #[inline(always)]
    pub(crate) fn take_array<const N: usize>(&mut self) -> Result<&'a [u8; N], DecodeError> {
        let (head, tail) = self
            .bytes
            .split_first_chunk::<N>()
            .ok_or_else(|| self.truncated())?;
        self.bytes = tail;
        Ok(head)
    }
    #[inline(always)]
    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let (head, tail) = self
            .bytes
            .split_first_chunk::<N>()
            .ok_or(self.truncated())?;
        self.bytes = tail;
        Ok(*head)
    }
    #[inline(always)]
    pub fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.array::<1>()?[0])
    }
    #[inline(always)]
    pub fn bool(&mut self, field: &'static str) -> Result<bool, DecodeError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(self.bad(field)),
        }
    }
    #[inline(always)]
    pub fn u32(&mut self) -> Result<u32, DecodeError> {
        self.array().map(u32::from_le_bytes)
    }
    #[inline(always)]
    pub fn i32(&mut self) -> Result<i32, DecodeError> {
        self.array().map(i32::from_le_bytes)
    }
    #[inline(always)]
    pub fn f32(&mut self) -> Result<f32, DecodeError> {
        self.array().map(f32::from_le_bytes)
    }
    #[inline(always)]
    pub fn u64(&mut self) -> Result<u64, DecodeError> {
        self.array().map(u64::from_le_bytes)
    }
    /// Succeeds only if every byte was consumed.
    #[inline(always)]
    pub fn finish(self) -> Result<(), DecodeError> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(DecodeError::TrailingBytes {
                opcode: self.opcode,
            })
        }
    }
}

/// Validates that `payload` is exactly `N` bytes, preserving `Truncated` (`< N`) and
/// `TrailingBytes` (`> N`) error semantics in a single length check.
#[inline(always)]
pub(crate) fn exact_payload<'a, const N: usize>(
    payload: &'a [u8],
    opcode: u16,
) -> Result<&'a [u8; N], DecodeError> {
    match <&'a [u8; N]>::try_from(payload) {
        Ok(b) => Ok(b),
        Err(_) => Err(if payload.len() < N {
            DecodeError::Truncated { opcode }
        } else {
            DecodeError::TrailingBytes { opcode }
        }),
    }
}

#[inline(always)]
pub(crate) fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline(always)]
pub(crate) fn le_i32(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline(always)]
pub(crate) fn le_f32(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline(always)]
pub(crate) fn le_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

/// An element of a [`List`]: encodes itself and decodes (validating) from a reader.
pub trait Item<'a>: Sized + Copy {
    /// Wire byte stride when every bit pattern of this length is valid and `decode` consumes
    /// exactly this many bytes with zero value validation. `None` for variable-length or
    /// value-validated items.
    const FIXED_UNVALIDATED_LEN: Option<usize> = None;

    fn encode<S: Sink>(&self, s: &mut S);
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError>;
}

impl<'a> Item<'a> for u32 {
    const FIXED_UNVALIDATED_LEN: Option<usize> = Some(4);

    #[inline]
    fn encode<S: Sink>(&self, s: &mut S) {
        s.u32(*self);
    }
    #[inline(always)]
    fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
        r.u32()
    }
}

/// Counted array on the wire (`u32 count`, then the items). Producer side: `List::Slice`
/// borrows the caller's array. Consumer side: `List::Wire` borrows the validated bytes
/// and decodes items on iteration (validation already ran once, at decode time).
#[derive(Clone, Copy)]
pub enum List<'a, T> {
    Slice(&'a [T]),
    Wire {
        bytes: &'a [u8],
        count: u32,
        opcode: u16,
    },
}

impl<'a, T: Item<'a>> List<'a, T> {
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            List::Slice(s) => s.len(),
            List::Wire { count, .. } => *count as usize,
        }
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[inline]
    pub fn iter(&self) -> ListIter<'a, T> {
        match *self {
            List::Slice(s) => ListIter::Slice(s.iter()),
            List::Wire {
                bytes,
                count,
                opcode,
            } => ListIter::Wire(Reader::new(bytes, opcode), count),
        }
    }
    pub(crate) fn encode<S: Sink>(&self, s: &mut S) {
        s.u32(self.len() as u32);
        for item in self.iter() {
            item.encode(s);
        }
    }
    /// Decodes `u32 count` + items, rejecting counts above `max`.
    #[inline]
    pub(crate) fn decode(
        r: &mut Reader<'a>,
        max: u32,
        field: &'static str,
    ) -> Result<Self, DecodeError> {
        let count = r.u32()?;
        if count > max {
            return Err(DecodeError::TooMany {
                opcode: r.opcode(),
                field,
                count,
            });
        }
        if let Some(stride) = T::FIXED_UNVALIDATED_LEN {
            let total = usize::try_from(count)
                .ok()
                .and_then(|c| c.checked_mul(stride))
                .ok_or_else(|| r.truncated())?;
            let bytes = r.take(total)?;
            return Ok(List::Wire {
                bytes,
                count,
                opcode: r.opcode(),
            });
        }
        let start = r.remaining();
        for _ in 0..count {
            T::decode(r)?;
        }
        let used = start.len() - r.remaining().len();
        Ok(List::Wire {
            bytes: start.get(..used).unwrap_or_default(),
            count,
            opcode: r.opcode(),
        })
    }
}

pub enum ListIter<'a, T> {
    Slice(core::slice::Iter<'a, T>),
    Wire(Reader<'a>, u32),
}

impl<'a, T: Item<'a>> Iterator for ListIter<'a, T> {
    type Item = T;
    #[inline]
    fn next(&mut self) -> Option<T> {
        match self {
            ListIter::Slice(it) => it.next().copied(),
            ListIter::Wire(r, left) => {
                if *left == 0 {
                    return None;
                }
                *left -= 1;
                // Already validated at decode time; an error here is impossible, but stop
                // rather than panic if it ever happened.
                T::decode(r).ok()
            }
        }
    }
}

impl<'a, T: Item<'a> + PartialEq> PartialEq for List<'a, T> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<'a, T: Item<'a> + fmt::Debug> fmt::Debug for List<'a, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct HugeStride;

    impl<'a> Item<'a> for HugeStride {
        const FIXED_UNVALIDATED_LEN: Option<usize> = Some(usize::MAX / 2);

        fn encode<S: Sink>(&self, _s: &mut S) {}
        fn decode(r: &mut Reader<'a>) -> Result<Self, DecodeError> {
            Err(r.truncated())
        }
    }

    #[test]
    fn exact_payload_checks_length() {
        assert_eq!(exact_payload::<0>(&[], 0x21), Ok(&[]));
        assert_eq!(
            exact_payload::<0>(&[1], 0x21),
            Err(DecodeError::TrailingBytes { opcode: 0x21 })
        );
        let buf = [7u8; 20];
        assert_eq!(exact_payload::<20>(&buf, 0x43), Ok(&buf));
        assert_eq!(
            exact_payload::<20>(&buf[..19], 0x43),
            Err(DecodeError::Truncated { opcode: 0x43 })
        );
        let long = [7u8; 21];
        assert_eq!(
            exact_payload::<20>(&long, 0x43),
            Err(DecodeError::TrailingBytes { opcode: 0x43 })
        );
    }

    #[test]
    fn take_array_and_le_helpers() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        bytes.extend_from_slice(&(-42i32).to_le_bytes());
        bytes.extend_from_slice(&1.25f32.to_le_bytes());
        bytes.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        let mut r = Reader::new(&bytes, 0x11);
        let arr = r.take_array::<20>().unwrap();
        assert_eq!(le_u32(arr, 0), 0x1234_5678);
        assert_eq!(le_i32(arr, 4), -42);
        assert_eq!(le_f32(arr, 8), 1.25);
        assert_eq!(le_u64(arr, 12), 0x0102_0304_0506_0708);
        assert!(r.finish().is_ok());

        let mut short = Reader::new(&bytes[..19], 0x11);
        assert_eq!(
            short.take_array::<20>(),
            Err(DecodeError::Truncated { opcode: 0x11 })
        );
    }

    #[test]
    fn list_decode_fixed_unvalidated_edges() {
        // count == 0
        let zero = 0u32.to_le_bytes();
        let mut r = Reader::new(&zero, 0x28);
        let list: List<'_, u32> = List::decode(&mut r, 8, "items").unwrap();
        assert!(list.is_empty());
        assert_eq!(list.len(), 0);
        assert_eq!(list.iter().count(), 0);
        assert!(r.finish().is_ok());

        // count > max -> TooMany before bounds check
        let nine = 9u32.to_le_bytes();
        let mut r = Reader::new(&nine, 0x28);
        assert_eq!(
            List::<u32>::decode(&mut r, 8, "items"),
            Err(DecodeError::TooMany {
                opcode: 0x28,
                field: "items",
                count: 9,
            })
        );

        // checked_mul overflow -> Truncated (triggers on both 32-bit and 64-bit usize)
        let three = 3u32.to_le_bytes();
        let mut r = Reader::new(&three, 0x28);
        assert_eq!(
            List::<HugeStride>::decode(&mut r, 4, "huge"),
            Err(DecodeError::Truncated { opcode: 0x28 })
        );

        // exact, truncated, and trailing bytes
        let mut buf = Vec::new();
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&10u32.to_le_bytes());
        buf.extend_from_slice(&20u32.to_le_bytes());

        let mut r = Reader::new(&buf, 0x28);
        let list: List<'_, u32> = List::decode(&mut r, 4, "items").unwrap();
        assert_eq!(list.iter().collect::<Vec<_>>(), alloc::vec![10, 20]);
        assert!(r.finish().is_ok());

        let mut r = Reader::new(&buf[..buf.len() - 1], 0x28);
        assert_eq!(
            List::<u32>::decode(&mut r, 4, "items"),
            Err(DecodeError::Truncated { opcode: 0x28 })
        );

        buf.push(0xAA);
        let mut r = Reader::new(&buf, 0x28);
        let list: List<'_, u32> = List::decode(&mut r, 4, "items").unwrap();
        assert_eq!(list.iter().collect::<Vec<_>>(), alloc::vec![10, 20]);
        assert_eq!(r.finish(), Err(DecodeError::TrailingBytes { opcode: 0x28 }));
    }
}
