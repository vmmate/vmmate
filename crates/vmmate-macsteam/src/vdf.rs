//! Steam's binary KeyValues, the format of `userdata/<id>/config/shortcuts.vdf` (also appinfo's
//! and the client's other binary caches). A node is a type byte, a NUL-terminated key, then its
//! value: `0x00` a map of nodes ended by `0x08`, `0x01` a NUL-terminated string, `0x02` an int32,
//! `0x03` a float32, `0x04` a pointer (u32), `0x06` a colour (u32), `0x07` a u64, `0x0a` an int64,
//! all little-endian. The file is one map node ended by a final `0x08`.
//!
//! Keys and strings are kept as bytes (Steam writes UTF-8, but a file is the person's and is
//! written back byte for byte): [`parse`] then [`write`] gives the same bytes for every file
//! [`parse`] accepts but the empty one. The reader is bounded (size, depth, node count) and never
//! panics on input.

/// A value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Map(Vec<(Vec<u8>, Value)>),
    Str(Vec<u8>),
    I32(i32),
    /// A float32's bits (kept as bits so a file round-trips exactly).
    F32(u32),
    Ptr(u32),
    Color(u32),
    U64(u64),
    I64(i64),
}

const T_MAP: u8 = 0x00;
const T_STR: u8 = 0x01;
const T_I32: u8 = 0x02;
const T_F32: u8 = 0x03;
const T_PTR: u8 = 0x04;
const T_COLOR: u8 = 0x06;
const T_U64: u8 = 0x07;
const T_END: u8 = 0x08;
const T_I64: u8 = 0x0a;

/// The largest file read (a shortcuts.vdf of thousands of entries is well under 1 MiB).
pub const MAX_BYTES: usize = 16 << 20;
/// The deepest nesting (shortcuts.vdf: root, list, entry, tags = 4).
pub const MAX_DEPTH: usize = 32;
/// The most nodes in one file.
pub const MAX_NODES: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    TooBig,
    TooDeep,
    TooMany,
    /// The file ended inside a node.
    Truncated(usize),
    /// An unknown type byte at this offset.
    BadType(u8, usize),
    /// Bytes after the root's end.
    Trailing(usize),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::TooBig => write!(f, "larger than {MAX_BYTES} bytes"),
            Error::TooDeep => write!(f, "nested deeper than {MAX_DEPTH}"),
            Error::TooMany => write!(f, "more than {MAX_NODES} nodes"),
            Error::Truncated(at) => write!(f, "ends inside a node at byte {at}"),
            Error::BadType(t, at) => write!(f, "unknown type {t:#04x} at byte {at}"),
            Error::Trailing(at) => write!(f, "bytes after the end at byte {at}"),
        }
    }
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
    nodes: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8, Error> {
        let v = *self.b.get(self.at).ok_or(Error::Truncated(self.at))?;
        self.at += 1;
        Ok(v)
    }

    fn cstr(&mut self) -> Result<Vec<u8>, Error> {
        let rest = self.b.get(self.at..).ok_or(Error::Truncated(self.at))?;
        let n = rest
            .iter()
            .position(|&c| c == 0)
            .ok_or(Error::Truncated(self.b.len()))?;
        let s = rest[..n].to_vec();
        self.at += n + 1;
        Ok(s)
    }

    fn le<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let end = self.at.checked_add(N).ok_or(Error::Truncated(self.at))?;
        let s: [u8; N] = self
            .b
            .get(self.at..end)
            .ok_or(Error::Truncated(self.b.len()))?
            .try_into()
            .map_err(|_| Error::Truncated(self.at))?;
        self.at = end;
        Ok(s)
    }

    /// The nodes of a map up to its `0x08`.
    fn map(&mut self, depth: usize) -> Result<Vec<(Vec<u8>, Value)>, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        let mut out = Vec::new();
        loop {
            let at = self.at;
            let t = self.byte()?;
            if t == T_END {
                return Ok(out);
            }
            self.nodes += 1;
            if self.nodes > MAX_NODES {
                return Err(Error::TooMany);
            }
            let key = self.cstr()?;
            let v = match t {
                T_MAP => Value::Map(self.map(depth + 1)?),
                T_STR => Value::Str(self.cstr()?),
                T_I32 => Value::I32(i32::from_le_bytes(self.le()?)),
                T_F32 => Value::F32(u32::from_le_bytes(self.le()?)),
                T_PTR => Value::Ptr(u32::from_le_bytes(self.le()?)),
                T_COLOR => Value::Color(u32::from_le_bytes(self.le()?)),
                T_U64 => Value::U64(u64::from_le_bytes(self.le()?)),
                T_I64 => Value::I64(i64::from_le_bytes(self.le()?)),
                t => return Err(Error::BadType(t, at)),
            };
            out.push((key, v));
        }
    }
}

/// The file's top-level nodes (for shortcuts.vdf: one map, `shortcuts`). An empty file is an
/// empty list.
pub fn parse(b: &[u8]) -> Result<Vec<(Vec<u8>, Value)>, Error> {
    if b.len() > MAX_BYTES {
        return Err(Error::TooBig);
    }
    if b.is_empty() {
        return Ok(Vec::new());
    }
    let mut r = Reader { b, at: 0, nodes: 0 };
    let top = r.map(0)?;
    if r.at != b.len() {
        return Err(Error::Trailing(r.at));
    }
    Ok(top)
}

fn put_map(out: &mut Vec<u8>, nodes: &[(Vec<u8>, Value)]) {
    for (k, v) in nodes {
        let t = match v {
            Value::Map(_) => T_MAP,
            Value::Str(_) => T_STR,
            Value::I32(_) => T_I32,
            Value::F32(_) => T_F32,
            Value::Ptr(_) => T_PTR,
            Value::Color(_) => T_COLOR,
            Value::U64(_) => T_U64,
            Value::I64(_) => T_I64,
        };
        out.push(t);
        out.extend_from_slice(k);
        out.push(0);
        match v {
            Value::Map(m) => put_map(out, m),
            Value::Str(s) => {
                out.extend_from_slice(s);
                out.push(0);
            }
            Value::I32(x) => out.extend_from_slice(&x.to_le_bytes()),
            Value::F32(x) | Value::Ptr(x) | Value::Color(x) => {
                out.extend_from_slice(&x.to_le_bytes())
            }
            Value::U64(x) => out.extend_from_slice(&x.to_le_bytes()),
            Value::I64(x) => out.extend_from_slice(&x.to_le_bytes()),
        }
    }
    out.push(T_END);
}

/// The bytes of `top` (the inverse of [`parse`]). Keys and strings must hold no NUL
/// ([`clean`] removes them).
pub fn write(top: &[(Vec<u8>, Value)]) -> Vec<u8> {
    let mut out = Vec::new();
    put_map(&mut out, top);
    out
}

/// `s` as a key or string value: NUL bytes dropped (they would end it early).
pub fn clean(s: &str) -> Vec<u8> {
    s.bytes().filter(|&c| c != 0).collect()
}

/// The value of key `k` (ASCII case-insensitive, as Steam compares) in a map.
pub fn get<'a>(m: &'a [(Vec<u8>, Value)], k: &str) -> Option<&'a Value> {
    m.iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(k.as_bytes()))
        .map(|(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(k: &str, v: &str) -> (Vec<u8>, Value) {
        (k.as_bytes().to_vec(), Value::Str(v.as_bytes().to_vec()))
    }

    #[test]
    fn every_type_round_trips_byte_for_byte() {
        let top = vec![(
            b"shortcuts".to_vec(),
            Value::Map(vec![(
                b"0".to_vec(),
                Value::Map(vec![
                    (b"appid".to_vec(), Value::I32(-1_234_567)),
                    s("AppName", "Game \u{e9}"),
                    (b"f".to_vec(), Value::F32(0x3f80_0000)),
                    (b"p".to_vec(), Value::Ptr(7)),
                    (b"c".to_vec(), Value::Color(0xff00_ff00)),
                    (b"u".to_vec(), Value::U64(u64::MAX)),
                    (b"i".to_vec(), Value::I64(i64::MIN)),
                    (b"tags".to_vec(), Value::Map(vec![s("0", "favorite")])),
                    (b"empty".to_vec(), Value::Map(vec![])),
                ]),
            )]),
        )];
        let b = write(&top);
        assert_eq!(parse(&b).unwrap(), top);
        assert_eq!(write(&parse(&b).unwrap()), b);
        assert_eq!(b.last(), Some(&T_END));
    }

    #[test]
    fn a_steam_layout_file_parses() {
        // the layout Steam writes for one shortcut (hand-assembled from the format)
        let mut b = Vec::new();
        b.extend_from_slice(b"\x00shortcuts\x00\x000\x00");
        b.extend_from_slice(b"\x02appid\x00\x78\x56\x34\x92");
        b.extend_from_slice(b"\x01AppName\x00Hello\x00");
        b.extend_from_slice(b"\x01Exe\x00\"/Applications/Hello.app\"\x00");
        b.extend_from_slice(b"\x00tags\x00\x08");
        b.extend_from_slice(b"\x08\x08\x08");
        let top = parse(&b).unwrap();
        let Value::Map(list) = get(&top, "shortcuts").unwrap() else {
            panic!("no list")
        };
        let Value::Map(e) = &list[0].1 else {
            panic!("no entry")
        };
        assert_eq!(get(e, "APPID"), Some(&Value::I32(0x9234_5678_u32 as i32)));
        assert_eq!(get(e, "appname"), Some(&Value::Str(b"Hello".to_vec())));
        assert_eq!(write(&top), b);
    }

    #[test]
    fn damaged_files_are_refused_without_panics() {
        let good = write(&[(b"shortcuts".to_vec(), Value::Map(vec![s("a", "b")]))]);
        for n in 1..good.len() {
            assert!(parse(&good[..n]).is_err(), "prefix {n}");
        }
        let mut extra = good.clone();
        extra.push(0);
        assert!(matches!(parse(&extra), Err(Error::Trailing(_))));
        assert_eq!(parse(b"\x05k\x00v\x00\x08"), Err(Error::BadType(5, 0)));
        let deep: Vec<u8> = std::iter::repeat_n(&b"\x00k\x00"[..], MAX_DEPTH + 2)
            .flatten()
            .copied()
            .collect();
        assert_eq!(parse(&deep), Err(Error::TooDeep));
        // every single-byte change of a valid file: no panic, and an accepted one round-trips
        for i in 0..good.len() {
            for v in [0u8, 1, 2, 7, 8, 0x0a, 0xff] {
                let mut m = good.clone();
                m[i] = v;
                if let Ok(t) = parse(&m) {
                    assert_eq!(write(&t), m);
                }
            }
        }
    }

    #[test]
    fn pseudo_random_inputs_never_panic_and_accepted_ones_round_trip() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut accepted = 0;
        for _ in 0..50_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let n = (x % 40) as usize;
            let mut y = x;
            let b: Vec<u8> = (0..n)
                .map(|_| {
                    y ^= y << 13;
                    y ^= y >> 7;
                    y ^= y << 17;
                    // biased towards type bytes and NULs so some inputs are valid
                    match y % 6 {
                        0 | 1 => 0,
                        2 => 8,
                        3 => 1,
                        4 => b'k',
                        _ => (y >> 8) as u8,
                    }
                })
                .collect();
            // an empty file is the empty list, written as one end byte
            if let Ok(t) = parse(&b)
                && !b.is_empty()
            {
                accepted += 1;
                assert_eq!(write(&t), b);
            }
        }
        assert!(accepted > 50, "accepted {accepted}");
    }

    #[test]
    fn clean_drops_nul() {
        assert_eq!(clean("a\0b"), b"ab");
    }
}
