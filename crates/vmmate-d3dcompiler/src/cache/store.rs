//! The on-disk store: one file per result (`<key>.r`) and per manifest (`<key>.m`) under
//! `<root>/<backend id, 16 hex>/<first 2 hex of key>/`. A file is written to a unique temp name and
//! renamed, so readers in any process see a whole file or none, with no lock. Every file starts
//! with a 64-byte header (magic, format, kind, its own key, payload length, a truncated SHA-256 of
//! the payload); a file that is short, long, of another key or kind, or fails its checksum is a
//! miss and is deleted. A hit sets the file's mtime, and [`Store::trim`] removes the oldest files
//! past the size bound (an LRU by mtime, as ccache does).

use super::key::{Event, Key, Open, Parent, hex, sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

const MAGIC: &[u8; 4] = b"VMDC";
const FORMAT: u16 = 1;
const HEADER: usize = 64;
const KIND_RESULT: u8 = 1;
const KIND_MANIFEST: u8 = 2;
/// Largest payload read or written (a shader blob is KBs to a few MB).
pub const MAX_PAYLOAD: u64 = 64 << 20;
/// Variants kept per manifest (newest first); a lookup replays all of them.
pub const MAX_VARIANTS: usize = 3;
/// Events kept per variant (an Open and a Close per include, the preprocessor's own bound).
pub const MAX_EVENTS: usize = 20_000;
/// Longest include name a manifest keeps.
pub const MAX_NAME: usize = 1 << 16;
/// Temp files older than this are leftovers of a crashed writer.
const STALE_TMP: Duration = Duration::from_secs(3600);
/// At most one trim per hour across processes (the stamp file's mtime).
const TRIM_EVERY: Duration = Duration::from_secs(3600);

/// A cached compile: the code blob and the warnings blob (None: the backend gave none).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    pub code: Vec<u8>,
    pub errors: Option<Vec<u8>>,
}

/// One include history seen under a K1, and the result it produced.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Variant {
    pub events: Vec<Event>,
    pub result: Key,
}

/// The variants of one K1, newest first.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Manifest {
    pub variants: Vec<Variant>,
}

/// Why a read found nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Miss {
    Absent,
    /// The file was there but unreadable as an entry (deleted).
    Corrupt,
}

#[derive(Clone)]
pub struct Store {
    /// `<root>/<backend id>`.
    dir: PathBuf,
    root: PathBuf,
    max_bytes: u64,
    /// Bytes this process wrote since its last trim (shared by clones).
    written: std::sync::Arc<AtomicU64>,
}

impl Store {
    #[must_use]
    pub fn new(root: &Path, backend: &Key, max_bytes: u64) -> Self {
        Self {
            dir: root.join(hex(&backend[..8])),
            root: root.to_path_buf(),
            max_bytes,
            written: std::sync::Arc::default(),
        }
    }

    fn path(&self, k: &Key, ext: &str) -> PathBuf {
        let h = hex(k);
        self.dir.join(&h[..2]).join(format!("{h}.{ext}"))
    }

    pub fn read_result(&self, k: &Key) -> Result<Entry, Miss> {
        let p = self.path(k, "r");
        let payload = read_file(&p, KIND_RESULT, k)?;
        decode_entry(&payload).ok_or_else(|| corrupt(&p))
    }

    pub fn write_result(&self, k: &Key, e: &Entry) -> bool {
        self.write(&self.path(k, "r"), KIND_RESULT, k, &encode_entry(e))
    }

    pub fn read_manifest(&self, k: &Key) -> Result<Manifest, Miss> {
        let p = self.path(k, "m");
        let payload = read_file(&p, KIND_MANIFEST, k)?;
        decode_manifest(&payload).ok_or_else(|| corrupt(&p))
    }

    /// Puts `v` first in `k`'s manifest (dropping an older variant of the same opens and the
    /// oldest past [`MAX_VARIANTS`]). A concurrent writer may win; its manifest is as good.
    pub fn add_variant(&self, k: &Key, v: Variant) -> bool {
        let mut m = self.read_manifest(k).unwrap_or_default();
        m.variants.retain(|o| o.events != v.events);
        m.variants.insert(0, v);
        m.variants.truncate(MAX_VARIANTS);
        self.write(&self.path(k, "m"), KIND_MANIFEST, k, &encode_manifest(&m))
    }

    fn write(&self, p: &Path, kind: u8, k: &Key, payload: &[u8]) -> bool {
        if payload.len() as u64 > MAX_PAYLOAD {
            return false;
        }
        let Some(dir) = p.parent() else { return false };
        if std::fs::create_dir_all(dir).is_err() {
            return false;
        }
        let mut f = Vec::with_capacity(HEADER + payload.len());
        f.extend_from_slice(MAGIC);
        f.extend_from_slice(&FORMAT.to_le_bytes());
        f.push(kind);
        f.push(0);
        f.extend_from_slice(k);
        f.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        f.extend_from_slice(&sha256(payload)[..16]);
        f.extend_from_slice(payload);
        let tmp = dir.join(format!(
            "{}.{}-{}.tmp",
            p.file_name().and_then(|n| n.to_str()).unwrap_or("x"),
            std::process::id(),
            unique()
        ));
        if std::fs::write(&tmp, &f).is_err() || std::fs::rename(&tmp, p).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        self.written.fetch_add(f.len() as u64, Ordering::Relaxed);
        true
    }

    /// True (once) when this process wrote more than a tenth of the bound since its last trim:
    /// the caller then trims at once, past the hourly stamp, so one big first load cannot
    /// outgrow the bound.
    pub fn over_budget(&self) -> bool {
        let limit = (self.max_bytes / 10).max(1);
        let w = self.written.load(Ordering::Relaxed);
        w >= limit
            && self
                .written
                .compare_exchange(w, 0, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    }

    /// Marks manifest `k1` and result `k2` as used (LRU), best effort.
    pub fn touch(&self, k1: &Key, k2: &Key) {
        for p in [self.path(k1, "m"), self.path(k2, "r")] {
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(p) {
                let _ = f.set_modified(SystemTime::now());
            }
        }
    }

    /// Trims the whole cache root to 90 % of the bound, oldest mtime first, unless a trim ran in
    /// the last hour (any process). Removes temp files a crashed writer left.
    pub fn trim(&self) {
        let stamp = self.root.join("trim.stamp");
        if let Ok(m) = std::fs::metadata(&stamp).and_then(|m| m.modified())
            && SystemTime::now().duration_since(m).unwrap_or_default() < TRIM_EVERY
        {
            return;
        }
        let _ = std::fs::create_dir_all(&self.root);
        if std::fs::write(&stamp, b"").is_err() {
            return;
        }
        self.trim_now();
    }

    /// The trim itself (tests call it directly).
    pub fn trim_now(&self) {
        self.written.store(0, Ordering::Relaxed);
        let now = SystemTime::now();
        let mut files = Vec::new();
        let mut total = 0u64;
        let entries = dir_entries(&self.root)
            .into_iter()
            .flat_map(|b| dir_entries(&b))
            .flat_map(|s| dir_entries(&s))
            .chain(dir_entries(&self.root.join("backends")));
        for f in entries {
            let Ok(md) = std::fs::symlink_metadata(&f) else {
                continue;
            };
            if !md.is_file() {
                continue;
            }
            let mtime = md.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".tmp") {
                if now.duration_since(mtime).unwrap_or_default() > STALE_TMP {
                    let _ = std::fs::remove_file(&f);
                }
                continue;
            }
            if !(name.ends_with(".r")
                || name.ends_with(".m")
                || name.ends_with(".dll")
                || name.ends_with(".id"))
            {
                continue;
            }
            total = total.saturating_add(md.len());
            files.push((mtime, md.len(), f));
        }
        if total <= self.max_bytes {
            return;
        }
        let goal = self.max_bytes / 10 * 9;
        files.sort_by_key(|f| f.0);
        for (_, len, f) in files {
            if total <= goal {
                break;
            }
            match std::fs::remove_file(&f) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {}
                _ => total = total.saturating_sub(len),
            }
        }
    }
}

/// `d`'s entries, or none when `d` is a symlink or not a directory (the trim never leaves the root).
fn dir_entries(d: &Path) -> Vec<PathBuf> {
    if !std::fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    std::fs::read_dir(d)
        .map(|r| r.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default()
}

fn unique() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    let t = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    t ^ N.fetch_add(1, Ordering::Relaxed).rotate_left(48)
}

fn corrupt(p: &Path) -> Miss {
    let _ = std::fs::remove_file(p);
    super::Stats::bump(&super::STATS.corrupt);
    Miss::Corrupt
}

/// The payload of a store file, checked against its header.
/// Opened once without following a symlink; the handle's own metadata is checked and the read
/// is bounded, so a file swapped in after the check is never followed or read past the limit.
fn read_file(p: &Path, kind: u8, k: &Key) -> Result<Vec<u8>, Miss> {
    use std::io::Read;
    let limit = HEADER as u64 + MAX_PAYLOAD;
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc_nofollow());
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut o, FILE_FLAG_OPEN_REPARSE_POINT);
    let file = o.open(p).map_err(|_| Miss::Absent)?;
    let md = file.metadata().map_err(|_| Miss::Absent)?;
    if !md.is_file() || md.len() > limit {
        return Err(corrupt(p));
    }
    let mut f = Vec::new();
    if file.take(limit + 1).read_to_end(&mut f).is_err() {
        return Err(Miss::Absent);
    }
    if f.len() as u64 > limit {
        return Err(corrupt(p));
    }
    check(&f, kind, k).ok_or_else(|| corrupt(p))
}

/// Opens the reparse point itself, not its target (a symlink then reads as no file).
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// O_NOFOLLOW (the crate has no libc dependency; the value per host: Linux's generic and arm
/// values, then the BSD/Darwin one).
#[cfg(unix)]
const fn libc_nofollow() -> i32 {
    if cfg!(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "arm")
    )) {
        0o100_000
    } else if cfg!(target_os = "linux") {
        0o400_000
    } else {
        0x100
    }
}

/// `f`'s payload if `f` is a whole store file of `kind` for `k` (public for the fuzz targets).
#[must_use]
pub fn check(f: &[u8], kind: u8, k: &Key) -> Option<Vec<u8>> {
    let h = f.get(..HEADER)?;
    if &h[..4] != MAGIC
        || h[4..6] != FORMAT.to_le_bytes()
        || h[6] != kind
        || h[7] != 0
        || h[8..40] != k[..]
    {
        return None;
    }
    let len = u64::from_le_bytes(h[40..48].try_into().ok()?);
    if len > MAX_PAYLOAD || (f.len() - HEADER) as u64 != len {
        return None;
    }
    let payload = &f[HEADER..];
    (sha256(payload)[..16] == h[48..64]).then(|| payload.to_vec())
}

struct Rd<'a>(&'a [u8]);

impl<'a> Rd<'a> {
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
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    /// A u64-length-prefixed byte string, at most `max` bytes.
    fn bytes(&mut self, max: usize) -> Option<&'a [u8]> {
        let n = usize::try_from(self.u64()?).ok()?;
        if n > max {
            return None;
        }
        self.take(n)
    }
    fn key(&mut self) -> Option<Key> {
        self.take(32)?.try_into().ok()
    }
}

fn put_bytes(v: &mut Vec<u8>, b: &[u8]) {
    v.extend_from_slice(&(b.len() as u64).to_le_bytes());
    v.extend_from_slice(b);
}

#[must_use]
pub fn encode_entry(e: &Entry) -> Vec<u8> {
    let mut v = Vec::new();
    put_bytes(&mut v, &e.code);
    match &e.errors {
        Some(b) => {
            v.push(1);
            put_bytes(&mut v, b);
        }
        None => v.push(0),
    }
    v
}

#[must_use]
pub fn decode_entry(p: &[u8]) -> Option<Entry> {
    let max = MAX_PAYLOAD as usize;
    let mut r = Rd(p);
    let code = r.bytes(max)?.to_vec();
    let errors = match r.u8()? {
        0 => None,
        1 => Some(r.bytes(max)?.to_vec()),
        _ => return None,
    };
    r.0.is_empty().then_some(Entry { code, errors })
}

#[must_use]
pub fn encode_manifest(m: &Manifest) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&(m.variants.len() as u32).to_le_bytes());
    for var in &m.variants {
        v.extend_from_slice(&var.result);
        v.extend_from_slice(&(var.events.len() as u32).to_le_bytes());
        for e in &var.events {
            let o = match e {
                Event::Close(i) => {
                    v.extend_from_slice(&u32::MAX.to_le_bytes());
                    v.push(3);
                    v.extend_from_slice(&i.to_le_bytes());
                    continue;
                }
                Event::Open(o) => o,
            };
            v.extend_from_slice(&o.ty.to_le_bytes());
            let (tag, idx) = match o.parent {
                Parent::Null => (0u8, 0u32),
                Parent::Main => (1, 0),
                Parent::Open(i) => (2, i),
            };
            v.push(tag);
            v.extend_from_slice(&idx.to_le_bytes());
            put_bytes(&mut v, &o.name);
            v.extend_from_slice(&o.len.to_le_bytes());
            v.extend_from_slice(&o.hash);
        }
    }
    v
}

/// A manifest, refused unless every variant is well formed: bounded counts and names, each
/// Open's parent an earlier Open of the same variant, each Close of an Open still open.
#[must_use]
pub fn decode_manifest(p: &[u8]) -> Option<Manifest> {
    let mut r = Rd(p);
    let n = r.u32()? as usize;
    if n > MAX_VARIANTS {
        return None;
    }
    let mut variants = Vec::new();
    for _ in 0..n {
        let result = r.key()?;
        let count = r.u32()? as usize;
        if count > MAX_EVENTS {
            return None;
        }
        let mut events = Vec::new();
        let mut open: Vec<bool> = Vec::new();
        for _ in 0..count {
            let ty = r.u32()?;
            let tag = r.u8()?;
            let idx = r.u32()?;
            let parent = match tag {
                0 if idx == 0 => Parent::Null,
                1 if idx == 0 => Parent::Main,
                2 if (idx as usize) < open.len() => Parent::Open(idx),
                3 if ty == u32::MAX => {
                    let slot = open.get_mut(idx as usize)?;
                    if !*slot {
                        return None;
                    }
                    *slot = false;
                    events.push(Event::Close(idx));
                    continue;
                }
                _ => return None,
            };
            let name = r.bytes(MAX_NAME)?.to_vec();
            let len = r.u64()?;
            let hash = r.key()?;
            open.push(true);
            events.push(Event::Open(Open {
                ty,
                name,
                parent,
                len,
                hash,
            }));
        }
        variants.push(Variant { events, result });
    }
    r.0.is_empty().then_some(Manifest { variants })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "vmmate-d3dc-{tag}-{}-{}",
            std::process::id(),
            unique()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn open(name: &[u8], parent: Parent) -> Open {
        Open {
            ty: 0,
            name: name.to_vec(),
            parent,
            len: 3,
            hash: sha256(name),
        }
    }

    #[test]
    fn result_round_trip_and_miss() {
        let d = tmpdir("rt");
        let s = Store::new(&d, &[3; 32], 1 << 30);
        let k = [9u8; 32];
        assert_eq!(s.read_result(&k), Err(Miss::Absent));
        for e in [
            Entry {
                code: vec![1, 2, 3],
                errors: None,
            },
            Entry {
                code: Vec::new(),
                errors: Some(b"warning X\0".to_vec()),
            },
        ] {
            assert!(s.write_result(&k, &e));
            assert_eq!(s.read_result(&k), Ok(e));
        }
        let other = Store::new(&d, &[4; 32], 1 << 30);
        assert_eq!(other.read_result(&k), Err(Miss::Absent), "per backend");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn corrupt_files_are_misses_and_deleted() {
        let d = tmpdir("corrupt");
        let s = Store::new(&d, &[3; 32], 1 << 30);
        let k = [9u8; 32];
        let e = Entry {
            code: (0..200u8).collect(),
            errors: Some(b"w".to_vec()),
        };
        assert!(s.write_result(&k, &e));
        let p = s.path(&k, "r");
        let good = std::fs::read(&p).unwrap();
        // every truncation, every single bit flip, a trailing byte, another key's file
        let mut bad: Vec<Vec<u8>> = (0..good.len()).map(|n| good[..n].to_vec()).collect();
        for i in 0..good.len() {
            for bit in 0..8 {
                let mut b = good.clone();
                b[i] ^= 1 << bit;
                bad.push(b);
            }
        }
        let mut long = good.clone();
        long.push(0);
        bad.push(long);
        for b in bad {
            std::fs::write(&p, &b).unwrap();
            assert_eq!(s.read_result(&k), Err(Miss::Corrupt));
            assert!(!p.exists(), "deleted");
        }
        std::fs::write(&p, &good).unwrap();
        assert_eq!(s.read_result(&[8u8; 32]), Err(Miss::Absent));
        let p8 = s.path(&[8u8; 32], "r");
        std::fs::create_dir_all(p8.parent().unwrap()).unwrap();
        std::fs::copy(&p, &p8).unwrap();
        assert_eq!(
            s.read_result(&[8u8; 32]),
            Err(Miss::Corrupt),
            "key echo checked"
        );
        assert_eq!(s.read_result(&k), Ok(e));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn manifest_variants() {
        let d = tmpdir("man");
        let s = Store::new(&d, &[3; 32], 1 << 30);
        let k = [1u8; 32];
        let v = |n: u8| Variant {
            events: vec![
                Event::Open(open(&[b'a', n], Parent::Null)),
                Event::Open(open(b"b", Parent::Open(0))),
                Event::Close(1),
                Event::Close(0),
                Event::Open(open(b"c", Parent::Main)),
                Event::Close(2),
            ],
            result: [n; 32],
        };
        for n in 0..12u8 {
            assert!(s.add_variant(&k, v(n)));
        }
        let m = s.read_manifest(&k).unwrap();
        assert_eq!(m.variants.len(), MAX_VARIANTS);
        assert_eq!(m.variants[0], v(11), "newest first");
        // the same opens again replace their old variant
        assert!(s.add_variant(
            &k,
            Variant {
                result: [99; 32],
                ..v(5)
            }
        ));
        let m = s.read_manifest(&k).unwrap();
        assert_eq!(m.variants[0].result, [99; 32]);
        assert_eq!(
            m.variants
                .iter()
                .filter(|x| x.events == v(5).events)
                .count(),
            1
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn manifest_decoder_refuses_bad_shapes() {
        let good = Manifest {
            variants: vec![Variant {
                events: vec![
                    Event::Open(open(b"a", Parent::Null)),
                    Event::Open(open(b"b", Parent::Open(0))),
                    Event::Close(1),
                ],
                result: [1; 32],
            }],
        };
        let e = encode_manifest(&good);
        assert_eq!(decode_manifest(&e), Some(good.clone()));
        for n in 0..e.len() {
            assert_eq!(decode_manifest(&e[..n]), None, "truncated at {n}");
        }
        let bad = |events: Vec<Event>| Manifest {
            variants: vec![Variant {
                events,
                result: [1; 32],
            }],
        };
        for (m, why) in [
            (
                bad(vec![Event::Open(open(b"a", Parent::Open(0)))]),
                "parent must come first",
            ),
            (bad(vec![Event::Close(0)]), "close of nothing"),
            (
                bad(vec![
                    Event::Open(open(b"a", Parent::Null)),
                    Event::Close(0),
                    Event::Close(0),
                ]),
                "double close",
            ),
        ] {
            assert_eq!(decode_manifest(&encode_manifest(&m)), None, "{why}");
        }
        let mut many = e.clone();
        many[..4].copy_from_slice(&(MAX_VARIANTS as u32 + 1).to_le_bytes());
        assert_eq!(decode_manifest(&many), None);
        assert_eq!(decode_entry(&[0xff; 8]), None);
    }

    #[test]
    fn trim_removes_oldest_and_stale_tmp() {
        let d = tmpdir("trim");
        let s = Store::new(&d, &[3; 32], 4000);
        let old = SystemTime::now() - Duration::from_secs(10_000);
        for n in 0..10u8 {
            let k = [n; 32];
            assert!(s.write_result(
                &k,
                &Entry {
                    code: vec![n; 1000],
                    errors: None
                }
            ));
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(s.path(&k, "r"))
                .unwrap();
            f.set_modified(old + Duration::from_secs(u64::from(n)))
                .unwrap();
        }
        let tmp = s.dir.join("00").join("x.r.1-2.tmp");
        std::fs::create_dir_all(tmp.parent().unwrap()).unwrap();
        std::fs::write(&tmp, b"partial").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(old)
            .unwrap();
        s.trim_now();
        assert!(!tmp.exists());
        let left: Vec<u8> = (0..10u8)
            .filter(|n| s.read_result(&[*n; 32]).is_ok())
            .collect();
        assert!(left.len() <= 3, "{left:?}");
        assert!(left.contains(&9), "newest kept: {left:?}");
        // the stamp gates the next trim
        s.trim();
        assert!(d.join("trim.stamp").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn trim_counts_backend_copies_and_skips_symlinks() {
        let d = tmpdir("trim-links");
        let s = Store::new(&d, &[4; 32], 1500);
        let old = SystemTime::now() - Duration::from_secs(10_000);
        let b = d.join("backends");
        std::fs::create_dir_all(&b).unwrap();
        let dll = b.join("vmmate-msd3dc-00.dll");
        std::fs::write(&dll, vec![0u8; 1000]).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&dll)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(s.write_result(
            &[1; 32],
            &Entry {
                code: vec![1; 1000],
                errors: None
            }
        ));
        let outside = tmpdir("trim-outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.r"), vec![0u8; 5000]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, s.dir.join("ff")).unwrap();
        s.trim_now();
        assert!(!dll.exists(), "the oldest backend copy goes first");
        assert!(s.read_result(&[1; 32]).is_ok());
        assert!(
            outside.join("keep.r").exists(),
            "a symlinked dir is never entered"
        );
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&outside);
    }
    /// Trims run on their own threads (compile.rs trim_after_store), so several can scan the same files: a file
    /// another trim already removed counts as removed, or each trim deletes its own excess on top of the others'
    /// and the cache empties (the vmmate-d3dcompiler --lib flake under load).
    #[test]
    fn concurrent_trims_stop_at_the_goal() {
        let d = tmpdir("trim-race");
        let s = Store::new(&d, &[6; 32], 10_000);
        let old = SystemTime::now() - Duration::from_secs(10_000);
        for round in 0..20u8 {
            let _ = std::fs::remove_dir_all(&d);
            for n in 0..20u8 {
                let k = [n; 32];
                assert!(s.write_result(
                    &k,
                    &Entry {
                        code: vec![round; 1000],
                        errors: None
                    }
                ));
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(s.path(&k, "r"))
                    .unwrap()
                    .set_modified(old + Duration::from_secs(u64::from(n)))
                    .unwrap();
            }
            let size = s.path(&[0; 32], "r").metadata().unwrap().len();
            let go = std::sync::Barrier::new(8);
            std::thread::scope(|t| {
                for _ in 0..8 {
                    t.spawn(|| {
                        go.wait();
                        s.clone().trim_now();
                    });
                }
            });
            let left = (0..20u8)
                .filter(|n| s.read_result(&[*n; 32]).is_ok())
                .count() as u64;
            assert!(
                left * size <= 10_000 && left * size + size > 9_000,
                "round {round}: {left} entries of {size} B left, goal 9000"
            );
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
