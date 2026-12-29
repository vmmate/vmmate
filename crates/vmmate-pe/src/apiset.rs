//! API-set resolution (`api-ms-win-*` / `ext-ms-*` virtual DLL names), data-driven.
//!
//! Matching follows the Windows schema rules: the name must start with `api-` or `ext-`; the part
//! up to the last `-` before any extension is the key (so `...-l1-2-0` and `...-l1-2-3` match the
//! same entry); comparison ignores ASCII case. An entry has a default target and optional
//! per-importer ("host") overrides; an empty target means "in the schema, no implementation" and
//! the load fails.
//!
//! No schema is compiled in. The map comes from the schema DLL the engine installs
//! (`apisetschema.dll`, its `.apiset` section, [`ApiSetMap::from_schema_dll`]), read at run time,
//! or from a short text list ([`ApiSetMap::parse`]) in tests and tools. The section holds the
//! `API_SET_NAMESPACE` version 6 layout every Windows since 10 uses: format from Geoff Chappell's
//! "API Set Schema" notes (geoffchappell.com/studies/windows/win32/apisetschema/) and the
//! structure definitions in phnt's ntpebteb.h (MIT,
//! github.com/winsiderss/phnt).

use crate::error::{Error, Result};
use crate::read::u32_at;

/// The schema DLL's file name, in System32 and in the engine's builtin directories.
pub const SCHEMA_DLL: &str = "apisetschema.dll";
/// The section of [`SCHEMA_DLL`] that holds the namespace.
pub const SECTION: &[u8] = b".apiset";
/// The only namespace layout this reader accepts (Windows 10 and later).
pub const VERSION: u32 = 6;
/// The multiplier of the name hash ([`ApiSetMap::to_namespace`] writes the hash table with it).
const HASH_FACTOR: u32 = 0x1f;
/// Limits on untrusted schema data: entries, values per entry, characters per name, values in
/// all, and decoded name bytes in all. Values may be shared between entries, so the per-entry
/// limits alone would let a few hundred KB decode to about 1 GiB; the totals bound what
/// [`ApiSetMap::from_namespace`] allocates (Windows 11's schema has about 2000 entries and 3000
/// values, and decodes to about 150 KB).
pub const MAX_ENTRIES: usize = 1 << 14;
pub const MAX_VALUES: usize = 64;
pub const MAX_NAME: usize = 512;
pub const MAX_TOTAL_VALUES: usize = 1 << 16;
pub const MAX_DECODED: usize = 4 << 20;

/// (importer base name, target) override.
type HostOverride = (Box<[u8]>, Box<[u8]>);

#[derive(Clone, Debug)]
struct Entry {
    /// Lower-case full name without an extension (`api-ms-win-core-file-l1-2-3`).
    name: Box<[u8]>,
    /// Lower-case hashed part of the name (up to the last '-').
    key: Box<[u8]>,
    default: Box<[u8]>,
    hosts: Vec<HostOverride>,
}

#[derive(Clone, Debug, Default)]
pub struct ApiSetMap {
    entries: Vec<Entry>,
}

/// Result of an API-set lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiSet<'m> {
    /// Not an API-set name: load it as an ordinary DLL.
    NotApiSet,
    /// An API-set name the schema does not contain (Windows: `STATUS_APISET_NOT_PRESENT`).
    Missing,
    /// In the schema but with no host DLL (the load fails).
    NoHost,
    Target(&'m [u8]),
}

fn key_of(name: &[u8]) -> Option<&[u8]> {
    if name.len() <= 4 {
        return None;
    }
    let p = &name[..4];
    if !p.eq_ignore_ascii_case(b"api-") && !p.eq_ignore_ascii_case(b"ext-") {
        return None;
    }
    let stem = &name[..name.iter().position(|&c| c == b'.').unwrap_or(name.len())];
    let dash = stem.iter().rposition(|&c| c == b'-')?;
    Some(&stem[..dash])
}

/// A UTF-16LE string of the namespace (`len` bytes at `off`), as lower-case printable ASCII,
/// taken from `budget` (decoded bytes left) before it is decoded.
fn wide_at(
    ns: &[u8],
    off: u32,
    len: u32,
    what: &'static str,
    budget: &mut usize,
) -> Result<Box<[u8]>> {
    let (off, len) = (off as usize, len as usize);
    if len % 2 != 0 || len > MAX_NAME * 2 {
        return Err(Error::Malformed(what));
    }
    *budget = budget
        .checked_sub(len / 2)
        .ok_or(Error::Limit("api-set decoded names"))?;
    let end = off.checked_add(len).ok_or(Error::Truncated(what))?;
    let b = ns.get(off..end).ok_or(Error::Truncated(what))?;
    b.as_chunks::<2>()
        .0
        .iter()
        .map(|&c| match u16::from_le_bytes(c) {
            u @ 0x20..=0x7e => Ok((u as u8).to_ascii_lowercase()),
            _ => Err(Error::Malformed(what)),
        })
        .collect()
}

fn hash(key: &[u8]) -> u32 {
    key.iter().fold(0u32, |h, &c| {
        h.wrapping_mul(HASH_FACTOR).wrapping_add(u32::from(c))
    })
}

impl ApiSetMap {
    fn from_entries(mut entries: Vec<Entry>) -> Result<Self> {
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        if entries.windows(2).any(|w| w[0].key == w[1].key) {
            return Err(Error::Malformed("duplicate api-set key"));
        }
        Ok(ApiSetMap { entries })
    }

    /// Parse `name = [default] [host:target ...]` lines (`apiset ` prefix and `#` comments allowed).
    pub fn parse(text: &str) -> Result<Self> {
        let mut entries = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("apiset ").unwrap_or(line);
            let (name, rhs) = line
                .split_once('=')
                .ok_or(Error::Malformed("api-set line without '='"))?;
            let name = name.trim().to_ascii_lowercase();
            let name = name.strip_suffix(".dll").unwrap_or(&name);
            let key = key_of(name.as_bytes()).ok_or(Error::Malformed("api-set name"))?;
            let mut default: Box<[u8]> = Box::default();
            let mut hosts = Vec::new();
            for v in rhs.split_whitespace() {
                match v.split_once(':') {
                    Some((h, t)) => hosts.push((
                        h.to_ascii_lowercase().into_bytes().into(),
                        t.to_ascii_lowercase().into_bytes().into(),
                    )),
                    None => default = v.to_ascii_lowercase().into_bytes().into(),
                }
            }
            entries.push(Entry {
                key: key.into(),
                name: name.as_bytes().into(),
                default,
                hosts,
            });
        }
        Self::from_entries(entries)
    }

    /// Read an `API_SET_NAMESPACE` (version 6): the bytes of the schema DLL's `.apiset`
    /// section, every offset relative to their start. Untrusted input: every failure is an
    /// [`Error`]. The hash table is not needed (the map is sorted) and not read.
    pub fn from_namespace(ns: &[u8]) -> Result<Self> {
        let version = u32_at(ns, 0, "api-set namespace")?;
        if version != VERSION {
            return Err(Error::Unsupported(
                "api-set namespace version (only 6 is read)",
            ));
        }
        let count = u32_at(ns, 12, "api-set namespace")? as usize;
        let entry_off = u32_at(ns, 16, "api-set namespace")? as usize;
        if count > MAX_ENTRIES {
            return Err(Error::Limit("api-set entries"));
        }
        let mut entries = Vec::new();
        let (mut budget, mut values) = (MAX_DECODED, 0usize);
        for i in 0..count {
            let e = entry_off
                .checked_add(i * 24)
                .ok_or(Error::Truncated("api-set entry"))?;
            let f = |k: usize| {
                u32_at(
                    ns,
                    e.checked_add(k).ok_or(Error::Truncated("api-set entry"))?,
                    "api-set entry",
                )
            };
            let (name_off, name_len, hashed_len) = (f(4)?, f(8)?, f(12)?);
            let (value_off, value_count) = (f(16)? as usize, f(20)? as usize);
            let name = wide_at(ns, name_off, name_len, "api-set entry name", &mut budget)?;
            if hashed_len % 2 != 0 || hashed_len > name_len {
                return Err(Error::Malformed("api-set hashed length"));
            }
            let key: Box<[u8]> = name[..hashed_len as usize / 2].into();
            values += value_count;
            if value_count > MAX_VALUES || values > MAX_TOTAL_VALUES {
                return Err(Error::Limit("api-set values"));
            }
            let mut default: Box<[u8]> = Box::default();
            let mut hosts = Vec::new();
            for j in 0..value_count {
                let v = value_off
                    .checked_add(j * 20)
                    .ok_or(Error::Truncated("api-set value"))?;
                let g = |k: usize| {
                    u32_at(
                        ns,
                        v.checked_add(k).ok_or(Error::Truncated("api-set value"))?,
                        "api-set value",
                    )
                };
                let host = wide_at(ns, g(4)?, g(8)?, "api-set value host", &mut budget)?;
                let target = wide_at(ns, g(12)?, g(16)?, "api-set value target", &mut budget)?;
                if host.is_empty() {
                    default = target;
                } else {
                    hosts.push((host, target));
                }
            }
            entries.push(Entry {
                name,
                key,
                default,
                hosts,
            });
        }
        Self::from_entries(entries)
    }

    /// Read the schema from a schema DLL as stored on disk ([`SCHEMA_DLL`]): its `.apiset`
    /// section, as [`Self::from_namespace`] reads it.
    pub fn from_schema_dll(dll: &[u8]) -> Result<Self> {
        let pe = crate::Pe::parse(dll)?;
        let s = pe
            .sections()
            .iter()
            .find(|s| s.name_str() == SECTION)
            .ok_or(Error::Malformed(
                "no .apiset section in the api-set schema DLL",
            ))?;
        let (ptr, avail) = pe.raw_extent(s);
        let len = avail.min(s.mapped_size() as usize);
        let ns = dll
            .get(ptr..ptr.saturating_add(len))
            .ok_or(Error::Truncated(".apiset section"))?;
        Self::from_namespace(ns)
    }

    /// The map as an `API_SET_NAMESPACE` (version 6), the layout [`Self::from_namespace`]
    /// reads, with the hash table Windows' loader searches.
    pub fn to_namespace(&self) -> Vec<u8> {
        let n = self.entries.len();
        let nvalues: usize = self.entries.iter().map(|e| 1 + e.hosts.len()).sum();
        let entry_off = 28;
        let hash_off = entry_off + n * 24;
        let value_off = hash_off + n * 8;
        let mut strings = value_off + nvalues * 20;
        let mut head = vec![0u8; strings];
        let mut text = Vec::new();
        let mut put = |s: &[u8]| -> (u32, u32) {
            let off = strings;
            for &c in s {
                text.extend_from_slice(&u16::from(c).to_le_bytes());
            }
            strings += s.len() * 2;
            (off as u32, (s.len() * 2) as u32)
        };
        let w =
            |b: &mut [u8], off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        let mut hashes = Vec::with_capacity(n);
        let mut v = value_off;
        for (i, e) in self.entries.iter().enumerate() {
            let at = entry_off + i * 24;
            let (no, nl) = put(&e.name);
            w(&mut head, at + 4, no);
            w(&mut head, at + 8, nl);
            w(&mut head, at + 12, (e.key.len() * 2) as u32);
            w(&mut head, at + 16, v as u32);
            w(&mut head, at + 20, (1 + e.hosts.len()) as u32);
            let values = std::iter::once((&[][..], &*e.default))
                .chain(e.hosts.iter().map(|(h, t)| (&**h, &**t)));
            for (host, target) in values {
                let (ho, hl) = put(host);
                let (to, tl) = put(target);
                for (k, x) in [(4, ho), (8, hl), (12, to), (16, tl)] {
                    w(&mut head, v + k, x);
                }
                v += 20;
            }
            hashes.push((hash(&e.key), i as u32));
        }
        hashes.sort_unstable();
        for (i, (h, idx)) in hashes.into_iter().enumerate() {
            w(&mut head, hash_off + i * 8, h);
            w(&mut head, hash_off + i * 8 + 4, idx);
        }
        head.extend_from_slice(&text);
        let size = head.len() as u32;
        for (k, x) in [
            (0, VERSION),
            (4, size),
            (12, n as u32),
            (16, entry_off as u32),
            (20, hash_off as u32),
            (24, HASH_FACTOR),
        ] {
            w(&mut head, k, x);
        }
        head
    }

    /// A minimal schema DLL (PE32+ or PE32, one `.apiset` section holding
    /// [`Self::to_namespace`]) that [`Self::from_schema_dll`] reads back: for tests and tools
    /// that need an engine-shaped tree without an engine.
    pub fn to_schema_dll(&self, kind64: bool) -> Vec<u8> {
        let ns = self.to_namespace();
        let (lfanew, raw_ptr) = (0x40usize, 0x200usize);
        let opt_size: usize = if kind64 { 112 + 16 * 8 } else { 96 + 16 * 8 };
        let raw_size = ns.len().div_ceil(0x200) * 0x200;
        let mut b = vec![0u8; raw_ptr + raw_size];
        let w16 =
            |b: &mut [u8], off: usize, v: u16| b[off..off + 2].copy_from_slice(&v.to_le_bytes());
        let w32 =
            |b: &mut [u8], off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        b[..2].copy_from_slice(b"MZ");
        w32(&mut b, 0x3c, lfanew as u32);
        b[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
        let fh = lfanew + 4;
        w16(&mut b, fh, if kind64 { 0x8664 } else { 0x14c });
        w16(&mut b, fh + 2, 1);
        w16(&mut b, fh + 16, opt_size as u16);
        w16(&mut b, fh + 18, 0x2002 | if kind64 { 0x20 } else { 0x100 });
        let o = fh + 20;
        w16(&mut b, o, if kind64 { 0x20b } else { 0x10b });
        if kind64 {
            b[o + 24..o + 32].copy_from_slice(&0x1_8000_0000u64.to_le_bytes());
        } else {
            w32(&mut b, o + 28, 0x1000_0000);
        }
        w32(&mut b, o + 32, 0x1000);
        w32(&mut b, o + 36, 0x200);
        w32(
            &mut b,
            o + 56,
            0x1000 + (ns.len() as u32).div_ceil(0x1000).max(1) * 0x1000,
        );
        w32(&mut b, o + 60, 0x200);
        w16(&mut b, o + 68, 3);
        w32(&mut b, o + if kind64 { 108 } else { 92 }, 16);
        let st = o + opt_size;
        b[st..st + SECTION.len()].copy_from_slice(SECTION);
        w32(&mut b, st + 8, ns.len().max(1) as u32);
        w32(&mut b, st + 12, 0x1000);
        w32(&mut b, st + 16, raw_size as u32);
        w32(&mut b, st + 20, raw_ptr as u32);
        w32(&mut b, st + 36, 0x4000_0040);
        b[raw_ptr..raw_ptr + ns.len()].copy_from_slice(&ns);
        b
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Resolve `name` (e.g. `api-ms-win-core-file-l1-2-0.dll`) imported by `host` (the importer's
    /// lower-case base name, used for per-host overrides).
    pub fn resolve(&self, name: &[u8], host: &[u8]) -> ApiSet<'_> {
        let Some(key) = key_of(name) else {
            return ApiSet::NotApiSet;
        };
        let mut buf = [0u8; 256];
        let Some(key) = crate::read::lower_into(key, &mut buf) else {
            return ApiSet::Missing;
        };
        let Ok(i) = self.entries.binary_search_by(|e| (*e.key).cmp(key)) else {
            return ApiSet::Missing;
        };
        let e = &self.entries[i];
        let t = e
            .hosts
            .iter()
            .find(|(h, _)| h.eq_ignore_ascii_case(host))
            .map(|(_, t)| t)
            .unwrap_or(&e.default);
        if t.is_empty() {
            ApiSet::NoHost
        } else {
            ApiSet::Target(t)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic schema (our own entries, in the shapes a real one has: a plain set, a set
    /// with a host override, a set with no host).
    const SYNTHETIC: &str = "\
        # synthetic test schema\n\
        apiset api-ms-win-core-libraryloader-l1-2-2 = kernelbase.dll\n\
        apiset api-ms-win-test-host-l1-1-0 = kernelbase.dll kernelbase.dll:kernel32.dll\n\
        apiset ext-ms-win-test-nohost-l1-1-0 =\n";

    fn check(m: &ApiSetMap) {
        assert_eq!(m.len(), 3);
        assert_eq!(
            m.resolve(b"api-ms-win-core-libraryloader-l1-2-0.dll", b"x.dll"),
            ApiSet::Target(b"kernelbase.dll")
        );
        // the minor version is not part of the key; case is ignored
        assert_eq!(
            m.resolve(b"API-MS-WIN-CORE-LIBRARYLOADER-L1-2-9.DLL", b"x.dll"),
            ApiSet::Target(b"kernelbase.dll")
        );
        assert_eq!(
            m.resolve(b"api-ms-win-core-nonexistent-l1-1-0.dll", b"x.dll"),
            ApiSet::Missing
        );
        assert_eq!(m.resolve(b"kernel32.dll", b"x.dll"), ApiSet::NotApiSet);
        assert_eq!(
            m.resolve(b"ext-ms-win-test-nohost-l1-1-0.dll", b"x.dll"),
            ApiSet::NoHost
        );
        assert_eq!(
            m.resolve(b"api-ms-win-test-host-l1-1-0.dll", b"app.exe"),
            ApiSet::Target(b"kernelbase.dll")
        );
        assert_eq!(
            m.resolve(b"api-ms-win-test-host-l1-1-0.dll", b"KERNELBASE.DLL"),
            ApiSet::Target(b"kernel32.dll")
        );
    }

    #[test]
    fn text_schema_parses_and_resolves() {
        check(&ApiSetMap::parse(SYNTHETIC).unwrap());
        assert!(ApiSetMap::parse("bogus = x\n").is_err());
        assert!(ApiSetMap::parse("api-a-l1-1-0 = x\napi-a-l1-1-1 = y\n").is_err());
    }

    /// The text map written as a version 6 namespace inside a schema DLL reads back the same.
    #[test]
    fn schema_dll_round_trips() {
        let m = ApiSetMap::parse(SYNTHETIC).unwrap();
        for kind64 in [true, false] {
            let dll = m.to_schema_dll(kind64);
            let pe = crate::Pe::parse(&dll).unwrap();
            assert_eq!(pe.is_64(), kind64);
            assert!(pe.is_dll());
            check(&ApiSetMap::from_schema_dll(&dll).unwrap());
        }
        let ns = m.to_namespace();
        assert_eq!(u32_at(&ns, 0, "t"), Ok(VERSION));
        assert_eq!(u32_at(&ns, 4, "t"), Ok(ns.len() as u32));
        check(&ApiSetMap::from_namespace(&ns).unwrap());
        // the hash table is sorted and names every entry once
        let base = u32_at(&ns, 20, "t").unwrap() as usize;
        let hashes: Vec<(u32, u32)> = (0..3)
            .map(|i| {
                let at = base + i * 8;
                (
                    u32_at(&ns, at, "t").unwrap(),
                    u32_at(&ns, at + 4, "t").unwrap(),
                )
            })
            .collect();
        assert!(hashes.windows(2).all(|w| w[0].0 <= w[1].0));
        let mut idx: Vec<u32> = hashes.iter().map(|h| h.1).collect();
        idx.sort_unstable();
        assert_eq!(idx, [0, 1, 2]);
    }

    #[test]
    fn bad_schemas_are_errors() {
        let m = ApiSetMap::parse(SYNTHETIC).unwrap();
        let ns = m.to_namespace();
        let mut v2 = ns.clone();
        v2[0] = 2;
        assert!(matches!(
            ApiSetMap::from_namespace(&v2),
            Err(Error::Unsupported(_))
        ));
        let mut big = ns.clone();
        big[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            ApiSetMap::from_namespace(&big),
            Err(Error::Limit(_))
        ));
        let mut far = ns.clone();
        far[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(ApiSetMap::from_namespace(&far).is_err());
        // a schema DLL without an .apiset section
        let mut dll = m.to_schema_dll(true);
        let st = 0x40 + 24 + 112 + 16 * 8;
        dll[st..st + 7].copy_from_slice(b".rdata\0");
        assert!(ApiSetMap::from_schema_dll(&dll).is_err());
        assert!(ApiSetMap::from_schema_dll(b"MZ").is_err());
        // every truncation and many single-byte changes give an error or a map, never a panic
        for cut in 0..ns.len() {
            let _ = ApiSetMap::from_namespace(&ns[..cut]);
        }
        for i in 0..ns.len() {
            for x in [0u8, 0x7f, 0xff] {
                let mut b = ns.clone();
                b[i] = x;
                let _ = ApiSetMap::from_namespace(&b);
            }
        }
    }
}
