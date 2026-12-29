//! Seeding an environment's builtin-identity cache (engine patch 0071, K5.3a) at `env_create`.
//!
//! When a process maps one of the prefix's system DLLs, ntdll compares it with the engine's
//! builtin of the same name and, when the two files are byte-identical, maps the prefix's
//! section instead of opening the engine's copy (`crates/vmmate-nt/src/section/same.rs`). The
//! answer is remembered in `<prefix>/.vmmate-sections/same-builtins`, keyed by both files'
//! (device, inode, size, mtime). A clone gets new inodes, so every new environment (a fork,
//! a reset) compared again: the first run of a console program read ~50 MB of DLLs twice,
//! 230-290 ms of the first run (launch-perf lane, 2026-10-21).
//!
//! The controller writes those records for a fresh clone, before anything runs in it, from
//! comparisons it made itself:
//! - **The verified cache** (`<home>/cache/same-builtins/v1`, controller-private): one bit per
//!   pair (a base's file, the engine's file), keyed by both files' device, inode, size, mtime
//!   and ctime. A base or engine file that changes in any way (ctime cannot be set back) misses.
//!   The comparison is of the base's and the engine's files, opened without following links,
//!   and its key is taken from the open descriptors before and after the read. A seeded
//!   environment's own files enter the cache too (their bytes are the base file's), and
//!   `carry` adds a snapshot's copies of them: of an environment only file keys are read (no
//!   content, and never its records file), and a guest that writes a file, links it or
//!   sets its times changes its ctime or inode, and a renamed one
//!   is paired with the engine file of its new name, so its key misses.
//! - **The seed.** For each system DLL of the new environment (at least `MIN_SIZE`, same name
//!   and size as an engine builtin) whose base file the cache knows identical to the engine's,
//!   a record with the clone's own key and the engine file's key. It is only written when the
//!   clone's file has the base file's size and mtime and the base file was unchanged while the
//!   clone was made: its key is the one a `listing` took just before the clone, or its ctime is
//!   older than the clone's start by the clock margin (so the clone's bytes are the base
//!   file's bytes). The file replaces the clone's copy of the base's records, whose inode
//!   keys can never match a clone.
//! - **Misses** are compared on a background thread (QoS background, one at a time), so the
//!   next environment of that base is seeded. A miss costs nothing more than today: the engine
//!   compares at first use, as before.
//!
//! What a record claims is only what ntdll would have found itself by comparing: a wrong
//! record could only come from a file changed without changing its key, which the ctime rules
//! out. (Residual: a write through a shared mapping may not update the times on macOS; an
//! environment's own records trust the same key, so a snapshot's forks behave as their source,
//! and the worst outcome is the engine's builtin mapped instead of the guest's bytes.) `VMMATE_SAME_BUILTINS_SEED=0` turns the seed off.

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Files below this size are not seeded (they compare in microseconds).
pub const MIN_SIZE: u64 = 256 << 10;
/// Most records written into one environment (ntdll reads at most 128 KiB, 1,820 records, and
/// appends its own later).
pub const MAX_RECORDS: usize = 1200;
/// Most pairs the verified cache keeps (then it starts over).
const CACHE_CAP: usize = 50_000;
const RECORD: usize = 72;
/// The base file's ctime must be this much older than the clone's start (a wall clock set
/// back meanwhile cannot make a file changed after the clone look older).
const CLOCK_MARGIN_NS: u64 = 2_000_000_000;
const MAGIC: &[u8; 4] = b"MVSB";
/// How often the background comparison saves what it has verified so far.
const SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
/// Where ntdll keeps the records, below the prefix.
pub const RECORDS: &str = ".vmmate-sections/same-builtins";

/// A file's identity: what the engine's record holds plus the ctime (cache key only).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: u64,
    pub ctime_ns: u64,
}

impl Key {
    pub fn of(m: &std::fs::Metadata) -> Key {
        let ns = |s: i64, n: i64| {
            (s as u64)
                .wrapping_mul(1_000_000_000)
                .wrapping_add(n as u64)
        };
        Key {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime_ns: ns(m.mtime(), m.mtime_nsec()),
            ctime_ns: ns(m.ctime(), m.ctime_nsec()),
        }
    }
}

/// One engine record (`same.rs` `encode`): magic, result 1 (same), the prefix file's key, the
/// engine file's key.
pub fn record(prefix_file: &Key, engine_file: &Key) -> [u8; RECORD] {
    let mut r = [0u8; RECORD];
    r[0..4].copy_from_slice(MAGIC);
    r[4..8].copy_from_slice(&1u32.to_le_bytes());
    for (i, v) in [
        prefix_file.dev,
        prefix_file.ino,
        prefix_file.size,
        prefix_file.mtime_ns,
        engine_file.dev,
        engine_file.ino,
        engine_file.size,
        engine_file.mtime_ns,
    ]
    .iter()
    .enumerate()
    {
        r[8 + i * 8..16 + i * 8].copy_from_slice(&v.to_le_bytes());
    }
    r
}

/// The verified cache: (base file, engine file) -> byte-identical. Each pair carries when it was
/// last inserted or found (`touch`): at the cap the least recently used half goes, not all (the
/// environments' own files are kept too since launch-perf2, so the cap is reached).
#[derive(Default)]
pub struct Verified {
    pairs: HashMap<(Key, Key), (bool, u64)>,
    next: u64,
    dirty: bool,
}

const FILE_MAGIC: &[u8; 8] = b"MVSBC01\n";
const ENTRY: usize = 10 * 8 + 1;

impl Verified {
    pub fn get(&self, base: &Key, engine: &Key) -> Option<bool> {
        self.pairs.get(&(*base, *engine)).map(|e| e.0)
    }

    /// `get`, and the pair counts as used now.
    pub fn touch(&mut self, base: &Key, engine: &Key) -> Option<bool> {
        let seq = self.next;
        let e = self.pairs.get_mut(&(*base, *engine))?;
        e.1 = seq;
        self.next += 1;
        Some(e.0)
    }

    pub fn insert(&mut self, base: Key, engine: Key, same: bool) {
        if self.pairs.len() >= CACHE_CAP && !self.pairs.contains_key(&(base, engine)) {
            // the least recently used half goes
            let mut seqs: Vec<u64> = self.pairs.values().map(|e| e.1).collect();
            let (_, &mut cut, _) = seqs.select_nth_unstable(CACHE_CAP / 2);
            self.pairs.retain(|_, e| e.1 > cut);
        }
        self.pairs.insert((base, engine), (same, self.next));
        self.next += 1;
        self.dirty = true;
    }

    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.pairs.len() * ENTRY);
        out.extend_from_slice(FILE_MAGIC);
        // oldest first: decoding gives the same order of use
        let mut all: Vec<_> = self.pairs.iter().collect();
        all.sort_unstable_by_key(|(_, e)| e.1);
        for ((a, b), (same, _)) in all {
            for k in [a, b] {
                for v in [k.dev, k.ino, k.size, k.mtime_ns, k.ctime_ns] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            out.push(*same as u8);
        }
        out
    }

    /// A cache file's entries; anything malformed gives an empty cache (it is only a cache).
    pub fn decode(buf: &[u8]) -> Verified {
        let mut v = Verified::default();
        let Some(body) = buf.strip_prefix(FILE_MAGIC.as_slice()) else {
            return v;
        };
        if body.len() % ENTRY != 0 || body.len() / ENTRY > CACHE_CAP {
            return v;
        }
        for e in body.as_chunks::<ENTRY>().0 {
            let u = |i: usize| u64::from_le_bytes(e[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
            let k = |o: usize| Key {
                dev: u(o),
                ino: u(o + 1),
                size: u(o + 2),
                mtime_ns: u(o + 3),
                ctime_ns: u(o + 4),
            };
            let same = match e[80] {
                0 => false,
                1 => true,
                _ => return Verified::default(),
            };
            v.pairs.insert((k(0), k(5)), (same, v.next));
            v.next += 1;
        }
        v
    }
}

struct Shared {
    path: PathBuf,
    verified: Mutex<Verified>,
    busy: AtomicBool,
    /// Saves run one at a time (a later snapshot never renamed under an earlier one).
    save_lock: Mutex<()>,
    /// Saves started by `save_soon` and not finished (tests wait for them).
    saving: std::sync::atomic::AtomicUsize,
}

/// The cache of a controller home, loaded once per process.
fn shared(home: &Path) -> Arc<Shared> {
    static ALL: OnceLock<Mutex<HashMap<PathBuf, Arc<Shared>>>> = OnceLock::new();
    let mut all = ALL
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    all.entry(home.to_path_buf())
        .or_insert_with(|| {
            let path = home.join("cache/same-builtins/v1");
            // temporaries of saves a controller's exit cut short
            if let Some(rd) = path.parent().and_then(|d| std::fs::read_dir(d).ok()) {
                for e in rd.flatten() {
                    let old = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|a| a > std::time::Duration::from_secs(60));
                    if old && e.file_name().to_string_lossy().starts_with(".v1-") {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
            let verified = std::fs::read(&path)
                .map(|b| Verified::decode(&b))
                .unwrap_or_default();
            Arc::new(Shared {
                path,
                verified: Mutex::new(verified),
                busy: AtomicBool::new(false),
                save_lock: Mutex::new(()),
                saving: Default::default(),
            })
        })
        .clone()
}

/// `save` on a thread of its own: the cache file grows to a few MB, and env_create and
/// base_snapshot do not wait for it (a save cut short by the controller's exit leaves the
/// previous file, and its temporary, which `shared` removes).
fn save_soon(s: &Arc<Shared>) {
    let s2 = s.clone();
    s.saving.fetch_add(1, Ordering::AcqRel);
    let spawned = std::thread::Builder::new()
        .name("same-builtins-save".into())
        .spawn(move || {
            save(&s2);
            s2.saving.fetch_sub(1, Ordering::AcqRel);
        });
    // (no thread: the next save writes it)
    if spawned.is_err() {
        s.saving.fetch_sub(1, Ordering::AcqRel);
    }
}

fn save(s: &Shared) {
    let _one = s.save_lock.lock().unwrap_or_else(|e| e.into_inner());
    let bytes = {
        let mut v = s.verified.lock().unwrap_or_else(|e| e.into_inner());
        if !v.dirty {
            return;
        }
        v.dirty = false;
        v.encode()
    };
    let Some(dir) = s.path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let tmp = dir.join(format!(".v1-{}", crate::env::new_id()));
    if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &s.path).is_ok() {
        return;
    }
    let _ = std::fs::remove_file(&tmp);
}

/// Whether two trusted files (a base's and the engine's) have the same bytes, and the keys of
/// what was read. None: a file changed during the read, is not a regular file, or failed.
pub fn compare(base: &Path, engine: &Path) -> Option<(Key, Key, bool)> {
    use std::os::unix::fs::OpenOptionsExt;
    let open = |p: &Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(p)
            .ok()
    };
    let (mut fa, mut fb) = (open(base)?, open(engine)?);
    let (ma, mb) = (fa.metadata().ok()?, fb.metadata().ok()?);
    if !ma.is_file() || !mb.is_file() {
        return None;
    }
    let (ka, kb) = (Key::of(&ma), Key::of(&mb));
    let mut same = ka.size == kb.size;
    if same {
        let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
        let mut left = ka.size;
        while left > 0 && same {
            let n = left.min(1 << 20) as usize;
            if fa.read_exact(&mut ba[..n]).is_err() || fb.read_exact(&mut bb[..n]).is_err() {
                return None;
            }
            same = ba[..n] == bb[..n];
            left -= n as u64;
        }
    }
    // the keys after the read: a file written meanwhile changed its ctime
    let after = (Key::of(&fa.metadata().ok()?), Key::of(&fb.metadata().ok()?));
    (after == (ka, kb)).then_some((ka, kb, same))
}

/// One directory entry of a bulk listing: its name and, for a regular file, its key (what
/// `Key::of(symlink_metadata)` gives; None for anything else: a link is not followed).
type Entry = (String, Option<Key>);

/// Every entry of `dir` with its key, from `getattrlistbulk` (one call per few hundred entries
/// instead of an lstat each: the seed listed ~2,900 files, 30-55 ms of env_create). `dir` itself
/// must be a real directory (opened without following a link). None when the listing fails
/// (the caller then stats each entry as before). An entry whose attributes come back
/// incomplete gets its key from an lstat of that entry.
pub fn bulk_keys(dir: &Path) -> Option<Vec<Entry>> {
    bulk_keys_max(dir, MAX_LISTED)
}

/// Most entries a listing takes (a system directory holds ~1,500): a directory with more (a
/// guest can fill its own) is not listed at all, so it costs neither memory nor time here.
pub const MAX_LISTED: usize = 20_000;

fn bulk_keys_max(dir: &Path, max: usize) -> Option<Vec<Entry>> {
    use std::ffi::CStr;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: c is a valid NUL-terminated path.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: a fresh descriptor, ours from here on.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    const CMN: libc::attrgroup_t = libc::ATTR_CMN_RETURNED_ATTRS
        | libc::ATTR_CMN_NAME
        | libc::ATTR_CMN_DEVID
        | libc::ATTR_CMN_OBJTYPE
        | libc::ATTR_CMN_MODTIME
        | libc::ATTR_CMN_CHGTIME
        | libc::ATTR_CMN_FILEID;
    const FILE: libc::attrgroup_t = libc::ATTR_FILE_DATALENGTH;
    let mut al = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: CMN,
        volattr: 0,
        dirattr: 0,
        fileattr: FILE,
        forkattr: 0,
    };
    const VREG: u32 = 1; // enum vtype
    let mut buf = vec![0u8; 256 << 10];
    let mut out = Vec::new();
    loop {
        // SAFETY: al and buf are valid for the call; buf's length is passed.
        let n = unsafe {
            libc::getattrlistbulk(
                fd.as_raw_fd(),
                (&raw mut al).cast(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
            )
        };
        if n < 0 {
            return None;
        }
        if n == 0 {
            return Some(out);
        }
        if out.len() + n as usize > max {
            return None;
        }
        let mut off = 0usize;
        for _ in 0..n {
            // every read below is bounds-checked against this entry's own length
            let rec = buf.get(off..off + 4)?;
            let len = u32::from_ne_bytes(rec.try_into().ok()?) as usize;
            let e = buf.get(off..off + len)?;
            off += len;
            let mut p = 4usize;
            let take = |p: &mut usize, k: usize| -> Option<&[u8]> {
                let s = e.get(*p..*p + k)?;
                *p += k;
                Some(s)
            };
            let u32_at = |s: &[u8]| s.try_into().ok().map(u32::from_ne_bytes);
            let i64_at = |s: &[u8]| s.try_into().ok().map(i64::from_ne_bytes);
            // attribute_set_t: which attributes this entry has
            let ret_cmn = u32_at(take(&mut p, 4)?)?;
            let _vol = take(&mut p, 4)?;
            let _dir = take(&mut p, 4)?;
            let ret_file = u32_at(take(&mut p, 4)?)?;
            let _fork = take(&mut p, 4)?;
            if ret_cmn & libc::ATTR_CMN_NAME == 0 {
                return None;
            }
            let name_ref = p;
            let r = take(&mut p, 8)?;
            let doff = i32::from_ne_bytes(r[0..4].try_into().ok()?);
            let dlen = u32::from_ne_bytes(r[4..8].try_into().ok()?) as usize;
            let start = usize::try_from(name_ref as i64 + i64::from(doff)).ok()?;
            let raw = e.get(start..start.checked_add(dlen)?)?;
            let name = CStr::from_bytes_until_nul(raw)
                .ok()?
                .to_str()
                .ok()
                .map(str::to_string);
            let mut get = |bit: u32, k: usize| -> Option<Option<&[u8]>> {
                if ret_cmn & bit == 0 {
                    return Some(None);
                }
                take(&mut p, k).map(Some)
            };
            let dev = get(libc::ATTR_CMN_DEVID, 4)?;
            let ty = get(libc::ATTR_CMN_OBJTYPE, 4)?;
            let mt = get(libc::ATTR_CMN_MODTIME, 16)?;
            let ct = get(libc::ATTR_CMN_CHGTIME, 16)?;
            let id = get(libc::ATTR_CMN_FILEID, 8)?;
            let Some(name) = name else {
                continue; // not UTF-8: the stat path skips it too
            };
            let ty = ty.and_then(u32_at);
            if ty.is_some_and(|t| t != VREG) {
                out.push((name, None));
                continue;
            }
            let size = if ret_file & libc::ATTR_FILE_DATALENGTH != 0 {
                take(&mut p, 8).and_then(i64_at)
            } else {
                None
            };
            let ns = |s: &[u8]| -> Option<u64> {
                let (sec, nsec) = (i64_at(&s[0..8])?, i64_at(&s[8..16])?);
                Some(
                    (sec as u64)
                        .wrapping_mul(1_000_000_000)
                        .wrapping_add(nsec as u64),
                )
            };
            let key = match (ty, dev, mt, ct, id, size) {
                (Some(_), Some(d), Some(m), Some(c), Some(i), Some(sz)) => Some(Key {
                    // st_dev is a signed dev_t, widened as Metadata::dev does
                    dev: i32::from_ne_bytes(d.try_into().ok()?) as u64,
                    ino: u64::from_ne_bytes(i.try_into().ok()?),
                    size: sz as u64,
                    mtime_ns: ns(m)?,
                    ctime_ns: ns(c)?,
                }),
                // incomplete: what an lstat of the entry says
                _ => std::fs::symlink_metadata(dir.join(&name))
                    .ok()
                    .filter(|m| m.is_file())
                    .map(|m| Key::of(&m)),
            };
            out.push((name, key));
        }
    }
}

/// `bulk_keys` the slow way: a listing and an lstat per entry.
fn stat_keys(dir: &Path) -> Option<Vec<Entry>> {
    // the names first, capped as the bulk listing is; stat'ed only under the cap
    let entries: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .take(MAX_LISTED + 1)
        .flatten()
        .collect();
    if entries.len() > MAX_LISTED {
        return None;
    }
    Some(
        entries
            .into_iter()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                let key = std::fs::symlink_metadata(e.path())
                    .ok()
                    .filter(|m| m.is_file())
                    .map(|m| Key::of(&m));
                Some((name, key))
            })
            .collect(),
    )
}

/// The prefix directories and the engine directories whose builtins they copy.
pub struct Dirs {
    pub sub: &'static str,
    pub engine: PathBuf,
}

/// The prefix directories of an environment of `arch` (`#arch=` in system.reg) and the
/// engine directories whose builtins they copy (`builtin_dll_dir(x64)`).
pub fn dirs(arch: &str, builtin_dll_dir: impl Fn(bool) -> Option<PathBuf>) -> Vec<Dirs> {
    let pairs: &[(&'static str, bool)] = if arch == "win32" {
        &[("drive_c/windows/system32", false)]
    } else {
        &[
            ("drive_c/windows/system32", true),
            ("drive_c/windows/syswow64", false),
        ]
    };
    pairs
        .iter()
        .filter_map(|&(sub, x64)| {
            Some(Dirs {
                sub,
                engine: builtin_dll_dir(x64)?,
            })
        })
        .collect()
}

/// What `seed` did, for env_create's `services` report.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Seeded {
    pub records: usize,
    pub misses: usize,
}

/// The keys of the files in `dirs` below `root`, by directory and name: taken just before a
/// clone of `root` (`seed`, `carry`), so a file whose key is the same after the clone (its
/// ctime included, which no one can set) was not written while the clone was made, and the
/// clone holds its bytes. This replaces the clock margin for files the clone takes right after
/// they were made (a fork right after its snapshot), without trusting the wall clock.
pub type Listing = HashMap<&'static str, HashMap<String, Option<Key>>>;

pub fn listing(root: &Path, dirs: &[Dirs]) -> Listing {
    dirs.iter()
        .filter_map(|d| {
            let p = root.join(d.sub);
            let bulk = std::env::var("VMMATE_SEED_BULK").as_deref() != Ok("0");
            let l = bulk
                .then(|| bulk_keys(&p))
                .flatten()
                .or_else(|| stat_keys(&p))?;
            Some((d.sub, l.into_iter().collect()))
        })
        .collect()
}

/// Writes the records for a fresh clone `env` of `base` (nothing runs in it yet), from the
/// verified cache; compares the misses in the background. `clone_start_ns` is the wall-clock
/// time (ns since the epoch) just before the clone was made; `pre` the base's [`listing`] taken
/// then.
pub fn seed(
    home: &Path,
    base: &Path,
    env: &Path,
    dirs: &[Dirs],
    clone_start_ns: u64,
    pre: Option<&Listing>,
) -> Seeded {
    seed_with(home, base, env, dirs, clone_start_ns, CLOCK_MARGIN_NS, pre)
}

/// A file of the clone `dst` that holds the bytes of a file of `src` the cache knows about:
/// the clone's key, the engine file's key, and whether the bytes are the engine file's.
struct Hit {
    clone: Key,
    engine: Key,
    same: bool,
}

/// The files of the clone `dst` of `src` whose comparison with the engine's builtin of the same
/// name the cache knows for `src`'s file (at most `max`), and the pairs the cache does not know
/// (`misses`, when wanted). A clone's file counts only when it has its source's
/// size and mtime, another inode, and the source file did not change while the clone was made:
/// its key is the one `pre` took just before the clone, or its ctime is older than the clone's
/// start by the clock margin.
#[allow(
    clippy::too_many_arguments,
    reason = "the parameters are independent inputs of one operation; a struct would only rename them"
)]
fn clone_hits(
    s: &Shared,
    src: &Path,
    dst: &Path,
    dirs: &[Dirs],
    clone_start_ns: u64,
    margin_ns: u64,
    pre: Option<&Listing>,
    mut misses: Option<&mut Vec<(PathBuf, PathBuf)>>,
    max: usize,
) -> Vec<Hit> {
    let bulk = std::env::var("VMMATE_SEED_BULK").as_deref() != Ok("0");
    let mut hits = Vec::new();
    for d in dirs {
        let (src_dir, dst_dir) = (src.join(d.sub), dst.join(d.sub));
        // the prefix's directory itself must be a real directory in both trees
        let real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
        if !real_dir(&src_dir) || !real_dir(&dst_dir) {
            continue;
        }
        // every entry with its key: one bulk listing per directory, else an lstat per entry
        let list = |p: &Path| {
            bulk.then(|| bulk_keys(p))
                .flatten()
                .or_else(|| stat_keys(p))
        };
        let (Some(src_list), Some(engine_list)) = (list(&src_dir), list(&d.engine)) else {
            continue;
        };
        let engine_names: HashMap<String, (String, Option<Key>)> = engine_list
            .into_iter()
            .map(|(n, k)| (n.to_ascii_lowercase(), (n, k)))
            .collect();
        // the clone's listing (by exact name), or an lstat per file
        let clone_keys: Option<HashMap<String, Option<Key>>> = bulk
            .then(|| bulk_keys(&dst_dir))
            .flatten()
            .map(|l| l.into_iter().collect());
        let before = pre.and_then(|p| p.get(d.sub));
        // the cache's lock only now, after the listings (env_create's seed waits on it)
        let mut v = s.verified.lock().unwrap_or_else(|e| e.into_inner());
        for (name, kb) in src_list {
            if hits.len() >= max {
                break;
            }
            let Some((engine_name, ke)) = engine_names.get(&name.to_ascii_lowercase()) else {
                continue;
            };
            let (Some(kb), Some(ke)) = (kb, *ke) else {
                continue; // not both regular files
            };
            if kb.size != ke.size || kb.size < MIN_SIZE {
                continue;
            }
            let same = match v.touch(&kb, &ke) {
                Some(same) => same,
                None => {
                    if let Some(m) = misses.as_deref_mut() {
                        m.push((src_dir.join(&name), d.engine.join(engine_name)));
                    }
                    continue;
                }
            };
            // the clone's file: the source file's bytes when it has its size and mtime and the
            // source file did not change while the clone was made
            let kc = match &clone_keys {
                Some(m) => m.get(&name).copied().flatten(),
                None => std::fs::symlink_metadata(dst_dir.join(&name))
                    .ok()
                    .filter(|m| m.is_file())
                    .map(|m| Key::of(&m)),
            };
            let Some(kc) = kc else {
                continue;
            };
            let unchanged = before
                .and_then(|m| m.get(&name))
                .is_some_and(|k| *k == Some(kb))
                || kb.ctime_ns.saturating_add(margin_ns) < clone_start_ns;
            if kc.size != kb.size
                || kc.mtime_ns != kb.mtime_ns
                || !unchanged
                || (kc.dev, kc.ino) == (kb.dev, kb.ino)
            {
                continue;
            }
            hits.push(Hit {
                clone: kc,
                engine: ke,
                same,
            });
        }
    }
    hits
}

/// After `base_snapshot` cloned the environment `env` into the base `snapshot`: the snapshot's
/// files that hold the bytes of environment files the cache knows identical to the engine's
/// (the environment's seeded system DLLs) go into the cache, so environments made from the
/// snapshot are seeded at once instead of comparing again (a fork's first run). `pre`: the
/// environment's listing taken just before the clone. Nothing of the environment is read but
/// its files' keys; nothing is compared.
pub fn carry(
    home: &Path,
    env: &Path,
    snapshot: &Path,
    dirs: &[Dirs],
    clone_start_ns: u64,
    pre: &Listing,
) -> usize {
    if std::env::var("VMMATE_SAME_BUILTINS_SEED").as_deref() == Ok("0") {
        return 0;
    }
    let s = shared(home);
    let n = {
        let hits = clone_hits(
            &s,
            env,
            snapshot,
            dirs,
            clone_start_ns,
            CLOCK_MARGIN_NS,
            Some(pre),
            None,
            CACHE_CAP / 4,
        );
        let mut v = s.verified.lock().unwrap_or_else(|e| e.into_inner());
        for h in &hits {
            v.insert(h.clone, h.engine, h.same);
        }
        hits.len()
    };
    if n > 0 {
        save_soon(&s);
    }
    n
}

fn seed_with(
    home: &Path,
    base: &Path,
    env: &Path,
    dirs: &[Dirs],
    clone_start_ns: u64,
    margin_ns: u64,
    pre: Option<&Listing>,
) -> Seeded {
    if std::env::var("VMMATE_SAME_BUILTINS_SEED").as_deref() == Ok("0") {
        return Seeded::default();
    }
    let s = shared(home);
    let mut misses: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut out: Vec<u8> = Vec::new();
    let inserted = {
        let hits = clone_hits(
            &s,
            base,
            env,
            dirs,
            clone_start_ns,
            margin_ns,
            pre,
            Some(&mut misses),
            CACHE_CAP / 4,
        );
        let mut v = s.verified.lock().unwrap_or_else(|e| e.into_inner());
        for h in &hits {
            if h.same && out.len() / RECORD < MAX_RECORDS {
                out.extend_from_slice(&record(&h.clone, &h.engine));
            }
            // the environment's own file compares the same (for a snapshot of it: `carry`)
            v.insert(h.clone, h.engine, h.same);
        }
        !hits.is_empty()
    };
    let records = out.len() / RECORD;
    if records > 0 {
        let path = env.join(RECORDS);
        let ok = path
            .parent()
            .is_some_and(|p| crate::guestfs::create_dir_all(env, p).is_ok())
            && crate::guestfs::write_atomic(env, &path, &out, 0o600).is_ok();
        if !ok {
            return Seeded {
                records: 0,
                misses: misses.len(),
            };
        }
    }
    let n_misses = misses.len();
    if misses.is_empty() && inserted {
        save_soon(&s);
    }
    if !misses.is_empty() && !s.busy.swap(true, Ordering::AcqRel) {
        let s2 = s.clone();
        let spawned = std::thread::Builder::new()
            .name("same-builtins".into())
            .spawn(move || {
                // SAFETY: lowers this thread's own QoS class.
                unsafe {
                    libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0)
                };
                // Saved as it goes, not only at the end: a short-lived controller (one MCP
                // session per agent task, a resident controller that leaves when idle) exits
                // without unwinding this thread, and its work was lost every time (launch-perf2:
                // 971 misses in every new controller's first environment).
                let mut last_save = std::time::Instant::now();
                for (b, e) in misses {
                    if let Some((kb, ke, same)) = compare(&b, &e) {
                        s2.verified
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(kb, ke, same);
                    }
                    if last_save.elapsed() >= SAVE_EVERY {
                        save(&s2);
                        last_save = std::time::Instant::now();
                    }
                }
                save(&s2);
                s2.busy.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            s.busy.store(false, Ordering::Release);
        }
    }
    Seeded {
        records,
        misses: n_misses,
    }
}

/// Waits (tests) until no background comparison runs.
pub fn wait_idle(home: &Path) {
    let s = shared(home);
    while s.busy.load(Ordering::Acquire) || s.saving.load(Ordering::Acquire) > 0 {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "vmm-sb-{tag}-{}-{}",
            std::process::id(),
            crate::env::new_id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sorted(mut v: Vec<Entry>) -> Vec<Entry> {
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// The bulk listing gives exactly what an lstat per entry gives: regular files with their
    /// keys (hard links, empty and large files), and no key for a link, a directory or a fifo;
    /// past one call's buffer (several calls) too.
    #[test]
    fn bulk_keys_match_lstat() {
        let d = tmp("bulk");
        for i in 0..2500 {
            let n = format!("f{i:04}-a-longer-name-to-fill-the-buffer.dll");
            std::fs::write(d.join(n), b"x").unwrap();
        }
        std::fs::write(d.join("big.dll"), vec![7u8; 3 << 20]).unwrap();
        std::fs::write(d.join("empty"), b"").unwrap();
        std::fs::write(d.join("Mixed Case \u{e4}.DLL"), b"abc").unwrap();
        std::fs::hard_link(d.join("big.dll"), d.join("big-link.dll")).unwrap();
        std::os::unix::fs::symlink(d.join("big.dll"), d.join("sym.dll")).unwrap();
        std::os::unix::fs::symlink("/nonexistent", d.join("dangling.dll")).unwrap();
        std::fs::create_dir(d.join("sub.dll")).unwrap();
        let fifo =
            std::ffi::CString::new(d.join("fifo").into_os_string().into_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // a directory over the cap is not listed
        assert!(bulk_keys_max(&d, 100).is_none());
        let bulk = sorted(bulk_keys(&d).expect("bulk listing"));
        let slow = sorted(stat_keys(&d).unwrap());
        assert_eq!(bulk.len(), 2500 + 8);
        assert_eq!(bulk, slow);
        let key = |n: &str| bulk.iter().find(|e| e.0 == n).unwrap().1;
        assert!(key("sym.dll").is_none() && key("sub.dll").is_none() && key("fifo").is_none());
        assert_eq!(key("big.dll").unwrap().size, 3 << 20);
        assert_eq!(
            key("big.dll").unwrap().ino,
            key("big-link.dll").unwrap().ino
        );
        // a link to the directory is not listed through, nor is a file
        let lnk = d.with_extension("lnk");
        std::os::unix::fs::symlink(&d, &lnk).unwrap();
        assert!(bulk_keys(&lnk).is_none());
        assert!(bulk_keys(&d.join("big.dll")).is_none());
        let _ = std::fs::remove_file(&lnk);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// On a real engine's builtin directory (when one is installed), the same answer as lstat.
    #[test]
    fn bulk_keys_match_lstat_on_an_engine() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let lib = PathBuf::from(home)
            .join(".vmmate/engines/wine-arm64x-wow-ref1/Wine.app/Contents/Resources/wine/lib/wine");
        for sub in ["aarch64-windows", "i386-windows"] {
            let dir = lib.join(sub);
            if dir.is_dir() {
                let bulk = sorted(bulk_keys(&dir).unwrap());
                assert!(bulk.len() > 100);
                assert_eq!(bulk, sorted(stat_keys(&dir).unwrap()));
            }
        }
    }

    /// The tests' files are milliseconds old: no clock margin.
    fn seed_with0(home: &Path, base: &Path, env: &Path, dirs: &[Dirs], start: u64) -> Seeded {
        seed_with(home, base, env, dirs, start, 0, None)
    }

    #[test]
    fn a_base_file_changed_within_the_clock_margin_is_not_seeded() {
        let (home, base, eng) = layout();
        let dirs = || {
            vec![Dirs {
                sub: "drive_c/windows/system32",
                engine: eng.clone(),
            }]
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (e1, t1) = clone(&base, "1");
        seed_with0(&home, &base, &e1, &dirs(), t1);
        wait_idle(&home);
        // a base file younger than the margin (an hour here: the test's files are seconds old
        // even on a loaded host) is refused
        let (e2, t2) = clone(&base, "2");
        let hour = 3_600_000_000_000;
        assert_eq!(
            seed_with(&home, &base, &e2, &dirs(), t2, hour, None).records,
            0
        );
        assert_eq!(seed_with0(&home, &base, &e2, &dirs(), t2).records, 1);
    }

    fn records(env: &Path) -> Vec<[u8; RECORD]> {
        std::fs::read(env.join(RECORDS))
            .map(|b| b.as_chunks::<RECORD>().0.to_vec())
            .unwrap_or_default()
    }

    fn key(p: &Path) -> Key {
        Key::of(&std::fs::symlink_metadata(p).unwrap())
    }

    fn now_ns() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
    }

    /// home, base, engine dir, with `same.dll` identical, `diff.dll` differing in its last
    /// byte, `small.dll` identical but below MIN_SIZE, `only.dll` in the base only.
    fn layout() -> (PathBuf, PathBuf, PathBuf) {
        let root = tmp("t");
        let (home, base, eng) = (root.join("home"), root.join("base"), root.join("engine"));
        std::fs::create_dir_all(base.join("drive_c/windows/system32")).unwrap();
        std::fs::create_dir_all(&eng).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let big = vec![7u8; MIN_SIZE as usize + 100];
        let mut other = big.clone();
        *other.last_mut().unwrap() = 8;
        let s32 = base.join("drive_c/windows/system32");
        std::fs::write(s32.join("same.dll"), &big).unwrap();
        std::fs::write(eng.join("SAME.dll"), &big).unwrap();
        std::fs::write(s32.join("diff.dll"), &big).unwrap();
        std::fs::write(eng.join("diff.dll"), &other).unwrap();
        std::fs::write(s32.join("small.dll"), b"x").unwrap();
        std::fs::write(eng.join("small.dll"), b"x").unwrap();
        std::fs::write(s32.join("only.dll"), &big).unwrap();
        (home, base, eng)
    }

    fn clone(base: &Path, tag: &str) -> (PathBuf, u64) {
        let start = now_ns();
        let env = base.with_file_name(format!("env-{tag}"));
        crate::env::clone_tree(base, &env).unwrap();
        (env, start)
    }

    #[test]
    fn misses_first_then_seeds_only_identical_files() {
        let (home, base, eng) = layout();
        let dirs = || {
            vec![Dirs {
                sub: "drive_c/windows/system32",
                engine: eng.clone(),
            }]
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (e1, t1) = clone(&base, "1");
        let r = seed_with0(&home, &base, &e1, &dirs(), t1);
        assert_eq!(
            r,
            Seeded {
                records: 0,
                misses: 2
            },
            "same and diff are compared"
        );
        wait_idle(&home);
        assert!(home.join("cache/same-builtins/v1").is_file());
        // a second environment: the identical file is seeded with the clone's key
        let (e2, t2) = clone(&base, "2");
        let r = seed_with0(&home, &base, &e2, &dirs(), t2);
        assert_eq!(
            r,
            Seeded {
                records: 1,
                misses: 0
            }
        );
        let recs = records(&e2);
        assert_eq!(recs.len(), 1);
        assert_eq!(
            recs[0],
            record(
                &key(&e2.join("drive_c/windows/system32/same.dll")),
                &key(&eng.join("SAME.dll"))
            )
        );
        // the cache survives a new process (decoded from disk): the two compared pairs and
        // the seeded environment's own two files (saved on a thread: waited for)
        wait_idle(&home);
        let v = Verified::decode(&std::fs::read(home.join("cache/same-builtins/v1")).unwrap());
        assert_eq!(v.len(), 4);
        assert_eq!(
            v.get(
                &key(&e2.join("drive_c/windows/system32/same.dll")),
                &key(&eng.join("SAME.dll"))
            ),
            Some(true)
        );
    }

    /// A clone made right after its source (no clock margin passed): seeded when the source
    /// file's key, ctime included, is the same before and after the clone; not when the source
    /// changed in between.
    #[test]
    fn the_listing_before_the_clone_replaces_the_clock_margin() {
        let (home, base, eng) = layout();
        let d = || {
            vec![Dirs {
                sub: "drive_c/windows/system32",
                engine: eng.clone(),
            }]
        };
        let hour = 3_600_000_000_000;
        let (e1, t1) = clone(&base, "1");
        seed_with0(&home, &base, &e1, &d(), t1);
        wait_idle(&home);
        let pre = listing(&base, &d());
        let (e2, t2) = clone(&base, "2");
        assert_eq!(
            seed_with(&home, &base, &e2, &d(), t2, hour, None).records,
            0
        );
        assert_eq!(
            seed_with(&home, &base, &e2, &d(), t2, hour, Some(&pre)).records,
            1
        );
        // the base file rewritten (same bytes) after the listing: its key moved, refused
        let pre = listing(&base, &d());
        let p = base.join("drive_c/windows/system32/same.dll");
        let bytes = std::fs::read(&p).unwrap();
        std::fs::write(&p, &bytes).unwrap();
        let (e3, t3) = clone(&base, "3");
        assert_eq!(
            seed_with(&home, &base, &e3, &d(), t3, hour, Some(&pre)).records,
            0
        );
    }

    /// base_snapshot: the snapshot's copies of a seeded environment's files go into the cache,
    /// so a fork made from it at once is seeded; an environment file changed before the
    /// snapshot (its key is no longer the seeded one) is not carried.
    #[test]
    fn a_snapshot_carries_the_environments_seeded_files() {
        let (home, base, eng) = layout();
        let d = || {
            vec![Dirs {
                sub: "drive_c/windows/system32",
                engine: eng.clone(),
            }]
        };
        let hour = 3_600_000_000_000;
        let (e1, t1) = clone(&base, "1");
        seed_with0(&home, &base, &e1, &d(), t1);
        wait_idle(&home);
        let (env, te) = clone(&base, "env");
        assert_eq!(seed_with0(&home, &base, &env, &d(), te).records, 1);
        // the snapshot, then a fork of it at once (the margin never passes)
        let pre = listing(&env, &d());
        let snap_start = now_ns();
        let snap = base.with_file_name("snap");
        crate::env::clone_tree(&env, &snap).unwrap();
        assert_eq!(
            carry(&home, &env, &snap, &d(), snap_start, &pre),
            2,
            "same and diff"
        );
        let pre_fork = listing(&snap, &d());
        let (fork, tf) = {
            let start = now_ns();
            let f = base.with_file_name("fork");
            crate::env::clone_tree(&snap, &f).unwrap();
            (f, start)
        };
        let r = seed_with(&home, &snap, &fork, &d(), tf, hour, Some(&pre_fork));
        assert_eq!(
            r,
            Seeded {
                records: 1,
                misses: 0
            }
        );
        assert_eq!(
            records(&fork)[0],
            record(
                &key(&fork.join("drive_c/windows/system32/same.dll")),
                &key(&eng.join("SAME.dll"))
            )
        );
        // the environment's file rewritten (by a guest) before a second snapshot: not carried
        let p = env.join("drive_c/windows/system32/same.dll");
        let bytes = std::fs::read(&p).unwrap();
        std::fs::write(&p, &bytes).unwrap();
        let pre = listing(&env, &d());
        let snap2 = base.with_file_name("snap2");
        let t = now_ns();
        crate::env::clone_tree(&env, &snap2).unwrap();
        assert_eq!(carry(&home, &env, &snap2, &d(), t, &pre), 1, "diff only");
    }

    /// At the cap the least recently used half goes; a pair found since stays.
    #[test]
    fn the_cache_drops_its_least_recently_used_half_at_the_cap() {
        let k = |i: u64| Key {
            dev: 1,
            ino: i,
            size: 2,
            mtime_ns: 3,
            ctime_ns: 4,
        };
        let mut v = Verified::default();
        for i in 0..CACHE_CAP as u64 {
            v.insert(k(i), k(0), true);
        }
        assert_eq!(v.touch(&k(0), &k(0)), Some(true)); // the oldest, used now
        v.insert(k(u64::MAX), k(0), false);
        assert!(
            v.len() <= CACHE_CAP / 2 + 2 && v.len() >= CACHE_CAP / 2,
            "{}",
            v.len()
        );
        assert_eq!(v.get(&k(0), &k(0)), Some(true));
        assert_eq!(v.get(&k(1), &k(0)), None);
        assert_eq!(v.get(&k(u64::MAX), &k(0)), Some(false));
        // the order of use survives a round trip
        let w = Verified::decode(&v.encode());
        assert_eq!(w.len(), v.len());
        assert_eq!(w.get(&k(0), &k(0)), Some(true));
    }

    #[test]
    fn a_changed_base_or_engine_file_misses() {
        let (home, base, eng) = layout();
        let dirs = || {
            vec![Dirs {
                sub: "drive_c/windows/system32",
                engine: eng.clone(),
            }]
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (e1, t1) = clone(&base, "1");
        seed_with0(&home, &base, &e1, &dirs(), t1);
        wait_idle(&home);
        // the engine's file rewritten with the same bytes: new ctime, a miss (compared again)
        let b = std::fs::read(eng.join("SAME.dll")).unwrap();
        std::fs::write(eng.join("SAME.dll"), &b).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (e2, t2) = clone(&base, "2");
        assert_eq!(seed_with0(&home, &base, &e2, &dirs(), t2).records, 0);
        wait_idle(&home);
        // the base file changed after the clone started: not seeded (ctime not before it)
        let (e3, t3) = clone(&base, "3");
        let p = base.join("drive_c/windows/system32/same.dll");
        let bytes = std::fs::read(&p).unwrap();
        std::fs::write(&p, &bytes).unwrap();
        assert_eq!(seed_with0(&home, &base, &e3, &dirs(), t3).records, 0);
        // a clone whose file differs from the base's (size or mtime): not seeded
        wait_idle(&home);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (e4, t4) = clone(&base, "4");
        assert_eq!(seed_with0(&home, &base, &e4, &dirs(), t4).records, 1);
        let (e5, t5) = clone(&base, "5");
        std::fs::write(e5.join("drive_c/windows/system32/same.dll"), b"changed").unwrap();
        assert_eq!(seed_with0(&home, &base, &e5, &dirs(), t5).records, 0);
    }

    #[test]
    fn a_base_link_is_not_followed() {
        let (home, base, eng) = layout();
        let dirs = vec![Dirs {
            sub: "drive_c/windows/system32",
            engine: eng.clone(),
        }];
        // a base whose system32 entry is a link to the engine's file: not a regular file
        let s32 = base.join("drive_c/windows/system32");
        std::fs::remove_file(s32.join("same.dll")).unwrap();
        std::os::unix::fs::symlink(eng.join("SAME.dll"), s32.join("same.dll")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (e1, t1) = clone(&base, "1");
        let r = seed_with0(&home, &base, &e1, &dirs, t1);
        assert_eq!(r.misses, 1, "only diff.dll is compared");
        wait_idle(&home);
        assert!(compare(&s32.join("same.dll"), &eng.join("SAME.dll")).is_none());
    }

    #[test]
    fn records_are_never_written_through_a_link() {
        let (home, base, eng) = layout();
        let dirs = || {
            vec![Dirs {
                sub: "drive_c/windows/system32",
                engine: eng.clone(),
            }]
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (e1, t1) = clone(&base, "1");
        seed_with0(&home, &base, &e1, &dirs(), t1);
        wait_idle(&home);
        // the records' directory replaced by a link out of the environment
        let (e2, t2) = clone(&base, "2");
        let out = e2.with_file_name("outside");
        std::fs::create_dir_all(&out).unwrap();
        let _ = std::fs::remove_dir_all(e2.join(".vmmate-sections"));
        std::os::unix::fs::symlink(&out, e2.join(".vmmate-sections")).unwrap();
        assert_eq!(seed_with0(&home, &base, &e2, &dirs(), t2).records, 0);
        assert!(!out.join("same-builtins").exists());
        // the records file itself a link: replaced, not followed
        let (e3, t3) = clone(&base, "3");
        std::fs::create_dir_all(e3.join(".vmmate-sections")).unwrap();
        let target = out.join("target");
        std::fs::write(&target, b"keep").unwrap();
        let _ = std::fs::remove_file(e3.join(RECORDS));
        std::os::unix::fs::symlink(&target, e3.join(RECORDS)).unwrap();
        assert_eq!(seed_with0(&home, &base, &e3, &dirs(), t3).records, 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert!(
            std::fs::symlink_metadata(e3.join(RECORDS))
                .unwrap()
                .is_file()
        );
    }

    #[test]
    fn cache_file_round_trip_and_junk() {
        let k = |i: u64| Key {
            dev: i,
            ino: i + 1,
            size: i + 2,
            mtime_ns: i + 3,
            ctime_ns: i + 4,
        };
        let mut v = Verified::default();
        v.insert(k(1), k(10), true);
        v.insert(k(2), k(20), false);
        let b = v.encode();
        let d = Verified::decode(&b);
        assert_eq!(d.get(&k(1), &k(10)), Some(true));
        assert_eq!(d.get(&k(2), &k(20)), Some(false));
        assert_eq!(d.get(&k(1), &k(20)), None);
        assert!(Verified::decode(&b[..b.len() - 1]).is_empty());
        let mut bad = b.clone();
        let last = bad.len() - 1;
        bad[last] = 7;
        assert!(Verified::decode(&bad).is_empty());
        assert!(Verified::decode(b"junk").is_empty());
    }

    #[test]
    fn records_match_the_engines_layout() {
        // same.rs encode: magic, 1u32, then dev, ino, size, mtime of each file
        let a = Key {
            dev: 1,
            ino: 2,
            size: 3,
            mtime_ns: 4,
            ctime_ns: 99,
        };
        let b = Key {
            dev: 5,
            ino: 6,
            size: 7,
            mtime_ns: 8,
            ctime_ns: 99,
        };
        let r = record(&a, &b);
        assert_eq!(&r[0..4], b"MVSB");
        assert_eq!(u32::from_le_bytes(r[4..8].try_into().unwrap()), 1);
        let words: Vec<u64> = r[8..]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();
        assert_eq!(words, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
