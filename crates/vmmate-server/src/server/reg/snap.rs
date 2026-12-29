// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The hive snapshot (docs/designs/vmmate-server.md "Hive
//! snapshot"): a read-only binary image of what loading a base's three hive texts produces,
//! keyed by the sha256 of those texts, with an index of its strings. The server maps it
//! `MAP_SHARED` read-only. A parse of the environment's own hives (which differ from the base's)
//! takes every name and datum the snapshot holds from the mapping ([`Snap::find_u16`],
//! byte-compared); hives equal to the snapshot's texts are rebuilt from its records without a
//! parse. Shared strings stay in the mapping (clean file pages: one copy for every environment of
//! the base, outside each process's footprint) until a key or value is written, which gives it an
//! owned copy ([`Sh`]). LGPL like the rest of the port: it records and rebuilds `reg.rs`'s state.
//!
//! Trust: the file is written only by the controller (outside the environment's sandbox,
//! from the output of `vmmate-server --hive-snapshot`, run sandboxed) into its own cache, and
//! the environment reads it through a read-only profile rule. The server still trusts nothing
//! in it: [`Snap::open`] checks the size, the header and every record's bounds and links before
//! anything is used (the whole-file sha256 only the builder and the tests check: it guards
//! against accidents, not forgery, and costs ~1.2 ms a start); a rebuild also checks name order and is
//! done only when the hive key is the sha256 of the hive files the server would otherwise parse
//! (the guest can write those); shared strings are equal bytes by construction. What the
//! checks cannot prove is that a structurally valid image's records are the parse of the texts
//! its key names: a rebuild trusts the cache's integrity (only the controller can write it,
//! and it stores only images the builder verified). A file truncated or rewritten in place
//! while mapped (no environment can; the controller only renames and unlinks) would fault or
//! change under the server.
//!
//! Format v1 (little endian; every offset relative to the file start):
//! - header (`HDR` bytes): magic, version, sizes, the hive key, the casemap's sha256, the
//!   file's sha256 (computed with this field zeroed), the prefix type, record counts and the
//!   area offsets, per hive file the range of its key records, the string index's place and
//!   size, and the hive files' lengths;
//! - key records (`KREC` bytes each). Each file's range starts with its base key's pseudo
//!   record (the key the file loads into: its values, flags and children after the load), then
//!   one record per key the load created, in creation order. Parents come before children;
//!   subkey and value lists are stored in their final (sorted) order;
//! - value records (`VREC` bytes), the subkey index table (u32), the string area: names
//!   (UTF-16, 2-aligned) and value data, deduplicated; then the string index (`SLOT`-byte
//!   slots, open addressing: hash, offset, length | `WIDE`).

use super::{KeyId, PrefixType, Reg, Value};
use std::ptr::NonNull;
use std::sync::Arc;

// ---- shared-or-owned slices ----

/// A slice that either points into a mapped snapshot (never unmapped: `'static`) or owns a
/// heap copy. 16 bytes like the `Box<[T]>` it replaces; `Option<Sh<T>>` too (non-null niche).
/// Never written in place: a change replaces the whole slice with an owned one (copy on write).
pub struct Sh<T: Copy + 'static> {
    ptr: NonNull<T>,
    len: u32,
    owned: bool,
}

// SAFETY: an owned Sh is a Box<[T]>; a shared one is an immutable 'static slice.
unsafe impl<T: Copy + Send + 'static> Send for Sh<T> {}
// SAFETY: as above; no interior mutability.
unsafe impl<T: Copy + Sync + 'static> Sync for Sh<T> {}

impl<T: Copy + 'static> Sh<T> {
    /// A slice of a snapshot mapping (which lives as long as the process).
    pub fn shared(s: &'static [T]) -> Sh<T> {
        Sh {
            // SAFETY: a slice's pointer is never null.
            ptr: unsafe { NonNull::new_unchecked(s.as_ptr() as *mut T) },
            len: u32::try_from(s.len()).expect("slice under 4 G elements"),
            owned: false,
        }
    }
    fn from_box(b: Box<[T]>) -> Sh<T> {
        let len = u32::try_from(b.len()).expect("slice under 4 G elements");
        let p = Box::into_raw(b) as *mut T;
        Sh {
            // SAFETY: Box::into_raw never returns null.
            ptr: unsafe { NonNull::new_unchecked(p) },
            len,
            owned: true,
        }
    }
    /// Whether this slice lies in a snapshot mapping.
    pub fn is_shared(&self) -> bool {
        !self.owned
    }
}

impl<T: Copy + 'static> std::ops::Deref for Sh<T> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        // SAFETY: ptr/len describe a live boxed slice (owned) or a 'static mapping (shared).
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl<T: Copy + 'static> Drop for Sh<T> {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: made by Box::into_raw in from_box, freed once.
            unsafe {
                drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                    self.ptr.as_ptr(),
                    self.len as usize,
                )))
            };
        }
    }
}

impl<T: Copy + 'static> Clone for Sh<T> {
    fn clone(&self) -> Sh<T> {
        if self.owned {
            Sh::from_box(Box::from(&**self))
        } else {
            Sh { ..*self }
        }
    }
}

impl<T: Copy + 'static> Default for Sh<T> {
    fn default() -> Sh<T> {
        Sh::from_box(Box::new([]))
    }
}

impl<T: Copy + 'static> From<Vec<T>> for Sh<T> {
    fn from(v: Vec<T>) -> Sh<T> {
        Sh::from_box(v.into_boxed_slice())
    }
}

impl<T: Copy + 'static> From<&[T]> for Sh<T> {
    fn from(v: &[T]) -> Sh<T> {
        Sh::from_box(Box::from(v))
    }
}

impl<T: Copy + std::fmt::Debug + 'static> std::fmt::Debug for Sh<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (**self).fmt(f)
    }
}

impl<T: Copy + PartialEq + 'static> PartialEq for Sh<T> {
    fn eq(&self, o: &Sh<T>) -> bool {
        **self == **o
    }
}

pub use super::super::host::Sha256;

pub fn sha256(d: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(d);
    h.finish()
}

/// The hive files, in load order.
pub const HIVES: [&str; 3] = ["system.reg", "userdef.reg", "user.reg"];
/// The hive key's domain prefix (format of the key, not of the snapshot).
const KEY_DOMAIN: &[u8] = b"vmmate hive key v1\0";
/// A missing hive file's length in a snapshot's header.
pub const ABSENT: u64 = u64::MAX;
/// Hive files larger than this are never snapshotted (nor hashed).
pub const MAX_HIVE: u64 = 256 << 20;

/// The hive key: sha256 over a domain prefix and, per file in [`HIVES`] order, a presence
/// byte (0 absent, 1 present) followed for a present file by the sha256 of its bytes. The
/// controller computes the same (crates/vmmate `hivesnap.rs`).
pub fn hive_key(texts: [Option<&[u8]>; 3]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(KEY_DOMAIN);
    for t in texts {
        match t {
            Some(t) => {
                h.update(&[1]);
                h.update(&sha256(t));
            }
            None => h.update(&[0]),
        }
    }
    h.finish()
}

/// [`hive_key`] of the files in `dir`, read in 64 KiB pieces (no copy of the texts is kept).
/// None when a file cannot be read or is not a regular file of at most [`MAX_HIVE`] bytes.
pub fn hive_key_of_dir(dir: &std::path::Path, lens: Option<[u64; 3]>) -> Option<[u8; 32]> {
    use std::io::Read;
    // files of other lengths have another key: no need to read them
    if let Some(lens) = lens {
        for (name, want) in HIVES.iter().zip(lens) {
            let got = match std::fs::metadata(dir.join(name)) {
                Ok(m) => m.len(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => ABSENT,
                Err(_) => return None,
            };
            if got != want {
                return None;
            }
        }
    }
    let mut h = Sha256::new();
    h.update(KEY_DOMAIN);
    let mut buf = vec![0u8; 64 << 10];
    for name in HIVES {
        let mut f = match std::fs::File::open(dir.join(name)) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                h.update(&[0]);
                continue;
            }
            Err(_) => return None,
        };
        let meta = f.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_HIVE {
            return None;
        }
        let mut file = Sha256::new();
        let mut n = 0u64;
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(k) => {
                    n += k as u64;
                    if n > MAX_HIVE {
                        return None;
                    }
                    file.update(&buf[..k]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
        h.update(&[1]);
        h.update(&file.finish());
    }
    Some(h.finish())
}

/// The casemap's sha256 (its u16 entries, little endian).
pub fn casemap_sha(casemap: &[u16]) -> [u8; 32] {
    let mut h = Sha256::new();
    for c in casemap.chunks(4096) {
        let b: Vec<u8> = c.iter().flat_map(|x| x.to_le_bytes()).collect();
        h.update(&b);
    }
    h.finish()
}

// ---- format ----

const MAGIC: &[u8; 4] = b"MVHS";
pub const VERSION: u32 = 1;
/// What the hive load builds: bumped with every change of `reg.rs`'s loading (`load_keys` and
/// what it calls, `init_registry_from`) that can change the registry a text gives. A snapshot
/// made by another parser is refused; the controller also names the file after the engine's
/// `vmmate-server` binary, so two engines never share one.
pub const PARSE_VERSION: u32 = 1;
const HDR: usize = 224;
const KREC: usize = 56;
const VREC: usize = 20;
const NONE: u32 = u32::MAX;
/// Longest key name a parse makes (an `NtCreateKey` name is at most 65534 bytes).
const MAX_KEY_NAME: usize = 32767;
/// Snapshots larger than this are refused.
const MAX_FILE: u64 = 1 << 30;
/// The key flags a loaded key can carry.
const LOAD_FLAGS: u32 = super::KEY_DIRTY | super::KEY_SYMLINK;

// header offsets
const H_MAGIC: usize = 0;
const H_VERSION: usize = 4;
const H_HDR: usize = 8;
const H_LEN: usize = 16;
const H_KEY: usize = 24;
const H_CASEMAP: usize = 56;
const H_SHA: usize = 88;
const H_PREFIX: usize = 120;
const H_NKEYS: usize = 124;
const H_NVALS: usize = 128;
const H_NSUBS: usize = 132;
const H_KEYS: usize = 136;
const H_VALS: usize = 140;
const H_SUBS: usize = 144;
const H_STRS: usize = 148;
const H_STRS_LEN: usize = 152;
const H_FILES: usize = 156; // 3 x (first record, record count)
const H_INDEX: usize = 180;
const H_NSLOTS: usize = 184;
/// [`PARSE_VERSION`] of the builder.
const H_PARSE: usize = 188;
/// Zero: bytes 192..196 and 220..224 are reserved.
const H_RESERVED: usize = 192;
/// The hive files' lengths (u64 each, `u64::MAX` when absent): a cheap first check of the key.
const H_LENS: usize = 196;
/// String index slot: hash, string offset, length in bytes | `WIDE` (an empty slot: offset
/// `NONE`).
const SLOT: usize = 12;
const WIDE: u32 = 1 << 31;
/// Probes before a lookup gives up (the builder's table is at most half full).
const MAX_PROBES: usize = 32;
/// Largest index accepted.
const MAX_SLOTS: u32 = 1 << 24;

// key record offsets
const K_MODIF: usize = 0;
const K_NAME: usize = 8;
const K_NAME_LEN: usize = 12;
const K_PARENT: usize = 16;
const K_FLAGS: usize = 20;
const K_CLASS: usize = 24;
const K_CLASS_LEN: usize = 28;
const K_VFIRST: usize = 32;
const K_VCOUNT: usize = 36;
const K_SFIRST: usize = 40;
const K_SCOUNT: usize = 44;
const K_WOW: usize = 48;
const K_FLAGS_BEFORE: usize = 52;

// value record offsets
const V_NAME: usize = 0;
const V_NAME_LEN: usize = 4;
const V_TYPE: usize = 8;
const V_DATA: usize = 12;
const V_DATA_LEN: usize = 16;

fn g32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn g64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn prefix_num(p: PrefixType) -> u32 {
    match p {
        PrefixType::Unknown => 0,
        PrefixType::B32 => 1,
        PrefixType::B64 => 2,
    }
}

/// A mapped file's identity: device, inode, size, change time (s, ns).
type FileId = (u64, u64, u64, i64, i64);
/// A value record: name, type, data (None when empty).
pub type VRec = (&'static [u16], u32, Option<&'static [u8]>);

/// A validated snapshot: the whole mapped (or, for the builder's own check, leaked) file.
pub struct Snap {
    b: &'static [u8],
    keys: usize,
    vals: usize,
    subs: usize,
    strs: usize,
    strs_len: usize,
    index: usize,
    nslots: usize,
    pub nkeys: u32,
    pub prefix_type: PrefixType,
    pub hive_key: [u8; 32],
    /// the hive files' lengths (u64::MAX: absent)
    pub lens: [u64; 3],
    pub casemap_sha: [u8; 32],
    /// per hive file: (first record, record count); count 0 for none
    pub files: [(u32, u32); 3],
}

/// One key record, decoded.
pub struct KRec {
    pub modif: i64,
    pub name: &'static [u16],
    pub parent: u32,
    pub flags: u32,
    pub flags_before: u32,
    pub class: Option<&'static [u16]>,
    pub vfirst: u32,
    pub vcount: u32,
    pub sfirst: u32,
    pub scount: u32,
    pub wow: u32,
}

impl Snap {
    /// Map `path` read-only and validate it (None, with the reason, when it cannot be used).
    /// The mapping is never unmapped: key and value slices point into it for the life of the
    /// process. Mappings of the same file (device, inode, size, change time) are reused.
    pub fn open(path: &std::path::Path) -> Result<&'static Snap, String> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::io::AsRawFd;
        use std::sync::Mutex;
        static OPEN: Mutex<Vec<(FileId, &'static Snap)>> = Mutex::new(Vec::new());
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| "bad path")?;
        // SAFETY: plain open of a NUL-terminated path; the fd is owned by `f` below.
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(format!("open: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: fd was just opened and is owned by f from here.
        let f = unsafe { <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(fd) };
        let m = f.metadata().map_err(|e| format!("stat: {e}"))?;
        if !m.is_file() {
            return Err("not a regular file".into());
        }
        // SAFETY: getuid has no preconditions.
        if m.uid() != unsafe { libc::getuid() } || m.mode() & 0o022 != 0 {
            return Err("not owned by this user, or writable by others".into());
        }
        let len = m.len();
        if len < HDR as u64 || len > MAX_FILE {
            return Err(format!("size {len}"));
        }
        let id = (m.dev(), m.ino(), len, m.ctime(), m.ctime_nsec());
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, s)) = open.iter().find(|(k, _)| *k == id) {
            return Ok(s);
        }
        // SAFETY: a read-only shared mapping of `len` bytes of a regular file we opened.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                libc::PROT_READ,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(format!("mmap: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: the mapping is `len` readable bytes and is never unmapped (on success).
        let b: &'static [u8] = unsafe { std::slice::from_raw_parts(p.cast(), len as usize) };
        match Snap::validate_with(b, false) {
            Ok(s) => {
                let s: &'static Snap = Box::leak(Box::new(s));
                open.push((id, s));
                Ok(s)
            }
            Err(e) => {
                // SAFETY: nothing refers to the mapping (validation failed).
                unsafe { libc::munmap(p, len as usize) };
                Err(e)
            }
        }
    }

    /// Validate an image (bounds first, then the file's sha256, then every record).
    pub fn validate(b: &'static [u8]) -> Result<Snap, String> {
        Snap::validate_with(b, true)
    }

    /// [`Snap::validate`], with or without the file's sha256. The server's own open skips it
    /// (about 1.2 ms for a 2.9 MiB image at every start): the controller writes the file whole
    /// and renames it into place, and every structural check below runs either way, so a
    /// damaged image is refused or at worst shares nothing, never read out of bounds.
    fn validate_with(b: &'static [u8], checksum: bool) -> Result<Snap, String> {
        if b.len() < HDR || &b[H_MAGIC..H_MAGIC + 4] != MAGIC {
            return Err("not a hive snapshot".into());
        }
        if g32(b, H_VERSION) != VERSION {
            return Err(format!("version {}", g32(b, H_VERSION)));
        }
        if g32(b, H_HDR) as usize != HDR || g64(b, H_LEN) != b.len() as u64 {
            return Err("header size or file length".into());
        }
        // the file's own hash (with the hash field zeroed): catches corruption
        if checksum && !Snap::checksum_ok(b) {
            return Err("checksum".into());
        }
        // reserved header bytes are zero (room for later fields)
        if b[H_RESERVED..H_LENS].iter().any(|&x| x != 0)
            || b[H_LENS + 24..HDR].iter().any(|&x| x != 0)
        {
            return Err("reserved header bytes".into());
        }
        if g32(b, H_PARSE) != PARSE_VERSION {
            return Err(format!("made by parser {}", g32(b, H_PARSE)));
        }
        let prefix_type = match g32(b, H_PREFIX) {
            0 => PrefixType::Unknown,
            1 => PrefixType::B32,
            2 => PrefixType::B64,
            _ => return Err("prefix type".into()),
        };
        let (nkeys, nvals, nsubs) = (g32(b, H_NKEYS), g32(b, H_NVALS), g32(b, H_NSUBS));
        let area = |off: usize, n: u64, size: u64| -> Result<usize, String> {
            let o = g32(b, off) as u64;
            let end = n.checked_mul(size).and_then(|s| s.checked_add(o));
            match end {
                Some(e) if o >= HDR as u64 && e <= b.len() as u64 && o.is_multiple_of(4) => {
                    Ok(o as usize)
                }
                _ => Err("area bounds".into()),
            }
        };
        let keys = area(H_KEYS, nkeys as u64, KREC as u64)?;
        let vals = area(H_VALS, nvals as u64, VREC as u64)?;
        let subs = area(H_SUBS, nsubs as u64, 4)?;
        let strs_len = g32(b, H_STRS_LEN) as u64;
        let strs = area(H_STRS, strs_len, 1)?;
        let nslots = g32(b, H_NSLOTS);
        if !nslots.is_power_of_two() || nslots > MAX_SLOTS {
            return Err("index size".into());
        }
        let index = area(H_INDEX, nslots as u64, SLOT as u64)?;
        // the areas follow each other without overlap
        let order = [
            (keys, nkeys as usize * KREC),
            (vals, nvals as usize * VREC),
            (subs, nsubs as usize * 4),
            (strs, strs_len as usize),
            (index, nslots as usize * SLOT),
        ];
        let mut at = HDR;
        for (o, n) in order {
            if o < at {
                return Err("areas overlap".into());
            }
            at = o + n;
        }
        let mut files = [(0u32, 0u32); 3];
        let mut next = 0u32;
        for (i, f) in files.iter_mut().enumerate() {
            let (first, count) = (g32(b, H_FILES + i * 8), g32(b, H_FILES + i * 8 + 4));
            // each file's range starts where the previous one ended and holds its base record
            if first != next || count == 0 || first.checked_add(count).is_none_or(|e| e > nkeys) {
                return Err("file ranges".into());
            }
            next = first + count;
            *f = (first, count);
        }
        if next != nkeys {
            return Err("file ranges".into());
        }
        let s = Snap {
            b,
            keys,
            vals,
            subs,
            strs,
            strs_len: strs_len as usize,
            index,
            nslots: nslots as usize,
            nkeys,
            prefix_type,
            hive_key: b[H_KEY..H_KEY + 32].try_into().unwrap(),
            lens: [g64(b, H_LENS), g64(b, H_LENS + 8), g64(b, H_LENS + 16)],
            casemap_sha: b[H_CASEMAP..H_CASEMAP + 32].try_into().unwrap(),
            files,
        };
        s.check_records(nvals, nsubs)?;
        Ok(s)
    }

    /// The snapshot's copy of `bytes` (a name when `wide`, else value data), found through the
    /// string index and compared byte for byte: whatever the index says, only equal bytes are
    /// returned, so a parse that takes its strings from here builds exactly what it would
    /// build with its own copies.
    fn find(&self, wide: bool, bytes: &[u8]) -> Option<&'static [u8]> {
        let h = str_hash(wide, bytes);
        let want = bytes.len() as u32 | if wide { WIDE } else { 0 };
        let mask = self.nslots - 1;
        let mut i = h as usize & mask;
        for _ in 0..MAX_PROBES.min(self.nslots) {
            let slot = &self.b[self.index + i * SLOT..][..SLOT];
            let off = g32(slot, 4);
            if off == NONE {
                return None;
            }
            if g32(slot, 0) == h && g32(slot, 8) == want {
                let s = self.u8s(off, bytes.len() as u32)?;
                if s == bytes && (!wide || off.is_multiple_of(2)) {
                    return Some(s);
                }
            }
            i = (i + 1) & mask;
        }
        None
    }

    /// [`Snap::find`] for a name.
    pub fn find_u16(&self, s: &[u16]) -> Option<&'static [u16]> {
        // SAFETY: a u16 slice viewed as its bytes (the host is little endian, like the file).
        let bytes = unsafe { std::slice::from_raw_parts(s.as_ptr().cast::<u8>(), s.len() * 2) };
        let f = self.find(true, bytes)?;
        let off = (f.as_ptr() as usize - (self.b.as_ptr() as usize + self.strs)) as u32;
        self.u16s(off, s.len() as u32)
    }

    /// [`Snap::find`] for value data.
    pub fn find_u8(&self, d: &[u8]) -> Option<&'static [u8]> {
        self.find(false, d)
    }

    fn checksum_ok(b: &[u8]) -> bool {
        let mut h = Sha256::new();
        h.update(&b[..H_SHA]);
        h.update(&[0u8; 32]);
        h.update(&b[H_SHA + 32..]);
        h.finish()[..] == b[H_SHA..H_SHA + 32]
    }

    /// A UTF-16 string of the string area (2-aligned, in bounds).
    fn u16s(&self, off: u32, len: u32) -> Option<&'static [u16]> {
        let (off, len) = (off as usize, len as usize);
        let end = off.checked_add(len.checked_mul(2)?)?;
        if off % 2 != 0 || end > self.strs_len {
            return None;
        }
        let bytes = &self.b[self.strs + off..self.strs + end];
        if !(bytes.as_ptr() as usize).is_multiple_of(2) {
            return None;
        }
        // SAFETY: in bounds of the 'static image, 2-aligned, any bit pattern is a u16; the
        // image is never written (read-only mapping, or a leaked buffer nobody mutates).
        Some(unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast(), len) })
    }

    fn u8s(&self, off: u32, len: u32) -> Option<&'static [u8]> {
        let (off, len) = (off as usize, len as usize);
        let end = off.checked_add(len)?;
        if end > self.strs_len {
            return None;
        }
        Some(&self.b[self.strs + off..self.strs + end])
    }

    /// Key record `i` (< nkeys, checked by the caller), its strings bounds-checked.
    fn krec_raw(&self, i: u32) -> Option<KRec> {
        let r = &self.b[self.keys + i as usize * KREC..][..KREC];
        let class_len = g32(r, K_CLASS_LEN);
        Some(KRec {
            modif: g64(r, K_MODIF) as i64,
            name: self.u16s(g32(r, K_NAME), g32(r, K_NAME_LEN))?,
            parent: g32(r, K_PARENT),
            flags: g32(r, K_FLAGS),
            flags_before: g32(r, K_FLAGS_BEFORE),
            class: if class_len == NONE {
                None
            } else {
                Some(self.u16s(g32(r, K_CLASS), class_len)?)
            },
            vfirst: g32(r, K_VFIRST),
            vcount: g32(r, K_VCOUNT),
            sfirst: g32(r, K_SFIRST),
            scount: g32(r, K_SCOUNT),
            wow: g32(r, K_WOW),
        })
    }

    /// Key record `i` of a validated snapshot.
    pub fn krec(&self, i: u32) -> KRec {
        self.krec_raw(i).expect("validated record")
    }

    /// Value record `i` of a validated snapshot: (name, type, data or None when empty).
    pub fn vrec(&self, i: u32) -> VRec {
        self.vrec_raw(i).expect("validated value")
    }

    fn vrec_raw(&self, i: u32) -> Option<VRec> {
        let r = &self.b[self.vals + i as usize * VREC..][..VREC];
        let name = self.u16s(g32(r, V_NAME), g32(r, V_NAME_LEN))?;
        let dl = g32(r, V_DATA_LEN);
        let data = if dl == 0 {
            None
        } else {
            Some(self.u8s(g32(r, V_DATA), dl)?)
        };
        Some((name, g32(r, V_TYPE), data))
    }

    /// Subkey table entry `i` of a validated snapshot.
    pub fn sub(&self, i: u32) -> u32 {
        g32(self.b, self.subs + i as usize * 4)
    }

    /// Every record in bounds; per file a tree: the base record first, every other record's
    /// parent earlier in the same file, and each record listed exactly once, in its parent's
    /// subkey list; value and subkey ranges disjoint and in bounds; the Wow6432Node link one
    /// of the key's subkeys. (Name order is checked by the loader, which has the casemap.)
    fn check_records(&self, nvals: u32, nsubs: u32) -> Result<(), String> {
        let bad = |what: &str, i: u32| Err(format!("record {i}: {what}"));
        let mut vnext = 0u32;
        let mut snext = 0u32;
        let mut listed = vec![false; self.nkeys as usize];
        for &(first, count) in &self.files {
            for i in first..first + count {
                let Some(k) = self.krec_raw(i) else {
                    return bad("string bounds", i);
                };
                let base = i == first;
                if base {
                    if k.parent != NONE || !k.name.is_empty() {
                        return bad("base record", i);
                    }
                } else if k.parent < first || k.parent >= i {
                    return bad("parent", i);
                } else if k.name.is_empty()
                    || k.name.len() > MAX_KEY_NAME
                    || k.name.contains(&(b'\\' as u16))
                {
                    return bad("key name", i);
                }
                if k.flags & !LOAD_FLAGS != 0 || k.flags_before & !LOAD_FLAGS != 0 {
                    return bad("flags", i);
                }
                // value and subkey ranges follow each other in record order
                if k.vfirst != vnext || k.vfirst.checked_add(k.vcount).is_none_or(|e| e > nvals) {
                    return bad("value range", i);
                }
                vnext = k.vfirst + k.vcount;
                if k.sfirst != snext || k.sfirst.checked_add(k.scount).is_none_or(|e| e > nsubs) {
                    return bad("subkey range", i);
                }
                snext = k.sfirst + k.scount;
                for v in k.vfirst..k.vfirst + k.vcount {
                    match self.vrec_raw(v) {
                        Some((name, _, _)) if name.len() <= super::MAX_VALUE_LEN => {}
                        _ => return bad("value bounds", i),
                    }
                }
                let mut wow_ok = k.wow == NONE;
                for s in k.sfirst..k.sfirst + k.scount {
                    let c = self.sub(s);
                    // a child is a later record of this file whose parent is this record
                    if c <= i || c >= first + count {
                        return bad("subkey index", i);
                    }
                    let cp = g32(self.b, self.keys + c as usize * KREC + K_PARENT);
                    if cp != i || std::mem::replace(&mut listed[c as usize], true) {
                        return bad("subkey link", i);
                    }
                    wow_ok |= c == k.wow;
                }
                if !wow_ok {
                    return bad("wow6432node", i);
                }
            }
            // every non-base record is some key's child
            if (first + 1..first + count).any(|i| !listed[i as usize]) {
                return Err("unlinked record".into());
            }
        }
        if vnext != nvals || snext != nsubs {
            return Err("unreferenced values or subkeys".into());
        }
        Ok(())
    }
}

/// The string index's hash (FNV-1a over the bytes, the kind first).
fn str_hash(wide: bool, bytes: &[u8]) -> u32 {
    // eight bytes a step (multiply-rotate), then the tail and the length: the parse hashes
    // every name and datum it makes, so this must cost less than the allocation it saves
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut h: u64 = 0x243f_6a88_85a3_08d3 ^ wide as u64;
    let (chunks, rest) = bytes.as_chunks::<8>();
    for c in chunks {
        h = (h ^ u64::from_le_bytes(*c)).wrapping_mul(K).rotate_left(29);
    }
    let mut tail = [0u8; 8];
    tail[..rest.len()].copy_from_slice(rest);
    h = (h ^ u64::from_le_bytes(tail))
        .wrapping_mul(K)
        .rotate_left(29);
    h = (h ^ bytes.len() as u64).wrapping_mul(K);
    (h ^ (h >> 32)) as u32
}

// ---- building ----

/// The image builder: the state of the keys each file's load produced, as the loader will
/// rebuild it.
pub struct Builder {
    keys: Vec<u8>,
    vals: Vec<u8>,
    subs: Vec<u8>,
    strs: Vec<u8>,
    dedup: std::collections::HashMap<(bool, Vec<u8>), u32>,
    files: [(u32, u32); 3],
    nkeys: u32,
    prefix: PrefixType,
    /// why the loads cannot be snapshotted (the first reason)
    refused: Option<String>,
}

impl Builder {
    pub fn new() -> Builder {
        Builder {
            prefix: PrefixType::Unknown,
            refused: None,
            keys: Vec::new(),
            vals: Vec::new(),
            subs: Vec::new(),
            strs: Vec::new(),
            dedup: Default::default(),
            files: [(0, 0); 3],
            nkeys: 0,
        }
    }

    /// The loads cannot be snapshotted.
    pub fn refuse(&mut self, why: String) {
        self.refused.get_or_insert(why);
    }

    /// The prefix type system.reg's load left.
    pub fn set_prefix(&mut self, p: PrefixType) {
        self.prefix = p;
    }

    fn string(&mut self, wide: bool, bytes: &[u8]) -> u32 {
        if let Some(&o) = self.dedup.get(&(wide, bytes.to_vec())) {
            return o;
        }
        if wide && !self.strs.len().is_multiple_of(2) {
            self.strs.push(0);
        }
        let o = self.strs.len() as u32;
        self.strs.extend_from_slice(bytes);
        self.dedup.insert((wide, bytes.to_vec()), o);
        o
    }

    fn wide(&mut self, s: &[u16]) -> u32 {
        let b: Vec<u8> = s.iter().flat_map(|c| c.to_le_bytes()).collect();
        self.string(true, &b)
    }

    /// Record file `f`: its base key `base` (whose flags were `flags_before` before the
    /// load) and the keys `range` its load created. Err when the load did something the
    /// loader cannot rebuild (a link out of the file's keys, a destroyed key, ...).
    pub fn add_file(
        &mut self,
        reg: &Reg,
        f: usize,
        base: KeyId,
        flags_before: u32,
        range: std::ops::Range<KeyId>,
    ) -> Result<(), String> {
        let first = self.nkeys;
        let index = |id: KeyId| -> Option<u32> {
            if id == base {
                Some(first)
            } else if range.contains(&id) {
                Some(first + 1 + (id - range.start))
            } else {
                None
            }
        };
        let ids: Vec<KeyId> = std::iter::once(base).chain(range.clone()).collect();
        for (n, &id) in ids.iter().enumerate() {
            let Some(Some(k)) = reg.keys.get(id as usize) else {
                return Err(format!("key {id} destroyed during the load"));
            };
            if k.sd().is_some() || !k.notify().is_empty() || k.handle_count != 0 {
                return Err(format!("key {id}: descriptor, notification or handle"));
            }
            let is_base = n == 0;
            if !is_base && (k.extra_refs != 0 || k.permanent) {
                return Err(format!("key {id}: references"));
            }
            // a key without a time in the file took the load's clock: it would differ by start
            if !is_base && k.modif == reg.now {
                return Err(format!("key {id}: no time of its own"));
            }
            let flags = reg.flags_of(id);
            if flags & !LOAD_FLAGS != 0 {
                return Err(format!("key {id}: flags {flags:#x}"));
            }
            let parent = if is_base {
                NONE
            } else {
                match k.parent.and_then(index) {
                    Some(p) if p < first + n as u32 => p,
                    _ => return Err(format!("key {id}: parent outside the file's keys")),
                }
            };
            let Some(name) = k.name.as_deref() else {
                return Err(format!("key {id} unlinked"));
            };
            let name: &[u16] = if is_base { &[] } else { name };
            let name_off = self.wide(name);
            let (class_off, class_len) = match k.class() {
                Some(c) => (self.wide(c), c.len() as u32),
                None => (0, NONE),
            };
            let vfirst = (self.vals.len() / VREC) as u32;
            for v in k.values.iter() {
                let no = self.wide(&v.name);
                let (doff, dlen) = match v.data.as_deref() {
                    Some(d) if !d.is_empty() => (self.string(false, d), d.len() as u32),
                    _ => (0, 0),
                };
                for x in [no, v.name.len() as u32, v.ty, doff, dlen] {
                    self.vals.extend_from_slice(&x.to_le_bytes());
                }
            }
            let sfirst = (self.subs.len() / 4) as u32;
            for &s in k.subkeys.iter() {
                match index(s) {
                    Some(c) if s != base => self.subs.extend_from_slice(&c.to_le_bytes()),
                    _ => return Err(format!("key {id}: subkey {s} outside the file's keys")),
                }
            }
            let wow = match k.wow6432node {
                None => NONE,
                Some(w) => index(w).ok_or(format!("key {id}: wow6432node"))?,
            };
            let mut r = [0u8; KREC];
            r[K_MODIF..K_MODIF + 8].copy_from_slice(&k.modif.to_le_bytes());
            let fields = [
                (K_NAME, name_off),
                (K_NAME_LEN, name.len() as u32),
                (K_PARENT, parent),
                (K_FLAGS, flags),
                (K_CLASS, class_off),
                (K_CLASS_LEN, class_len),
                (K_VFIRST, vfirst),
                (K_VCOUNT, k.values.len() as u32),
                (K_SFIRST, sfirst),
                (K_SCOUNT, k.subkeys.len() as u32),
                (K_WOW, wow),
                (K_FLAGS_BEFORE, if is_base { flags_before } else { 0 }),
            ];
            for (o, v) in fields {
                r[o..o + 4].copy_from_slice(&v.to_le_bytes());
            }
            self.keys.extend_from_slice(&r);
        }
        self.nkeys += ids.len() as u32;
        self.files[f] = (first, ids.len() as u32);
        Ok(())
    }

    /// The image, or why there is none.
    pub fn finish(
        self,
        hive_key: [u8; 32],
        casemap: [u8; 32],
        lens: [u64; 3],
    ) -> Result<Vec<u8>, String> {
        if let Some(r) = self.refused {
            return Err(r);
        }
        if self.files.iter().any(|f| f.1 == 0) {
            return Err("a hive file was not recorded".into());
        }
        let prefix = self.prefix;
        let align = |n: usize| n.div_ceil(4) * 4;
        let keys = HDR;
        let vals = align(keys + self.keys.len());
        let subs = align(vals + self.vals.len());
        let strs = align(subs + self.subs.len());
        let index = align(strs + self.strs.len());
        // the string index: open addressing, at most half full
        let nslots = (self.dedup.len().max(1) * 2).next_power_of_two();
        let mut slots = vec![0u8; nslots * SLOT];
        for s in slots.chunks_mut(SLOT) {
            s[4..8].copy_from_slice(&NONE.to_le_bytes());
        }
        let mut entries: Vec<(&(bool, Vec<u8>), &u32)> = self.dedup.iter().collect();
        entries.sort_by_key(|(_, o)| **o);
        for ((wide, bytes), &off) in entries {
            if bytes.is_empty() {
                continue;
            }
            let h = str_hash(*wide, bytes);
            let mut i = h as usize & (nslots - 1);
            let mut probes = 0;
            while g32(&slots[i * SLOT..], 4) != NONE {
                i = (i + 1) & (nslots - 1);
                probes += 1;
            }
            // a string a lookup could not reach is simply not shared
            if probes >= MAX_PROBES {
                continue;
            }
            let s = &mut slots[i * SLOT..][..SLOT];
            s[0..4].copy_from_slice(&h.to_le_bytes());
            s[4..8].copy_from_slice(&off.to_le_bytes());
            let len = bytes.len() as u32 | if *wide { WIDE } else { 0 };
            s[8..12].copy_from_slice(&len.to_le_bytes());
        }
        let len = index + slots.len();
        let mut b = vec![0u8; len];
        b[H_MAGIC..H_MAGIC + 4].copy_from_slice(MAGIC);
        let p32 = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        p32(&mut b, H_VERSION, VERSION);
        p32(&mut b, H_HDR, HDR as u32);
        b[H_LEN..H_LEN + 8].copy_from_slice(&(len as u64).to_le_bytes());
        b[H_KEY..H_KEY + 32].copy_from_slice(&hive_key);
        for (i, l) in lens.iter().enumerate() {
            b[H_LENS + i * 8..H_LENS + i * 8 + 8].copy_from_slice(&l.to_le_bytes());
        }
        b[H_CASEMAP..H_CASEMAP + 32].copy_from_slice(&casemap);
        p32(&mut b, H_PREFIX, prefix_num(prefix));
        p32(&mut b, H_NKEYS, self.nkeys);
        p32(&mut b, H_NVALS, (self.vals.len() / VREC) as u32);
        p32(&mut b, H_NSUBS, (self.subs.len() / 4) as u32);
        p32(&mut b, H_KEYS, keys as u32);
        p32(&mut b, H_VALS, vals as u32);
        p32(&mut b, H_SUBS, subs as u32);
        p32(&mut b, H_STRS, strs as u32);
        p32(&mut b, H_STRS_LEN, self.strs.len() as u32);
        p32(&mut b, H_INDEX, index as u32);
        p32(&mut b, H_PARSE, PARSE_VERSION);
        p32(&mut b, H_NSLOTS, nslots as u32);
        for (i, (first, count)) in self.files.iter().enumerate() {
            p32(&mut b, H_FILES + i * 8, *first);
            p32(&mut b, H_FILES + i * 8 + 4, *count);
        }
        b[keys..keys + self.keys.len()].copy_from_slice(&self.keys);
        b[vals..vals + self.vals.len()].copy_from_slice(&self.vals);
        b[subs..subs + self.subs.len()].copy_from_slice(&self.subs);
        b[strs..strs + self.strs.len()].copy_from_slice(&self.strs);
        b[index..].copy_from_slice(&slots);
        let sha = sha256(&b);
        b[H_SHA..H_SHA + 32].copy_from_slice(&sha);
        Ok(b)
    }
}

// ---- loading (the Reg side) ----

impl Reg {
    /// Rebuild file `f`'s keys from the snapshot into `base` (as `load_init_file`'s parse
    /// would). False (nothing changed) when the registry is not in the state the snapshot
    /// was recorded from, or a list is out of name order for this casemap.
    pub(super) fn load_snapshot_file(&mut self, s: &'static Snap, f: usize, base: KeyId) -> bool {
        let (first, count) = s.files[f];
        let b = s.krec(first);
        {
            let k = self.k(base);
            if !self.free_ids.is_empty()
                || !k.subkeys.is_empty()
                || !k.values.is_empty()
                || k.class().is_some()
                || k.wow6432node.is_some()
                || self.flags_of(base) != b.flags_before
            {
                return false;
            }
        }
        // name order, as find_subkey/find_value need it (checked before anything is built)
        for i in first..first + count {
            let k = s.krec(i);
            for v in k.vfirst + 1..k.vfirst + k.vcount {
                if self.name_cmp(s.vrec(v - 1).0, s.vrec(v).0) >= 0 {
                    return false;
                }
            }
            for j in k.sfirst + 1..k.sfirst + k.scount {
                let (a, c) = (s.krec(s.sub(j - 1)).name, s.krec(s.sub(j)).name);
                if self.name_cmp(a, c) >= 0 {
                    return false;
                }
            }
        }
        let id0 = self.keys.len() as KeyId;
        let id_of = |i: u32| {
            if i == first {
                base
            } else {
                id0 + (i - first - 1)
            }
        };
        self.keys.reserve_exact(count as usize - 1);
        for i in first + 1..first + count {
            let k = s.krec(i);
            let id = self.alloc_key(Sh::shared(k.name), k.modif);
            debug_assert_eq!(id, id_of(i));
        }
        for i in first..first + count {
            let r = s.krec(i);
            let values: Vec<Value> = (r.vfirst..r.vfirst + r.vcount)
                .map(|v| {
                    let (name, ty, data) = s.vrec(v);
                    Value {
                        name: Sh::shared(name),
                        ty,
                        data: data.map(Sh::shared),
                    }
                })
                .collect();
            let subkeys: Vec<KeyId> = (r.sfirst..r.sfirst + r.scount)
                .map(|j| id_of(s.sub(j)))
                .collect();
            let g = self.dgen;
            let k = self.km(id_of(i));
            k.values = Arc::new(values);
            k.subkeys = Arc::new(subkeys);
            k.flags = r.flags & !super::KEY_DIRTY;
            k.dgen = if r.flags & super::KEY_DIRTY != 0 {
                g
            } else {
                0
            };
            k.set_class(r.class.map(|c| c.to_vec()));
            k.wow6432node = (r.wow != NONE).then(|| id_of(r.wow));
            if i != first {
                k.parent = Some(id_of(r.parent));
            }
        }
        true
    }
}
