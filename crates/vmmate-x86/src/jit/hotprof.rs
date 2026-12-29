//! Key-independent hot-function profiles for cold-launch pre-translation (`VMMATE_X86_TC_HOTPROF=1`).
//!
//! Nothing is recorded on a guest thread: `tc.rs`'s checkpoint and exit writers walk each image's
//! translated blocks on `vmmate-x86-tc` / exit and overwrite `<root>/hot/<shared-fid>.hp` with
//! the run's first-translation-ordered RVAs (capped at [`MAX_RVAS`]). Files are HMAC-SHA256
//! authenticated under `VMMATE_X86_TC_KEY` with domain `VMMXTCHP`, read with a 32 KiB bound,
//! and evicted independently of `.tc` files. On a cold launch (missing `.tc`), `ahead.rs`
//! prioritises `.hp` functions first on its utility-QoS worker.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
#[cfg(feature = "test-hooks")]
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::tcfile::{self, ImageId};

/// Maximum function RVAs persisted per image.
pub(crate) const MAX_RVAS: usize = 4096;
/// Maximum `.hp` file size read from disk (bounded read, never `tcfile::MAX_FILE`).
pub(crate) const MAX_READ_BYTES: u64 = 32 * 1024;
/// Maximum distinct images tracked per process (chosen deterministically, lowest base first).
const MAX_IMAGES: usize = 256;

const MAGIC: [u8; 8] = *b"VMMXTCHP";
const DOMAIN: &[u8] = b"VMMXTCHP";
const VERSION: u32 = 1;
/// magic (8) + version (4) + count (4) + shared ImageId (20)
const HEADER_LEN: usize = 36;

/// Test override: 0 = env, 1 = off, 2 = on.
#[cfg(feature = "test-hooks")]
static FORCE: AtomicU8 = AtomicU8::new(0);

/// `VMMATE_X86_TC_HOTPROF=1` (read once, default off).
pub(crate) fn on() -> bool {
    #[cfg(feature = "test-hooks")]
    match FORCE.load(Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| on_from(std::env::var_os("VMMATE_X86_TC_HOTPROF").as_deref()))
}

fn on_from(v: Option<&std::ffi::OsStr>) -> bool {
    v.and_then(|s| s.to_str()) == Some("1")
}

/// Test hook: force `hotprof` on or off (`None`: back to env).
#[cfg(feature = "test-hooks")]
pub fn test_force(v: Option<bool>) {
    FORCE.store(
        match v {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Relaxed,
    );
}

/// Statistics (`VMMATE_X86_TC_STATS=1`).
pub(crate) static SAVED: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOADED: AtomicU64 = AtomicU64::new(0);
pub(crate) static REFUSED: AtomicU64 = AtomicU64::new(0);

/// Per-run accumulated RVAs per shared `fid`, touched only on `vmmate-x86-tc` / `tc::finish()`.
struct RunImg {
    rvas: Vec<u32>,
    seen: HashSet<u32>,
    written_len: usize,
}

static RUN: Mutex<Option<HashMap<ImageId, RunImg>>> = Mutex::new(None);

pub(crate) fn reset() {
    *RUN.lock().unwrap_or_else(|e| e.into_inner()) = None;
    SAVED.store(0, Relaxed);
    LOADED.store(0, Relaxed);
    REFUSED.store(0, Relaxed);
}

/// One cold image's newly recorded RVAs passed from `tc.rs` (outside `STATE`) to [`write_batches`].
pub(crate) struct Batch {
    /// Image load base (`im.id.base`), used to pick up to [`MAX_IMAGES`] deterministically
    /// (lowest base first).
    pub(crate) base: u64,
    /// Shared file identity (`im.fid`, top bit set).
    pub(crate) fid: ImageId,
    /// Newly translated RVAs in first-translation order (capped at [`MAX_RVAS`]).
    pub(crate) rvas: Vec<u32>,
}

/// Encode `rvas` (truncated to [`MAX_RVAS`]) for shared `fid`, sealed with HMAC-SHA256 under
/// `secret` and domain `VMMXTCHP`.
pub(crate) fn encode(secret: &[u8; 32], fid: &ImageId, rvas: &[u32]) -> Vec<u8> {
    let n = rvas.len().min(MAX_RVAS);
    let mut out = Vec::with_capacity(HEADER_LEN + 4 * n + tcfile::MAC_LEN);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(n as u32).to_le_bytes());
    out.extend_from_slice(&tcfile::id_bytes(fid));
    for &rva in &rvas[..n] {
        out.extend_from_slice(&rva.to_le_bytes());
    }
    let tag = tcfile::mac_parts(secret, &[DOMAIN, &out]);
    out.extend_from_slice(&tag);
    out
}

/// Verify and decode a `.hp` file for `expected_fid`. Rejects oversized, truncated, bad-MAC,
/// wrong-version, wrong-count, or foreign-fid payloads.
pub(crate) fn decode(secret: &[u8; 32], expected_fid: &ImageId, raw: &[u8]) -> Option<Vec<u32>> {
    if raw.len() as u64 > MAX_READ_BYTES || raw.len() < HEADER_LEN + tcfile::MAC_LEN {
        return None;
    }
    let (payload, tag) = raw.split_at(raw.len() - tcfile::MAC_LEN);
    let want = tcfile::mac_parts(secret, &[DOMAIN, payload]);
    if !tcfile::ct_eq(&want, tag) {
        return None;
    }
    if payload[..8] != MAGIC {
        return None;
    }
    let ver = u32::from_le_bytes(payload[8..12].try_into().ok()?);
    if ver != VERSION {
        return None;
    }
    let count = u32::from_le_bytes(payload[12..16].try_into().ok()?) as usize;
    if count > MAX_RVAS || payload.len() != HEADER_LEN + 4 * count {
        return None;
    }
    if payload[16..36] != tcfile::id_bytes(expected_fid) {
        return None;
    }
    let mut rvas = Vec::with_capacity(count);
    for &c in payload[HEADER_LEN..].as_chunks::<4>().0 {
        rvas.push(u32::from_le_bytes(c));
    }
    Some(rvas)
}

/// Called only on `vmmate-x86-tc` (checkpoint) or exit (`tc::finish`): fold each cold image's
/// newly recorded RVAs into this run's first-translation-ordered list (selecting up to
/// [`MAX_IMAGES`] deterministically, lowest base first), deduplicate writes per shared `fid`,
/// never overwrite an existing valid `.hp` that holds more RVAs, and run independent `hot/`
/// eviction when any file is written and `go()` still holds.
pub(crate) fn write_batches(
    root: &Path,
    secret: &[u8; 32],
    batches: &[Batch],
    lock_tries: u32,
    go: &dyn Fn() -> bool,
) -> usize {
    if batches.is_empty() {
        return 0;
    }
    let mut order: Vec<usize> = (0..batches.len()).collect();
    order.sort_by_key(|&i| batches[i].base);

    let mut dirty: Vec<ImageId> = Vec::new();
    let mut dirty_seen: HashSet<ImageId> = HashSet::new();
    {
        let mut g = RUN.lock().unwrap_or_else(|e| e.into_inner());
        let map = g.get_or_insert_with(HashMap::new);
        for &idx in &order {
            let b = &batches[idx];
            if b.rvas.is_empty() {
                continue;
            }
            if !map.contains_key(&b.fid) && map.len() >= MAX_IMAGES {
                continue;
            }
            let entry = map.entry(b.fid).or_insert_with(|| RunImg {
                rvas: Vec::new(),
                seen: HashSet::new(),
                written_len: 0,
            });
            for &rva in b.rvas.iter().take(MAX_RVAS) {
                if entry.rvas.len() >= MAX_RVAS {
                    break;
                }
                if entry.seen.insert(rva) {
                    entry.rvas.push(rva);
                }
            }
            if entry.rvas.len() > entry.written_len && dirty_seen.insert(b.fid) {
                dirty.push(b.fid);
            }
        }
    }
    if dirty.is_empty() || !go() {
        return 0;
    }
    let Some(dir) = tcfile::hot_dir(root) else {
        return 0;
    };
    let mut wrote = 0usize;
    for fid in dirty {
        if !go() {
            break;
        }
        let path = dir.join(fid.hot_file_name());
        let lock = if lock_tries <= 1 {
            tcfile::lock_now(&path)
        } else {
            tcfile::lock_wait(&path, lock_tries, go)
        };
        let Some(_lock) = lock else {
            continue;
        };
        if !go() {
            break;
        }
        let rvas: Vec<u32> = {
            let g = RUN.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = g.as_ref().and_then(|m| m.get(&fid)) else {
                continue;
            };
            if entry.rvas.len() <= entry.written_len {
                continue;
            }
            entry.rvas.clone()
        };
        if let Some(existing_raw) = tcfile::read_private_bounded(&path, MAX_READ_BYTES)
            && let Some(existing) = decode(secret, &fid, &existing_raw)
            && existing.len() > rvas.len()
        {
            let mut g = RUN.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = g.as_mut().and_then(|m| m.get_mut(&fid)) {
                e.written_len = e.written_len.max(rvas.len());
            }
            continue;
        }
        if !go() {
            break;
        }
        let bytes = encode(secret, &fid, &rvas);
        if tcfile::write_private(&path, &bytes) {
            wrote += 1;
            SAVED.fetch_add(1, Relaxed);
            let mut g = RUN.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = g.as_mut().and_then(|m| m.get_mut(&fid)) {
                e.written_len = e.written_len.max(rvas.len());
            }
        }
    }
    if wrote > 0 && go() {
        let _ = tcfile::evict_hot(root, tcfile::HOT_DEFAULT_CAP);
    }
    wrote
}

/// Read and verify `<root>/hot/<fid>.hp` on the `ahead` utility-QoS worker (bounded at 32 KiB).
/// Returns an empty vec on any error, mismatch, or when `hotprof` is off.
pub(crate) fn load(fid: &ImageId) -> Vec<u32> {
    if !on() {
        return Vec::new();
    }
    let (Some(secret), Some(root)) = (super::tc::secret(), super::tc::root()) else {
        return Vec::new();
    };
    load_from(&root, secret, fid)
}

pub(crate) fn load_from(root: &Path, secret: &[u8; 32], fid: &ImageId) -> Vec<u32> {
    if !tcfile::existing_private_dir(root) {
        return Vec::new();
    }
    let dir = root.join("hot");
    if !tcfile::existing_private_dir(&dir) {
        return Vec::new();
    }
    let path = dir.join(fid.hot_file_name());
    let Some(raw) = tcfile::read_private_bounded(&path, MAX_READ_BYTES) else {
        if std::fs::symlink_metadata(&path).is_ok() {
            REFUSED.fetch_add(1, Relaxed);
        }
        return Vec::new();
    };
    match decode(secret, fid, &raw) {
        Some(rvas) => {
            tcfile::touch(&path);
            LOADED.fetch_add(1, Relaxed);
            rvas
        }
        None => {
            REFUSED.fetch_add(1, Relaxed);
            Vec::new()
        }
    }
}

/// Test hook: write a validly signed `.hp` file for the image mapped at `base` with `rvas`.
#[cfg(feature = "test-hooks")]
pub fn test_write_hp(base: u64, rvas: &[u32]) -> bool {
    let (Some(secret), Some(root), Some(im)) = (
        super::tc::secret(),
        super::tc::root(),
        super::tc::image_at(base),
    ) else {
        return false;
    };
    let Some(dir) = tcfile::hot_dir(&root) else {
        return false;
    };
    let path = dir.join(im.fid.hot_file_name());
    let bytes = encode(secret, &im.fid, rvas);
    tcfile::write_private(&path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fid(stamp: u32) -> ImageId {
        ImageId {
            stamp,
            size: 0x40000,
            checksum: 0x1234,
            base: (1u64 << 63) | stamp as u64,
        }
    }

    #[test]
    fn round_trip_and_refusals() {
        let secret = [0x42u8; 32];
        let other_secret = [0x99u8; 32];
        let id = fid(1);
        let other_id = fid(2);
        let rvas: Vec<u32> = (0..10).map(|i| 0x1000 + i * 0x40).collect();

        let blob = encode(&secret, &id, &rvas);
        assert!(blob.len() as u64 <= MAX_READ_BYTES);
        assert_eq!(decode(&secret, &id, &blob), Some(rvas.clone()));

        // Wrong secret
        assert_eq!(decode(&other_secret, &id, &blob), None);
        // Foreign fid
        assert_eq!(decode(&secret, &other_id, &blob), None);
        // Tampered payload byte
        let mut t = blob.clone();
        t[HEADER_LEN] ^= 1;
        assert_eq!(decode(&secret, &id, &t), None);
        // Tampered tag byte
        let mut t = blob.clone();
        *t.last_mut().unwrap() ^= 1;
        assert_eq!(decode(&secret, &id, &t), None);
        // Truncated
        assert_eq!(decode(&secret, &id, &blob[..blob.len() - 1]), None);
        // Cap at MAX_RVAS (4096)
        let many: Vec<u32> = (0..5000).map(|i| 0x1000 + i * 4).collect();
        let big = encode(&secret, &id, &many);
        assert!(big.len() as u64 <= MAX_READ_BYTES);
        let got = decode(&secret, &id, &big).unwrap();
        assert_eq!(got.len(), MAX_RVAS);
        assert_eq!(got[0], 0x1000);
        assert_eq!(got[MAX_RVAS - 1], 0x1000 + (MAX_RVAS as u32 - 1) * 4);
    }

    #[test]
    fn bounded_read_rejects_oversized_symlink_and_loose_mode() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("vmm-hp-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = tcfile::hot_dir(&root).unwrap();
        let secret = [0x33u8; 32];
        let id = fid(7);
        let path = dir.join(id.hot_file_name());

        // Oversized (> 32 KiB) refused by bounded read
        let mut over = encode(&secret, &id, &[0x1000]);
        over.resize(MAX_READ_BYTES as usize + 16, 0);
        assert!(tcfile::write_private(&path, &over));
        assert!(load_from(&root, &secret, &id).is_empty());

        // Loose mode (0644) refused
        let good = encode(&secret, &id, &[0x1000, 0x2000]);
        assert!(tcfile::write_private(&path, &good));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_from(&root, &secret, &id).is_empty());

        // Mode 0600 accepted
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(load_from(&root, &secret, &id), vec![0x1000, 0x2000]);

        // Symlink refused (O_NOFOLLOW)
        let target = dir.join("real.hp");
        assert!(tcfile::write_private(&target, &good));
        let _ = std::fs::remove_file(&path);
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(load_from(&root, &secret, &id).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn evict_hot_enforces_cap_independently_of_tc_dirs() {
        let root = std::env::temp_dir().join(format!("vmm-hp-evict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let secret = [0x55u8; 32];
        let hot = tcfile::hot_dir(&root).unwrap();
        let kdir = tcfile::key_dir(&root, &[0xaa; 16]).unwrap();
        let tc_file = kdir.join("00000001-00001000-00000000-1.tc");
        assert!(tcfile::write_private(&tc_file, &[0u8; 256]));

        let a = hot.join(fid(1).hot_file_name());
        let b = hot.join(fid(2).hot_file_name());
        let blob = encode(&secret, &fid(1), &[0x1000; 256]);
        assert!(tcfile::write_private(&a, &blob));
        assert!(tcfile::write_private(&b, &blob));
        // Evict hot with cap = 1 byte: removes .hp files, leaves .tc untouched
        let ev = tcfile::evict_hot(&root, 1);
        assert_eq!(ev.files, 2);
        assert!(tc_file.exists(), "evict_hot must never touch .tc files");

        let _ = std::fs::remove_dir_all(&root);
    }

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn on_from_requires_exact_one() {
        use std::ffi::OsStr;
        assert!(!on_from(None));
        assert!(!on_from(Some(OsStr::new(""))));
        assert!(!on_from(Some(OsStr::new("0"))));
        assert!(on_from(Some(OsStr::new("1"))));
    }

    #[test]
    fn write_batches_dedupes_preserves_larger_hp_and_respects_go_and_max_images() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        let root = std::env::temp_dir().join(format!("vmm-hp-wb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let secret = [0x77u8; 32];
        let id = fid(10);

        // 1. go() == false creates no hot/ directory and writes nothing.
        let b_one = vec![Batch {
            base: 0x1000_0000,
            fid: id,
            rvas: vec![0x1000, 0x2000],
        }];
        assert_eq!(write_batches(&root, &secret, &b_one, 1, &|| false), 0);
        assert!(
            !root.join("hot").exists(),
            "hot/ must not be created when go() is false"
        );
        reset();

        // 2. Duplicate batches for the same shared fid (e.g. bfid + fid + retired) write once,
        // deduplicating RVAs while preserving first-translation order.
        let batches = vec![
            Batch {
                base: 0x1000_0000,
                fid: id,
                rvas: vec![0x3000, 0x1000],
            },
            Batch {
                base: 0x1000_0000,
                fid: id,
                rvas: vec![0x1000, 0x2000, 0x3000, 0x4000],
            },
        ];
        assert_eq!(write_batches(&root, &secret, &batches, 1, &|| true), 1);
        assert_eq!(SAVED.load(Relaxed), 1);
        assert_eq!(
            load_from(&root, &secret, &id),
            vec![0x3000, 0x1000, 0x2000, 0x4000]
        );
        assert_eq!(LOADED.load(Relaxed), 1);

        // 3. A smaller cold run must not overwrite an existing valid .hp holding more RVAs.
        reset();
        assert_eq!(SAVED.load(Relaxed), 0);
        assert_eq!(LOADED.load(Relaxed), 0);
        assert_eq!(REFUSED.load(Relaxed), 0);
        let smaller = vec![Batch {
            base: 0x1000_0000,
            fid: id,
            rvas: vec![0x9000, 0x9100],
        }];
        assert_eq!(write_batches(&root, &secret, &smaller, 1, &|| true), 0);
        assert_eq!(
            load_from(&root, &secret, &id),
            vec![0x3000, 0x1000, 0x2000, 0x4000],
            "smaller run must not replace a larger valid .hp"
        );

        // 4. A run with >= existing RVAs replaces it.
        let bigger = vec![Batch {
            base: 0x1000_0000,
            fid: id,
            rvas: vec![0x9200, 0x9300, 0x9400],
        }];
        // Total in RUN for id is now [0x9000, 0x9100, 0x9200, 0x9300, 0x9400] (5 > 4).
        assert_eq!(write_batches(&root, &secret, &bigger, 1, &|| true), 1);
        assert_eq!(
            load_from(&root, &secret, &id),
            vec![0x9000, 0x9100, 0x9200, 0x9300, 0x9400]
        );

        // 5. MAX_IMAGES = 256 selected deterministically by lowest base first.
        reset();
        let root2 = std::env::temp_dir().join(format!("vmm-hp-cap256-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root2);
        std::fs::create_dir_all(&root2).unwrap();
        std::fs::set_permissions(&root2, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Feed 260 images in descending base order; lowest 256 (stamps 0..256) must be kept.
        let many: Vec<Batch> = (0..260u32)
            .rev()
            .map(|i| Batch {
                base: 0x1000_0000 + (i as u64) * 0x10_0000,
                fid: fid(1000 + i),
                rvas: vec![0x1000 + i],
            })
            .collect();
        assert_eq!(
            write_batches(&root2, &secret, &many, 1, &|| true),
            MAX_IMAGES
        );
        assert_eq!(
            load_from(&root2, &secret, &fid(1000)),
            vec![0x1000],
            "lowest base image must be kept"
        );
        assert_eq!(
            load_from(&root2, &secret, &fid(1255)),
            vec![0x1000 + 255],
            "256th lowest base image must be kept"
        );
        assert!(
            load_from(&root2, &secret, &fid(1256)).is_empty(),
            "257th image (higher base) must be dropped"
        );

        reset();
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root2);
    }
}
