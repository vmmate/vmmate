//! `ID3D12PipelineLibrary`'s platform-independent half (the
//! COM object is `vmmate-d3d` com/d3d12 `D12PipelineLibrary`).
//!
//! - [`Canon`]: a canonical encoding of a pipeline state description, one tagged,
//!   length-prefixed field after another, so two fields can never run into each other; [`digest`]
//!   is SHA-256 over a domain label, the pipeline kind and that encoding.
//! - [`Blob`]: the library's serialized form, `Serialize`'s output and `CreatePipelineLibrary`'s
//!   input (little-endian throughout):
//!
//!   ```text
//!   magic "VMPSOLIB" | version u32 (1) | entry count u32
//!   entries: name length u32 (UTF-16 units, 1..=32767) | units u16 (no NUL) | kind u8 | digest [u8; 32]
//!   tag: HMAC-SHA256 under the environment's key over every byte before it
//!   ```
//!
//!   A blob is app-held data from disk: [`Blob::parse`] bounds its size, checks magic, version
//!   and the tag (constant time) before it reads any entry, then bounds every count and length.
//!   [`Blob::encode`] is deterministic (insertion order), so `parse(encode(x)) == x` and
//!   `encode(parse(b)) == b`.
//!
//! SHA-256 and HMAC come from `vmmate-crypto` (LGPL-2.1-or-later).

use std::collections::HashMap;

use vmmate_crypto::hash::{Alg, Hasher};
use vmmate_crypto::hmac::Hmac;

/// The first bytes of every blob.
pub const MAGIC: [u8; 8] = *b"VMPSOLIB";
/// The blob format this build writes and reads.
pub const VERSION: u32 = 1;
/// The largest blob accepted or written.
pub const MAX_BLOB: usize = 64 << 20;
/// The most entries one library holds.
pub const MAX_ENTRIES: usize = 1 << 16;
/// The longest entry name in UTF-16 units.
pub const MAX_NAME: usize = 32_767;
/// Digest and tag length.
pub const HASH_LEN: usize = 32;
/// Magic, version and entry count.
const HEADER: usize = 16;
/// Name length, kind and digest (the name's units come on top).
const ENTRY_FIXED: usize = 4 + 1 + HASH_LEN;
/// The smallest blob: a header, no entries, the tag.
pub const MIN_BLOB: usize = HEADER + HASH_LEN;

/// The domain label every description digest starts with.
const DOMAIN: &[u8] = b"vmmate-d3d12-psolib desc v2\0";

/// The pipeline kind of an entry (its byte in the blob).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Graphics = 0,
    Compute = 1,
}

impl Kind {
    fn from_u8(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Graphics),
            1 => Some(Self::Compute),
            _ => None,
        }
    }
}

/// A field's value type, written after its tag.
#[repr(u8)]
enum Ty {
    Absent = 0,
    U32 = 1,
    U64 = 2,
    Bytes = 3,
    Text = 4,
}

/// The canonical encoding of a description: per field its tag (u16), its value type (u8), then
/// the value (u32 / u64 little-endian; byte strings and text with a u64 length first).
#[derive(Clone, Debug, Default)]
pub struct Canon {
    buf: Vec<u8>,
}

impl Canon {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn head(&mut self, field: u16, ty: Ty) {
        self.buf.extend_from_slice(&field.to_le_bytes());
        self.buf.push(ty as u8);
    }

    pub fn u32(&mut self, field: u16, v: u32) {
        self.head(field, Ty::U32);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u64(&mut self, field: u16, v: u64) {
        self.head(field, Ty::U64);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn bytes(&mut self, field: u16, v: &[u8]) {
        self.head(field, Ty::Bytes);
        self.buf.extend_from_slice(&(v.len() as u64).to_le_bytes());
        self.buf.extend_from_slice(v);
    }

    /// A string's bytes (the API's C strings, such as semantic names: compared byte for byte,
    /// so they need not be valid UTF-8), typed apart from byte strings.
    pub fn text(&mut self, field: u16, v: &[u8]) {
        self.head(field, Ty::Text);
        self.buf.extend_from_slice(&(v.len() as u64).to_le_bytes());
        self.buf.extend_from_slice(v);
    }

    /// A field with no value (a stage without a shader, no root signature).
    pub fn absent(&mut self, field: u16) {
        self.head(field, Ty::Absent);
    }

    /// `bytes` when present, else `absent`.
    pub fn opt_bytes(&mut self, field: u16, v: Option<&[u8]>) {
        match v {
            Some(b) => self.bytes(field, b),
            None => self.absent(field),
        }
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }
}

/// SHA-256 of `data`.
#[must_use]
pub fn sha256(data: &[u8]) -> [u8; HASH_LEN] {
    let d = Hasher::digest(Alg::Sha256, data);
    let mut out = [0; HASH_LEN];
    out.copy_from_slice(&d[..HASH_LEN]);
    out
}

/// The digest an entry carries: SHA-256 over the domain label, the kind and the encoding.
#[must_use]
pub fn digest(kind: Kind, canon: &Canon) -> [u8; HASH_LEN] {
    let mut h = Hasher::new(Alg::Sha256);
    h.update(DOMAIN);
    h.update(&[kind as u8]);
    h.update(canon.as_bytes());
    let mut out = [0; HASH_LEN];
    h.finish_into(&mut out);
    out
}

/// The blob key (`VMMATE_D3D12_PSOLIB_KEY`, 64 hex digits, derived by the controller from the
/// environment's secret). Its bytes never leave this type, not even through `Debug`.
#[derive(Clone)]
pub struct Key([u8; HASH_LEN]);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(..)")
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        vmmate_crypto::zeroize(&mut self.0);
    }
}

impl Key {
    /// Exactly 64 hex digits (either case); anything else is no key.
    #[must_use]
    pub fn from_hex(s: &str) -> Option<Self> {
        let s = s.as_bytes();
        if s.len() != 2 * HASH_LEN {
            return None;
        }
        let nib = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        let mut k = [0u8; HASH_LEN];
        for (i, b) in k.iter_mut().enumerate() {
            *b = (nib(s[2 * i])? << 4) | nib(s[2 * i + 1])?;
        }
        Some(Self(k))
    }

    #[must_use]
    pub fn from_bytes(b: [u8; HASH_LEN]) -> Self {
        Self(b)
    }
}

/// HMAC-SHA256 of `data` under `key`.
#[must_use]
pub fn tag(key: &Key, data: &[u8]) -> [u8; HASH_LEN] {
    let mut m = Hmac::new(Alg::Sha256, &key.0);
    m.update(data);
    let mut out = [0; HASH_LEN];
    m.finish_into(&mut out);
    out
}

/// Why a blob was refused. The errors up to and including [`ParseError::Tag`] mean the blob is
/// not one this build wrote under this environment's key ([`ParseError::foreign`]); the rest
/// are a malformed blob that carries a valid tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// Shorter than a header and a tag, or over [`MAX_BLOB`].
    Size,
    Magic,
    /// Another format version.
    Version(u32),
    /// No key to check the tag with.
    NoKey,
    /// The tag does not match the blob under the key.
    Tag,
    /// More entries than [`MAX_ENTRIES`].
    Count,
    /// A name length or name past the end, empty, over [`MAX_NAME`] or with a NUL unit.
    Name,
    DuplicateName,
    Kind,
    /// An entry cut short (its kind or digest past the end).
    Truncated,
    /// Bytes after the last entry.
    Trailing,
}

impl ParseError {
    /// A blob that is not ours (D3D12_ERROR_DRIVER_VERSION_MISMATCH: the app rebuilds its
    /// library, as for a blob of another driver); false: a malformed blob (E_INVALIDARG).
    #[must_use]
    pub fn foreign(self) -> bool {
        matches!(
            self,
            Self::Size | Self::Magic | Self::Version(_) | Self::NoKey | Self::Tag
        )
    }
}

/// Why an entry was not added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushError {
    /// Empty, over [`MAX_NAME`] units or with a NUL unit.
    Name,
    DuplicateName,
    /// [`MAX_ENTRIES`] entries already, or the blob would pass [`MAX_BLOB`].
    Full,
}

/// One named pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// UTF-16 units, without the terminating NUL.
    pub name: Vec<u16>,
    pub kind: Kind,
    pub digest: [u8; HASH_LEN],
}

/// A name a blob can hold: 1..=[`MAX_NAME`] units, no NUL.
#[must_use]
pub fn valid_name(name: &[u16]) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME && !name.contains(&0)
}

/// A library's entries in insertion order, with a name index and the encoded size kept as
/// entries are added.
#[derive(Clone, Debug)]
pub struct Blob {
    entries: Vec<Entry>,
    index: HashMap<Vec<u16>, usize>,
    len: usize,
}

impl Default for Blob {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for Blob {
    fn eq(&self, o: &Self) -> bool {
        self.entries == o.entries
    }
}

impl Eq for Blob {}

impl Blob {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            len: MIN_BLOB,
        }
    }

    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The index of the entry named `name`.
    #[must_use]
    pub fn find(&self, name: &[u16]) -> Option<usize> {
        self.index.get(name).copied()
    }

    /// Adds an entry at the end; returns its index.
    pub fn push(&mut self, e: Entry) -> Result<usize, PushError> {
        if !valid_name(&e.name) {
            return Err(PushError::Name);
        }
        if self.index.contains_key(&e.name) {
            return Err(PushError::DuplicateName);
        }
        let len = self.len + ENTRY_FIXED + 2 * e.name.len();
        if self.entries.len() >= MAX_ENTRIES || len > MAX_BLOB {
            return Err(PushError::Full);
        }
        let i = self.entries.len();
        self.index.insert(e.name.clone(), i);
        self.entries.push(e);
        self.len = len;
        Ok(i)
    }

    /// The encoded size in bytes (`GetSerializedSize`).
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        self.len
    }

    /// The blob, tagged under `key`; without a key the tag is all zero, which [`Blob::parse`]
    /// refuses (it needs a key, and no key is known to tag any body to zero).
    #[must_use]
    pub fn encode(&self, key: Option<&Key>) -> Vec<u8> {
        let mut b = Vec::with_capacity(self.len);
        b.extend_from_slice(&MAGIC);
        b.extend_from_slice(&VERSION.to_le_bytes());
        b.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            b.extend_from_slice(&(e.name.len() as u32).to_le_bytes());
            for u in &e.name {
                b.extend_from_slice(&u.to_le_bytes());
            }
            b.push(e.kind as u8);
            b.extend_from_slice(&e.digest);
        }
        let t = key.map_or([0; HASH_LEN], |k| tag(k, &b));
        b.extend_from_slice(&t);
        debug_assert_eq!(b.len(), self.len);
        b
    }

    /// A blob from `bytes`, checked in this order: size, magic, version, key, tag, then the
    /// entries (count, every length, names, kinds, nothing after the last).
    pub fn parse(bytes: &[u8], key: Option<&Key>) -> Result<Self, ParseError> {
        if bytes.len() < MIN_BLOB || bytes.len() > MAX_BLOB {
            return Err(ParseError::Size);
        }
        if bytes[..8] != MAGIC {
            return Err(ParseError::Magic);
        }
        let u32_at =
            |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
        let version = u32_at(8);
        if version != VERSION {
            return Err(ParseError::Version(version));
        }
        let key = key.ok_or(ParseError::NoKey)?;
        let (body, t) = bytes.split_at(bytes.len() - HASH_LEN);
        if !vmmate_crypto::ct_eq(&tag(key, body), t) {
            return Err(ParseError::Tag);
        }
        let count = u32_at(12) as usize;
        if count > MAX_ENTRIES {
            return Err(ParseError::Count);
        }
        let mut blob = Self::new();
        let mut rest = &body[HEADER..];
        for _ in 0..count {
            let Some((n, r)) = rest.split_first_chunk::<4>() else {
                return Err(ParseError::Name);
            };
            let n = u32::from_le_bytes(*n) as usize;
            if n == 0 || n > MAX_NAME || r.len() < 2 * n {
                return Err(ParseError::Name);
            }
            let (units, r) = r.split_at(2 * n);
            let name: Vec<u16> = units
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let Some((&kind, r)) = r.split_first() else {
                return Err(ParseError::Truncated);
            };
            let Some((digest, r)) = r.split_first_chunk::<HASH_LEN>() else {
                return Err(ParseError::Truncated);
            };
            let kind = Kind::from_u8(kind).ok_or(ParseError::Kind)?;
            blob.push(Entry {
                name,
                kind,
                digest: *digest,
            })
            .map_err(|e| match e {
                PushError::DuplicateName => ParseError::DuplicateName,
                // a blob within MAX_BLOB with at most MAX_ENTRIES entries is never Full
                PushError::Name | PushError::Full => ParseError::Name,
            })?;
            rest = r;
        }
        if !rest.is_empty() {
            return Err(ParseError::Trailing);
        }
        Ok(blob)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Key {
        Key::from_bytes([7; HASH_LEN])
    }

    fn name(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn sample() -> Blob {
        let mut b = Blob::new();
        b.push(Entry {
            name: name("gbuffer"),
            kind: Kind::Graphics,
            digest: [1; HASH_LEN],
        })
        .unwrap();
        b.push(Entry {
            name: name("cull\u{e9}\u{1f600}"),
            kind: Kind::Compute,
            digest: [2; HASH_LEN],
        })
        .unwrap();
        b
    }

    /// A header announcing `count` entries, `entries` as given, sealed under `key()`.
    fn sealed(count: u32, entries: &[u8]) -> Vec<u8> {
        let mut b = MAGIC.to_vec();
        b.extend_from_slice(&VERSION.to_le_bytes());
        b.extend_from_slice(&count.to_le_bytes());
        b.extend_from_slice(entries);
        let t = tag(&key(), &b);
        b.extend_from_slice(&t);
        b
    }

    fn raw_entry(units: &[u16], kind: u8) -> Vec<u8> {
        let mut e = (units.len() as u32).to_le_bytes().to_vec();
        for u in units {
            e.extend_from_slice(&u.to_le_bytes());
        }
        e.push(kind);
        e.extend_from_slice(&[9; HASH_LEN]);
        e
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn round_trip() {
        let b = sample();
        let bytes = b.encode(Some(&key()));
        assert_eq!(bytes.len(), b.encoded_len());
        let p = Blob::parse(&bytes, Some(&key())).unwrap();
        assert_eq!(p, b);
        assert_eq!(p.encode(Some(&key())), bytes);
        assert_eq!(p.find(&name("gbuffer")), Some(0));
        assert_eq!(p.find(&name("nope")), None);
        let empty = Blob::new().encode(Some(&key()));
        assert_eq!(empty.len(), MIN_BLOB);
        assert_eq!(Blob::parse(&empty, Some(&key())).unwrap(), Blob::new());
    }

    #[test]
    fn every_truncation_refused() {
        let bytes = sample().encode(Some(&key()));
        for n in 0..bytes.len() {
            assert!(
                Blob::parse(&bytes[..n], Some(&key())).is_err(),
                "prefix {n}"
            );
        }
    }

    #[test]
    fn tag_covers_every_byte() {
        let bytes = sample().encode(Some(&key()));
        for i in 0..bytes.len() {
            for bit in [0x01, 0x80] {
                let mut t = bytes.clone();
                t[i] ^= bit;
                let e = Blob::parse(&t, Some(&key())).unwrap_err();
                assert!(e.foreign(), "byte {i}: {e:?}");
            }
        }
    }

    #[test]
    fn wrong_or_no_key() {
        let bytes = sample().encode(Some(&key()));
        let other = Key::from_bytes([8; HASH_LEN]);
        assert_eq!(Blob::parse(&bytes, Some(&other)), Err(ParseError::Tag));
        assert_eq!(Blob::parse(&bytes, None), Err(ParseError::NoKey));
        // a keyless Serialize: an all-zero tag, refused under a key
        let keyless = sample().encode(None);
        assert!(keyless.ends_with(&[0; HASH_LEN]));
        assert_eq!(Blob::parse(&keyless, Some(&key())), Err(ParseError::Tag));
    }

    #[test]
    fn version_magic_size() {
        let mut v = sample().encode(Some(&key()));
        v[8] = 2;
        assert_eq!(Blob::parse(&v, Some(&key())), Err(ParseError::Version(2)));
        let mut m = sample().encode(Some(&key()));
        m[0] = b'X';
        assert_eq!(Blob::parse(&m, Some(&key())), Err(ParseError::Magic));
        assert!(ParseError::Version(2).foreign() && ParseError::Magic.foreign());
        let big = vec![0u8; MAX_BLOB + 1];
        assert_eq!(Blob::parse(&big, Some(&key())), Err(ParseError::Size));
        assert_eq!(Blob::parse(&[], Some(&key())), Err(ParseError::Size));
    }

    #[test]
    fn structural_errors_after_a_valid_tag() {
        let a = raw_entry(&name("a"), 0);
        let mut two = a.clone();
        two.extend_from_slice(&a);
        let parse = |count: u32, e: &[u8]| Blob::parse(&sealed(count, e), Some(&key()));
        assert_eq!(parse(2, &two), Err(ParseError::DuplicateName));
        assert_eq!(parse(1, &raw_entry(&[0x61, 0], 0)), Err(ParseError::Name));
        assert_eq!(parse(1, &raw_entry(&[], 0)), Err(ParseError::Name));
        // a name length past the end
        let mut past = 1000u32.to_le_bytes().to_vec();
        past.extend_from_slice(&[0x61, 0]);
        assert_eq!(parse(1, &past), Err(ParseError::Name));
        // a name length over the cap, with the units there
        let long = vec![0x61u16; MAX_NAME + 1];
        assert_eq!(parse(1, &raw_entry(&long, 0)), Err(ParseError::Name));
        assert!(parse(1, &raw_entry(&long[..MAX_NAME], 0)).is_ok());
        assert_eq!(parse(1, &raw_entry(&name("a"), 2)), Err(ParseError::Kind));
        assert_eq!(parse(MAX_ENTRIES as u32 + 1, &a), Err(ParseError::Count));
        assert_eq!(parse(u32::MAX, &a), Err(ParseError::Count));
        // more entries announced than present
        assert_eq!(parse(2, &a), Err(ParseError::Name));
        // a digest cut short, a kind missing
        assert_eq!(parse(1, &a[..a.len() - 1]), Err(ParseError::Truncated));
        assert_eq!(parse(1, &a[..4 + 2]), Err(ParseError::Truncated));
        let mut trailing = a.clone();
        trailing.push(0);
        assert_eq!(parse(1, &trailing), Err(ParseError::Trailing));
        for e in [
            ParseError::Count,
            ParseError::DuplicateName,
            ParseError::Name,
            ParseError::Kind,
            ParseError::Truncated,
            ParseError::Trailing,
        ] {
            assert!(!e.foreign());
        }
    }

    #[test]
    fn push_bounds() {
        let e = |n: Vec<u16>| Entry {
            name: n,
            kind: Kind::Graphics,
            digest: [0; HASH_LEN],
        };
        let mut b = Blob::new();
        assert_eq!(b.push(e(vec![])), Err(PushError::Name));
        assert_eq!(b.push(e(vec![0x61, 0])), Err(PushError::Name));
        assert_eq!(b.push(e(vec![0x61; MAX_NAME + 1])), Err(PushError::Name));
        b.push(e(name("x"))).unwrap();
        assert_eq!(b.push(e(name("x"))), Err(PushError::DuplicateName));
        // the size cap: MAX_NAME-unit names until the next one would pass 64 MiB
        let mut b = Blob::new();
        let mut i = 0u32;
        let err = loop {
            let mut n = vec![0x61u16; MAX_NAME - 2];
            n.push((i & 0x7fff) as u16 + 1);
            n.push((i >> 15) as u16 + 1);
            match b.push(e(n)) {
                Ok(_) => i += 1,
                Err(err) => break err,
            }
        };
        assert_eq!(err, PushError::Full);
        assert!(b.encoded_len() <= MAX_BLOB);
        assert!(b.encoded_len() + ENTRY_FIXED + 2 * MAX_NAME > MAX_BLOB);
        let bytes = b.encode(Some(&key()));
        assert_eq!(Blob::parse(&bytes, Some(&key())).unwrap(), b);
        // the entry cap: short names
        let mut b = Blob::new();
        for i in 0..MAX_ENTRIES as u32 {
            b.push(e(vec![(i & 0x7fff) as u16 + 1, (i >> 15) as u16 + 1]))
                .unwrap();
        }
        assert_eq!(b.push(e(name("one more"))), Err(PushError::Full));
    }

    #[test]
    fn key_from_hex() {
        let h = "00112233445566778899aabbccddeeff00112233445566778899AABBCCDDEEFF";
        let k = Key::from_hex(h).unwrap();
        assert_eq!(k.0[1], 0x11);
        assert_eq!(k.0[31], 0xff);
        assert!(Key::from_hex(&h[1..]).is_none());
        assert!(Key::from_hex(&format!("{h}0")).is_none());
        assert!(Key::from_hex(&h.replace('a', "g")).is_none());
        assert!(Key::from_hex("").is_none());
        assert!(Key::from_hex(&"\u{e9}".repeat(32)).is_none());
        assert!(Key::from_hex(&format!("+{}", &h[1..])).is_none());
        assert_eq!(format!("{k:?}"), "Key(..)");
    }

    #[test]
    fn canon_golden_digest() {
        let mut c = Canon::new();
        c.u32(1, 0x0102_0304);
        c.u64(2, u64::MAX);
        c.bytes(3, b"DXBC");
        c.text(4, b"POSITION");
        c.absent(5);
        c.opt_bytes(6, None);
        c.opt_bytes(7, Some(&[]));
        assert_eq!(
            hex(c.as_bytes()),
            "01000104030201020002ffffffffffffffff0300030400000000000000445842430400040800000000000000504f534954494f4e0500000600000700030000000000000000"
        );
        assert_eq!(
            hex(&digest(Kind::Graphics, &c)),
            "4403a1f6242adbc4221d413c9bb18a3c58e91a7a2be34688897af8642373fbf5"
        );
        assert_eq!(
            hex(&digest(Kind::Compute, &c)),
            "a5b82f1e52a87da49954076a3c55df023f2a5f8b07fd16fa75feb7d655757e10"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn canon_fields_are_separated() {
        let mut a = Canon::new();
        a.bytes(1, b"ab");
        a.bytes(1, b"c");
        let mut b = Canon::new();
        b.bytes(1, b"a");
        b.bytes(1, b"bc");
        assert_ne!(digest(Kind::Graphics, &a), digest(Kind::Graphics, &b));
        let mut t = Canon::new();
        t.text(1, b"ab");
        let mut y = Canon::new();
        y.bytes(1, b"ab");
        assert_ne!(t.as_bytes(), y.as_bytes());
        let mut f1 = Canon::new();
        f1.u32(1, 5);
        let mut f2 = Canon::new();
        f2.u32(2, 5);
        assert_ne!(f1.as_bytes(), f2.as_bytes());
        let mut n = Canon::new();
        n.opt_bytes(1, None);
        let mut e = Canon::new();
        e.opt_bytes(1, Some(&[]));
        assert_ne!(n.as_bytes(), e.as_bytes());
    }
}
