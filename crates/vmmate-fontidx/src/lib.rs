//! The controller's host font face cache (`VMMFACE1`) and font index (`VMMFIDX1`), files every
//! GUI process of an environment maps so that win32u does not parse the Mac's fonts and the
//! engine's data fonts in each process.
//!
//! Implementation of docs/specs/controller-font-index.md (sections 3 to 6.1) and the
//! index side of docs/specs/font-metrics-helper.md (sections 2 to 8). The metrics,
//! the face types 2 and 3 and the choice between types 1 and 3 come from the font metrics helper,
//! a separate program this crate only talks to ([`helper`]).
//!
//! Parsing never panics on any input: every read is bounds-checked (`get`, checked arithmetic;
//! the crate's own lints below forbid indexing and unwrapping). Both build profiles abort on a
//! panic, so nothing could be caught: no input may make this code panic.
//!
//! On the launch path both files together get [`LAUNCH_BUDGET`] of wall time: a build that is
//! not done by then goes on in the background at low priority and stores its file once it is
//! complete, and that launch goes on without the file (decided 11 Nov 2026).

#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic
    )
)]

pub mod faces;
pub mod helper;
pub mod index;
mod le;
pub mod sfnt;
pub mod source;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod synth;

use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use source::{FontFile, NotOpened};

/// Whether a host font file's canonical path is one the sandbox lets an environment read
/// (FONT-1; the controller passes `policy::SYSTEM_READ`).
pub type HostOk = fn(&Path) -> bool;

/// Our revision of the face cache's contents: bumped whenever the same inputs could give other
/// bytes. It is the `<n>` of the file name and part of its fingerprint (section 4.3).
pub const FACES_REVISION: u32 = 1;
/// The same for the index.
pub const INDEX_REVISION: u32 = 1;
/// The format tag of section 4.3: the first input of both fingerprints, so that no file the
/// earlier implementation wrote can match.
pub const CLEAN_ROOM_TAG: &[u8] = b"vmmate-clean-room-fc-1";
/// Parser threads at most (section 4.3).
const MAX_THREADS: usize = 8;
/// Data font directory entries at most; a directory with more gets no index.
pub const MAX_DATA_FILES: usize = 4096;
/// The wall time a launch gives the face cache and the index together.
pub const LAUNCH_BUDGET: Duration = Duration::from_secs(5);
/// How long a cache file that is not the newest of its kind stays (pruning, section 4.3).
const KEEP_FOR: Duration = Duration::from_secs(7 * 24 * 3600);
/// A cache file written this recently is never pruned.
const NEVER_BEFORE: Duration = Duration::from_secs(24 * 3600);
/// Cache files per directory beyond which the oldest of the others go.
const MAX_KEPT: usize = 64;
/// A temporary file older than this is left over from a build that never finished.
const STALE_TMP: Duration = Duration::from_secs(3600);
/// Bytes one build may read from font files, all files together. The face rules read
/// table directories, `name` tables and the tables a blob copies; a hostile font cannot make a
/// build read more than this.
pub const MAX_BUILD_READS: u64 = 1 << 30;
/// Directory entries pruning looks at, at most.
const MAX_PRUNE_SCAN: usize = 10_000;

/// A 64-bit FNV-1a hash over length-prefixed fields: the fingerprints of section 4.3.
pub struct Fingerprint(u64);

impl Default for Fingerprint {
    fn default() -> Self {
        Fingerprint(0xcbf2_9ce4_8422_2325)
    }
}

impl Fingerprint {
    fn raw(&mut self, b: &[u8]) {
        for &x in b {
            self.0 ^= u64::from(x);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    pub fn bytes(mut self, b: &[u8]) -> Self {
        self.raw(&(b.len() as u64).to_le_bytes());
        self.raw(b);
        self
    }

    pub fn u64(self, v: u64) -> Self {
        self.bytes(&v.to_le_bytes())
    }

    pub fn finish(&self) -> u64 {
        self.0
    }
}

/// Lower the calling thread's priority: a build that runs on after its launch stopped waiting
/// (decision (a)). Utility QoS on the Mac, nice 10 on Linux.
fn lower_priority() {
    #[cfg(target_os = "macos")]
    // SAFETY: changes only the calling thread's own QoS class.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    #[cfg(target_os = "linux")]
    // SAFETY: setpriority on the calling thread's own id.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, 10);
    }
}

/// Map `f` over `items` on up to [`MAX_THREADS`] threads (never more than items), results in
/// input order. A worker lowers its priority once `late` is set.
fn par_map<T: Sync, R: Send>(
    items: &[T],
    late: &AtomicBool,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<Option<R>> {
    let threads = MAX_THREADS.min(items.len());
    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut lowered = false;
                loop {
                    if !lowered && late.load(Ordering::Relaxed) {
                        lower_priority();
                        lowered = true;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else {
                        break;
                    };
                    let r = f(item);
                    if let Ok(mut d) = done.lock() {
                        d.push((i, r));
                    }
                }
            });
        }
    });
    let mut out: Vec<Option<R>> = Vec::with_capacity(items.len());
    out.resize_with(items.len(), || None);
    for (i, r) in done.into_inner().unwrap_or_default() {
        if let Some(slot) = out.get_mut(i) {
            *slot = Some(r);
        }
    }
    out
}

/// The non-empty entries of a NUL-separated host font list.
pub fn host_paths(list: &[u8]) -> Vec<&[u8]> {
    list.split(|&b| b == 0).filter(|p| !p.is_empty()).collect()
}

/// A host font file's canonical path when it passes FONT-1: under the sandbox's read folders
/// (`host_ok`) and a regular file of 1 byte to 256 MiB. The helper is sent this path; the
/// file itself is opened later, one at a time per worker, and checked again on its descriptor.
fn host_file(path: &[u8], host_ok: HostOk) -> Option<PathBuf> {
    let canon = std::fs::canonicalize(Path::new(OsStr::from_bytes(path))).ok()?;
    (host_ok(&canon) && font_sized(&canon)).then_some(canon)
}

/// A data font file's canonical path (`<dir>/<name>` canonicalised, so a link is followed)
/// when it passes FONT-1.
fn data_file(dir: &Path, name: &[u8]) -> Option<PathBuf> {
    let canon = std::fs::canonicalize(dir.join(OsStr::from_bytes(name))).ok()?;
    font_sized(&canon).then_some(canon)
}

/// A regular file of 1 byte to [`source::MAX_FILE`] (FONT-1), by `stat`.
fn font_sized(canon: &Path) -> bool {
    std::fs::symlink_metadata(canon)
        .is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= source::MAX_FILE)
}

/// Open a file a worker reads; `None` when it stays in-process, and `exhausted` set when
/// the process ran out of descriptors (the build is then incomplete).
fn open_font(canon: &Path, exhausted: &AtomicBool) -> Option<FontFile> {
    match FontFile::open(canon, false) {
        Ok(f) => Some(f),
        Err(NotOpened::Exhausted) => {
            exhausted.store(true, Ordering::Relaxed);
            None
        }
        Err(NotOpened::Refused) => None,
    }
}

/// The face cache for a host font list (section 4.1); `None` when it would exceed its cap or
/// the process ran out of descriptors (nothing is stored then, and a later launch tries again).
pub fn build_face_cache(list: &[u8], host_ok: HostOk) -> Option<Vec<u8>> {
    build_face_cache_late(list, host_ok, &AtomicBool::new(false))
}

fn build_face_cache_late(list: &[u8], host_ok: HostOk, late: &AtomicBool) -> Option<Vec<u8>> {
    let paths = host_paths(list);
    let budget = sfnt::Budget::new(faces::MAX_CACHE as u64);
    let reads = sfnt::Budget::new(MAX_BUILD_READS);
    let exhausted = AtomicBool::new(false);
    let faces = par_map(&paths, late, |p| {
        let f = open_font(&host_file(p, host_ok)?, &exhausted)?;
        sfnt::file_faces(
            &sfnt::Charged {
                src: &f,
                budget: &reads,
            },
            &budget,
        )
    });
    if budget.over() || reads.over() || exhausted.load(Ordering::Relaxed) {
        return None;
    }
    let records: Vec<faces::FileRecord> = paths
        .iter()
        .zip(faces)
        .map(|(p, f)| faces::FileRecord {
            path: p,
            faces: f.flatten(),
        })
        .collect();
    faces::build(&records)
}

/// A regular file of the engine's data font directory (section 4.2), with what its fingerprint
/// covers (section 4.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataFile {
    pub name: Vec<u8>,
    pub ino: u64,
    pub size: u64,
    pub mtime: (i64, i64),
}

/// The engine's data font directory `<wine_root>/share/wine/fonts`: its canonical path and its
/// regular files (after following links), sorted by the bytes of their names. `None`: there is
/// none (no data files). `Err`: it holds more than [`MAX_DATA_FILES`] entries (no index).
#[allow(
    clippy::result_unit_err,
    reason = "the only error is 'too many', no index"
)]
pub fn data_files(wine_root: &Path) -> Result<Option<(PathBuf, Vec<DataFile>)>, ()> {
    let Ok(dir) = std::fs::canonicalize(wine_root.join("share/wine/fonts")) else {
        return Ok(None);
    };
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(None);
    };
    let mut files = Vec::new();
    for (n, e) in rd.enumerate() {
        if n >= MAX_DATA_FILES {
            return Err(());
        }
        let Ok(e) = e else { continue };
        let Ok(m) = std::fs::metadata(e.path()) else {
            continue;
        };
        if m.is_file() {
            files.push(DataFile {
                name: e.file_name().as_bytes().to_vec(),
                ino: m.ino(),
                size: m.size(),
                mtime: (m.mtime(), m.mtime_nsec()),
            });
        }
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Some((dir, files)))
}

/// A fingerprint started with the format tag (section 4.3, the first input), or without it
/// (the tests' stand-in for a file another implementation wrote).
fn tagged(tag: Option<&[u8]>) -> Fingerprint {
    match tag {
        Some(t) => Fingerprint::default().bytes(t),
        None => Fingerprint::default(),
    }
}

/// The face cache's fingerprint (section 4.3): the format tag, the format, our revision and
/// the host font set's fingerprint.
pub fn faces_fingerprint(host_fp: u64) -> u64 {
    faces_fingerprint_tagged(Some(CLEAN_ROOM_TAG), host_fp)
}

fn faces_fingerprint_tagged(tag: Option<&[u8]>, host_fp: u64) -> u64 {
    tagged(tag)
        .bytes(faces::MAGIC)
        .u64(u64::from(FACES_REVISION))
        .u64(host_fp)
        .finish()
}

/// The helper file as the index's fingerprint sees it: size and modification time (seconds,
/// nanoseconds) (CACHE-2).
pub type HelperFile = (u64, (i64, i64));

/// The helper file at `path`; `None` when it is missing. Only `stat`: the helper runs only
/// while an index is built (IDX-7).
pub fn helper_file(path: &Path) -> Option<HelperFile> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), (m.mtime(), m.mtime_nsec())))
}

/// The index's fingerprint (section 4.3, CACHE-2): the format tag, format version, our
/// revision, the host font set, the data directory and each of its files, and the helper file's
/// size and modification time (`None`: no helper file).
pub fn index_fingerprint(
    host_fp: u64,
    data: Option<&(PathBuf, Vec<DataFile>)>,
    helper: Option<HelperFile>,
) -> u64 {
    index_fingerprint_tagged(Some(CLEAN_ROOM_TAG), host_fp, data, helper)
}

fn index_fingerprint_tagged(
    tag: Option<&[u8]>,
    host_fp: u64,
    data: Option<&(PathBuf, Vec<DataFile>)>,
    helper: Option<HelperFile>,
) -> u64 {
    let mut f = tagged(tag)
        .bytes(index::MAGIC)
        .u64(u64::from(index::VERSION))
        .u64(u64::from(INDEX_REVISION))
        .u64(host_fp);
    match data {
        Some((dir, files)) => {
            f = f.bytes(dir.as_os_str().as_bytes()).u64(files.len() as u64);
            for d in files {
                f = f
                    .bytes(&d.name)
                    .u64(d.ino)
                    .u64(d.size)
                    .u64(d.mtime.0 as u64)
                    .u64(d.mtime.1 as u64);
            }
        }
        None => f = f.bytes(b"no data directory"),
    }
    match helper {
        Some((size, (s, ns))) => f
            .bytes(b"helper file")
            .u64(size)
            .u64(s as u64)
            .u64(ns as u64)
            .finish(),
        None => f.bytes(b"no helper file").finish(),
    }
}

/// The engine key of an index file's name (section 4.3): the format tag and the canonical path
/// of the engine's data font directory, nothing when there is none.
pub fn engine_key(data_dir: Option<&Path>) -> u64 {
    let f = tagged(Some(CLEAN_ROOM_TAG));
    match data_dir {
        Some(d) => f.bytes(d.as_os_str().as_bytes()),
        None => f,
    }
    .finish()
}

/// The fingerprint a degraded build is written under (CACHE-3): the normal one, the word and
/// the hour (UTC, hours since 1970).
pub fn degraded_fingerprint(fp: u64, hour: u64) -> u64 {
    Fingerprint::default()
        .u64(fp)
        .bytes(b"degraded")
        .u64(hour)
        .finish()
}

/// What the index side knows of a file by itself: whether it starts with `MZ`, and for an sfnt
/// or collection (FONT-3) each face's directory offset and blob (FONT-6 accepted) or `None`.
struct Own {
    mz: bool,
    faces: Option<Vec<(u64, Option<Vec<u8>>)>>,
}

/// `None`: the file's blobs exceed [`sfnt::MAX_FILE_BLOBS`] or the build's budget, and it stays
/// in-process.
fn own_view(f: &FontFile, budget: &sfnt::Budget, reads: &sfnt::Budget) -> Option<Own> {
    let src = sfnt::Charged {
        src: f,
        budget: reads,
    };
    let faces = match sfnt::face_offsets(&src) {
        None => None,
        Some(offs) => {
            let blobs = sfnt::face_blobs(&src, &offs, budget)?;
            Some(offs.into_iter().zip(blobs).collect())
        }
    };
    Some(Own {
        mz: f.starts_with(b"MZ"),
        faces,
    })
}

/// The index side's own entries for a file when there is no helper: type 1 without metrics for
/// every face when FONT-3 and FONT-6 accept them all (IDX-6), else in-process.
fn own_entries(own: &Own) -> Option<Vec<index::Entry>> {
    let faces = own.faces.as_ref()?;
    let declared = u32::try_from(faces.len()).ok()?;
    faces
        .iter()
        .map(|(_, b)| {
            Some(index::Entry {
                face_type: 1,
                declared,
                metrics: None,
                payload: b.clone()?,
            })
        })
        .collect()
}

/// The entries for a file the helper answered with faces, when its view and ours agree (IDX-4,
/// IDX-5); `None`: the file is in-process.
fn helper_entries(own: &Own, faces: &[helper::Face]) -> Option<Vec<index::Entry>> {
    let declared = faces.first().map_or(0, |f| f.declared);
    if faces.iter().any(|f| f.declared != declared) || faces.len() > declared as usize {
        return None;
    }
    let mut out = Vec::with_capacity(faces.len());
    for (i, f) in faces.iter().enumerate() {
        let mine = own.faces.as_ref();
        // where FONT-3 reads the file, the helper's sfnt faces must be its faces
        let same_face = || {
            mine.is_none_or(|m| {
                m.len() == declared as usize
                    && m.get(i)
                        .is_some_and(|(o, _)| *o == u64::from(f.sfnt_offset))
            })
        };
        let payload = match f.face_type {
            1 if mine.is_some() && same_face() && !own.mz => {
                mine.and_then(|m| m.get(i)).and_then(|(_, b)| b.clone())?
            }
            3 if !own.mz && same_face() => f.payload.clone(),
            2 if own.mz => f.payload.clone(),
            _ => return None,
        };
        out.push(index::Entry {
            face_type: f.face_type,
            declared,
            metrics: f.metrics,
            payload,
        });
    }
    Some(out)
}

/// The result of an index build.
#[derive(Debug, Default)]
pub struct IndexBuild {
    /// The index; `None` when it would exceed its cap.
    pub bytes: Option<Vec<u8>>,
    /// Degraded (CACHE-3): the batch hit IDX-6 or exited with status 5, an existing helper could
    /// not be used for a reason that may be temporary, or the process ran out of descriptors.
    pub degraded: bool,
    /// Whether the helper's batch ran.
    pub helper_ran: bool,
    /// The helper's `--version` line, for the log (CACHE-2).
    pub version: Option<String>,
    /// The start of the helper's standard error.
    pub stderr: String,
}

/// Build the index for the data files of `data` and the host font list (section 4.2), asking
/// the helper at `helper` for metrics and face types (font-metrics-helper.md section 6). The
/// files are read by at most [`MAX_THREADS`] workers, one open file each.
pub fn build_index(
    data: Option<&(PathBuf, Vec<DataFile>)>,
    list: &[u8],
    host_ok: HostOk,
    helper: Option<&Path>,
) -> IndexBuild {
    build_index_late(data, list, host_ok, helper, &AtomicBool::new(false))
}

fn build_index_late(
    data: Option<&(PathBuf, Vec<DataFile>)>,
    list: &[u8],
    host_ok: HostOk,
    helper: Option<&Path>,
    late: &AtomicBool,
) -> IndexBuild {
    let (dir, data_files): (&[u8], &[DataFile]) = match data {
        Some((d, f)) => (d.as_os_str().as_bytes(), f),
        None => (b"", &[]),
    };
    let hosts = host_paths(list);
    // every file in index order: data files first, then host files
    let mut names: Vec<&[u8]> = data_files.iter().map(|d| d.name.as_slice()).collect();
    names.extend(hosts.iter().copied());
    let n_data = data_files.len();
    let files: Vec<Option<PathBuf>> = names
        .iter()
        .enumerate()
        .map(|(i, name)| match data {
            Some((d, _)) if i < n_data => data_file(d, name),
            _ if i < n_data => None,
            _ => host_file(name, host_ok),
        })
        .collect();
    // IDX-1: one request per file that passed FONT-1, in index order; a canonical path the
    // protocol cannot carry is not sent, and its file stays in-process
    let sendable = |p: &Path| {
        let b = p.as_os_str().as_bytes();
        b.len() <= helper::MAX_PATH && std::str::from_utf8(b).is_ok()
    };
    let asked: Vec<usize> = files
        .iter()
        .enumerate()
        .filter(|(_, p)| p.as_deref().is_some_and(sendable))
        .map(|(i, _)| i)
        .collect();
    let mut out = IndexBuild::default();
    // IDX-6: a missing helper file or another protocol gives the no-helper index, kept; every
    // other failure to use an existing helper may be temporary and makes the build degraded
    let helper = match helper.map(helper::probe) {
        None | Some(helper::Probe::Missing | helper::Probe::OtherProtocol) => None,
        Some(helper::Probe::Failed) => {
            out.degraded = true;
            None
        }
        Some(helper::Probe::Ready(h)) => {
            out.version = Some(h.version.clone());
            Some(h)
        }
    };
    let mut use_helper = helper.is_some();
    let mut answers: Vec<Option<helper::Answer>> = vec![None; names.len()];
    let budget = sfnt::Budget::new(index::MAX_INDEX as u64);
    let reads = sfnt::Budget::new(MAX_BUILD_READS);
    let exhausted = AtomicBool::new(false);
    let own: Vec<Option<Option<Own>>> = std::thread::scope(|s| {
        let batch = helper.as_ref().map(|h| {
            let reqs: Vec<&[u8]> = asked
                .iter()
                .filter_map(|&i| files.get(i)?.as_deref())
                .map(|p| p.as_os_str().as_bytes())
                .collect();
            s.spawn(move || helper::run(&h.path, &reqs))
        });
        let own = par_map(&files, late, |p| {
            own_view(&open_font(p.as_deref()?, &exhausted)?, &budget, &reads)
        });
        match batch.map(|t| t.join()) {
            None => {}
            Some(Ok(b)) => {
                out.helper_ran = b.started;
                out.degraded |= b.degraded || !b.started;
                use_helper = b.started;
                out.stderr = b.stderr;
                for (&i, a) in asked.iter().zip(b.answers) {
                    if let Some(slot) = answers.get_mut(i) {
                        *slot = a;
                    }
                }
            }
            Some(Err(_)) => out.degraded = true,
        }
        own
    });
    if exhausted.load(Ordering::Relaxed) {
        out.degraded = true;
    }
    if budget.over() || reads.over() {
        return out;
    }
    let mut records: Vec<index::Record> = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        let own = own.get(i).and_then(|o| o.as_ref()).and_then(|o| o.as_ref());
        let faces = match (own, use_helper, answers.get_mut(i).and_then(Option::take)) {
            (None, _, _) => None,
            (Some(own), false, _) => own_entries(own),
            (Some(_), true, None | Some(helper::Answer::InProcess)) => None,
            (Some(own), true, Some(helper::Answer::Faces(f))) => helper_entries(own, &f),
        };
        records.push(index::Record {
            name: name.to_vec(),
            faces,
        });
    }
    let host_records = records.split_off(n_data.min(records.len()));
    out.bytes = index::build(dir, &records, &host_records);
    out
}

/// Read `path` (no link followed, at most `cap` bytes) and keep it when `valid` accepts it.
fn existing(path: &Path, cap: usize, valid: fn(&[u8]) -> bool) -> bool {
    use std::io::Read;
    let Ok(f) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    else {
        return false;
    };
    if !f
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= cap as u64)
    {
        return false;
    }
    let mut b = Vec::new();
    f.take(cap as u64 + 1).read_to_end(&mut b).is_ok() && valid(&b)
}

/// Write `bytes` to `dir/name` through `.<name without its extension>-<pid>.tmp` in the same
/// directory and a rename (section 4.3); `None` when that fails (the temporary file is removed).
pub fn store(dir: &Path, name: &str, bytes: &[u8]) -> Option<PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(dir).ok()?;
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    let tmp = dir.join(format!(".{stem}-{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let fin = dir.join(name);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes))
        .and_then(|()| std::fs::rename(&tmp, &fin));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(fin)
}

/// `<16 hex digits>-<decimal>`: the stem of the face cache's file names, and of the index's after
/// its engine key.
fn our_stem(stem: &str) -> bool {
    stem.split_once('-')
        .is_some_and(|(fp, n)| hex16(fp) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What pruning makes of a directory entry's name (section 4.3, pruning).
#[derive(PartialEq, Eq)]
enum Named {
    /// A file of the first point's form: its group (the engine key in `font-index`; one group in
    /// `font-faces`) and whether it is degraded.
    Ours(Option<String>, bool),
    /// `.*.tmp`.
    Tmp,
    /// Neither form.
    Other,
}

/// `<16 hex>-<n>.faces`; `<engine>-<16 hex>-<n>.index` and `<engine>-<16 hex>-<n>-degraded.index`.
fn named(name: &str, ext: &str) -> Named {
    if name.len() > ".tmp".len() && name.starts_with('.') && name.ends_with(".tmp") {
        return Named::Tmp;
    }
    let Some(stem) = name.strip_suffix(ext).and_then(|s| s.strip_suffix('.')) else {
        return Named::Other;
    };
    if ext != "index" {
        return if our_stem(stem) {
            Named::Ours(None, false)
        } else {
            Named::Other
        };
    }
    let (stem, degraded) = match stem.strip_suffix("-degraded") {
        Some(s) => (s, true),
        None => (stem, false),
    };
    match stem.split_once('-') {
        Some((engine, rest)) if hex16(engine) && our_stem(rest) => {
            Named::Ours(Some(engine.to_string()), degraded)
        }
        _ => Named::Other,
    }
}

/// Prune a cache directory `<home>/cache/<font-faces|font-index>` after a successful write of `keep`
/// (section 4.3, pruning). Entries are judged by their names and `lstat` alone, never their contents.
/// In each group the newest complete and the newest degraded file stay; any other file (a group's, a
/// regular file or link of neither form) goes once it is more than [`KEEP_FOR`] old; `.*.tmp` files go
/// after [`STALE_TMP`]; beyond [`MAX_KEPT`] files the oldest of those not kept go. A file modified
/// within [`NEVER_BEFORE`], the file just written and directories always stay, and a link is removed as
/// a link.
///
/// Nothing outside the directory is ever deleted (step 6, verify V1): `cache` and the directory itself
/// are opened without following a link (a linked one is refused), listed from that descriptor and
/// judged and removed relative to it, so swapping either for a link mid-prune changes nothing. The
/// home directory itself is the controller's own and may be a link.
///
/// Accepted race (verify V2): between the `lstat` and the `unlinkat`, another controller may rename a
/// fresh file onto a name judged old, and that file is deleted; the next launch then builds it
/// again (slower, never wrong).
fn prune(dir: &Path, ext: &str, keep: &Path) {
    let Some(fd) = cache_dir(dir) else {
        return;
    };
    let keep = keep.file_name().map(OsStrExt::as_bytes).unwrap_or_default();
    prune_at(&fd, ext, keep);
}

/// `dir` (`<home>/cache/<name>`) as a descriptor, its last two components opened without following
/// a link.
fn cache_dir(dir: &Path) -> Option<OwnedFd> {
    let sub = dir.file_name()?;
    let cache = dir.parent()?;
    let home = open_dir(None, cache.parent()?.as_os_str(), true)?;
    let cache = open_dir(Some(&home), cache.file_name()?, false)?;
    open_dir(Some(&cache), sub, false)
}

/// Open the directory `name` relative to `at` (or the current directory), following a link only
/// when `follow` is set.
fn open_dir(at: Option<&OwnedFd>, name: &OsStr, follow: bool) -> Option<OwnedFd> {
    let c = CString::new(name.as_bytes()).ok()?;
    let nofollow = if follow { 0 } else { libc::O_NOFOLLOW };
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | nofollow;
    // SAFETY: `c` is NUL-terminated and outlives the call; `at` is an open descriptor.
    let fd = unsafe {
        libc::openat(
            at.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd),
            c.as_ptr(),
            flags,
        )
    };
    // SAFETY: a descriptor openat just returned, owned by nobody else.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The regular files and links of the directory `dir` (at most [`MAX_PRUNE_SCAN`] entries read): name,
/// whether it is a regular file, and its modification time, by `fstatat(AT_SYMLINK_NOFOLLOW)`.
fn list_at(dir: &OwnedFd) -> Vec<(CString, bool, SystemTime)> {
    let mut out = Vec::new();
    // SAFETY: duplicates an open descriptor; the copy is handed to the directory stream below.
    let dup = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return out;
    }
    // SAFETY: `dup` is an open directory descriptor of ours; on success the stream owns it.
    let stream = unsafe { libc::fdopendir(dup) };
    if stream.is_null() {
        // SAFETY: fdopendir failed, so `dup` is still ours to close.
        unsafe { libc::close(dup) };
        return out;
    }
    for _ in 0..MAX_PRUNE_SCAN {
        // SAFETY: `stream` is open; the entry stays valid until the next readdir on it.
        let e = unsafe { libc::readdir(stream) };
        if e.is_null() {
            break;
        }
        // SAFETY: `d_name` is a NUL-terminated name inside the entry.
        let name = unsafe { CStr::from_ptr((*e).d_name.as_ptr()) }.to_owned();
        if matches!(name.as_bytes(), b"." | b"..") {
            continue;
        }
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `name` is NUL-terminated, `st` is writable and only read after success.
        let r = unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if r != 0 {
            continue;
        }
        // SAFETY: fstatat succeeded and filled `st`.
        let st = unsafe { st.assume_init() };
        let kind = st.st_mode & libc::S_IFMT;
        if kind != libc::S_IFREG && kind != libc::S_IFLNK {
            continue;
        }
        let modified = u64::try_from(st.st_mtime)
            .ok()
            .and_then(|s| {
                let ns = u32::try_from(st.st_mtime_nsec)
                    .unwrap_or(0)
                    .min(999_999_999);
                SystemTime::UNIX_EPOCH.checked_add(Duration::new(s, ns))
            })
            .unwrap_or(SystemTime::UNIX_EPOCH);
        out.push((name, kind == libc::S_IFREG, modified));
    }
    // SAFETY: closes the stream we opened, and with it `dup`.
    unsafe { libc::closedir(stream) };
    out
}

/// Remove the entry `name` of the directory `dir` (a link as a link).
fn unlink_at(dir: &OwnedFd, name: &CStr) -> bool {
    // SAFETY: `name` is NUL-terminated and `dir` an open descriptor.
    unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) == 0 }
}

#[cfg(test)]
thread_local! {
    /// Run once between listing and deleting (the tests' directory swap).
    static AFTER_LIST: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// [`prune`] on an open directory; `keep` is the name of the file just written.
fn prune_at(dir: &OwnedFd, ext: &str, keep: &[u8]) {
    let now = SystemTime::now();
    let age = |t: SystemTime| now.duration_since(t).unwrap_or(Duration::ZERO);
    let mut ours: Vec<(Option<String>, bool, SystemTime, CString)> = Vec::new();
    // files step 2 does not keep
    let mut others: Vec<(SystemTime, CString)> = Vec::new();
    let entries = list_at(dir);
    #[cfg(test)]
    AFTER_LIST.with(|h| {
        if let Some(f) = h.borrow_mut().take() {
            f();
        }
    });
    for (name, regular, modified) in entries {
        let named = std::str::from_utf8(name.as_bytes()).map_or(Named::Other, |n| named(n, ext));
        match named {
            Named::Tmp => {
                if age(modified) > STALE_TMP {
                    unlink_at(dir, &name);
                }
            }
            Named::Ours(group, degraded) if regular => ours.push((group, degraded, modified, name)),
            _ => others.push((modified, name)),
        }
    }
    ours.sort_by_key(|f| std::cmp::Reverse(f.2));
    let mut newest: HashSet<(Option<String>, bool)> = HashSet::new();
    let mut kept = 0usize;
    for (group, degraded, modified, name) in ours {
        if newest.insert((group, degraded)) || name.as_bytes() == keep {
            kept += 1;
        } else {
            others.push((modified, name));
        }
    }
    others.retain(|(modified, name)| {
        !(age(*modified) > KEEP_FOR && name.as_bytes() != keep && unlink_at(dir, name))
    });
    others.sort_by_key(|o| o.0);
    let mut total = kept + others.len();
    for (modified, name) in &others {
        if total <= MAX_KEPT {
            break;
        }
        if age(*modified) > NEVER_BEFORE && name.as_bytes() != keep && unlink_at(dir, name) {
            total -= 1;
        }
    }
}

/// Files this process has checked or written, dropped when they vanish (section 4.3).
static KNOWN: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// The first of `candidates` that is known or on disk and valid.
fn reuse(candidates: &[PathBuf], cap: usize, valid: fn(&[u8]) -> bool) -> Option<PathBuf> {
    let mut known = KNOWN.lock().ok()?;
    let set = known.get_or_insert_with(HashSet::new);
    for p in candidates {
        if set.contains(p) {
            if std::fs::symlink_metadata(p).is_ok() {
                return Some(p.clone());
            }
            set.remove(p);
        }
        if existing(p, cap, valid) {
            set.insert(p.clone());
            return Some(p.clone());
        }
    }
    None
}

fn remember(p: &Path) {
    if let Ok(mut known) = KNOWN.lock() {
        known
            .get_or_insert_with(HashSet::new)
            .insert(p.to_path_buf());
    }
}

/// Homes with a build in progress in this process: one build per home at a time (face cache or
/// index), and a launch that finds one goes on without that file (section 4.3, launch budget).
static BUILDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Takes its home out of [`BUILDING`] when its build ends.
struct Building(PathBuf);

impl Drop for Building {
    fn drop(&mut self) {
        if let Ok(mut b) = BUILDING.lock() {
            b.retain(|d| *d != self.0);
        }
    }
}

/// How a launch's wait for a build ended.
enum Waited<R> {
    Done(R),
    /// Another build for the home is in progress (or no thread could be started).
    Busy,
    /// The deadline passed; the build goes on at low priority, stores its file when done and
    /// hands its result to the `orphan` callback of [`off_path`].
    Late,
}

/// The build is running, the launch has stopped waiting, or the result is on its way to the launch.
const RUNNING: u8 = 0;
const ABANDONED: u8 = 1;
const DELIVERED: u8 = 2;

/// Run `build` for `home` on a thread of its own and wait for it until `deadline`. A result the
/// launch no longer waits for goes to `orphan` on the build's thread (exactly one of the two gets
/// it). If the controller process exits first, the build ends with it and nothing is stored.
fn off_path<R: Send + 'static>(
    home: &Path,
    deadline: Instant,
    build: impl FnOnce(&AtomicBool) -> R + Send + 'static,
    orphan: impl FnOnce(R) + Send + 'static,
) -> Waited<R> {
    let Ok(mut building) = BUILDING.lock() else {
        return Waited::Busy;
    };
    if building.iter().any(|d| d == home) {
        return Waited::Busy;
    }
    building.push(home.to_path_buf());
    drop(building);
    let late = Arc::new(AtomicBool::new(false));
    let state = Arc::new(AtomicU8::new(RUNNING));
    let (tx, rx) = mpsc::channel();
    let (owned, l, st) = (home.to_path_buf(), Arc::clone(&late), Arc::clone(&state));
    let spawned = std::thread::Builder::new()
        .name("vmmate-fontidx".into())
        .spawn(move || {
            let done = Building(owned);
            let r = build(&l);
            // the home is free before anyone hears of the result, so that its next build (the
            // index after the face cache) is not refused
            drop(done);
            if st
                .compare_exchange(RUNNING, DELIVERED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let _ = tx.send(r);
            } else {
                orphan(r);
            }
        });
    if spawned.is_err() {
        drop(Building(home.to_path_buf()));
        return Waited::Busy;
    }
    if let Ok(r) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        return Waited::Done(r);
    }
    if state
        .compare_exchange(RUNNING, ABANDONED, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        late.store(true, Ordering::Relaxed);
        return Waited::Late;
    }
    // the result was handed over just as the deadline passed
    match rx.recv() {
        Ok(r) => Waited::Done(r),
        Err(_) => Waited::Busy,
    }
}

/// The face cache for the host font list (`home/cache/font-faces`), built when missing or stale
/// and waited for until `deadline` (decision (a)). `list` is asked for only when a build is
/// needed.
pub fn current_faces(
    home: &Path,
    host_fp: u64,
    list: impl FnOnce() -> Option<Vec<u8>>,
    host_ok: HostOk,
    deadline: Instant,
) -> Option<PathBuf> {
    current_faces_tagged(Some(CLEAN_ROOM_TAG), home, host_fp, list, host_ok, deadline)
}

fn current_faces_tagged(
    tag: Option<&[u8]>,
    home: &Path,
    host_fp: u64,
    list: impl FnOnce() -> Option<Vec<u8>>,
    host_ok: HostOk,
    deadline: Instant,
) -> Option<PathBuf> {
    let fp = faces_fingerprint_tagged(tag, host_fp);
    let dir = home.join("cache/font-faces");
    let digits = format!("{fp:016x}");
    let name = format!("{digits}-{FACES_REVISION}.faces");
    let path = dir.join(&name);
    if let Some(p) = reuse(std::slice::from_ref(&path), faces::MAX_CACHE, faces::valid) {
        return Some(p);
    }
    let list = list()?;
    let d = dir.clone();
    let built = off_path(
        home,
        deadline,
        move |late| {
            let bytes = build_face_cache_late(&list, host_ok, late)?;
            let p = store(&d, &name, &bytes)?;
            prune(&d, "faces", &p);
            remember(&p);
            Some(p)
        },
        |_| {},
    );
    match built {
        Waited::Done(p) => p,
        Waited::Busy | Waited::Late => None,
    }
}

/// What [`current_index`] did, for the controller's log.
#[derive(Debug, Default, Clone)]
pub struct IndexOutcome {
    pub path: Option<PathBuf>,
    /// An index was built now (not reused).
    pub built: bool,
    pub degraded: bool,
    /// The build was still running at the deadline, or another one was: it goes on in the
    /// background and this launch has no index.
    pub pending: bool,
    pub helper_ran: bool,
    /// The helper's `--version` line when it ran.
    pub version: Option<String>,
    pub stderr: String,
    /// The build's own wall time, store included.
    pub build_ms: u64,
}

/// The font index for the engine under `wine_root` and the host font list
/// (`home/cache/font-index`), built when missing or stale and waited for until `deadline`
/// (decision (a)); `helper` is the helper's location ([`helper::locate`]). No helper process
/// starts unless an index is built (CACHE-2, IDX-7). Every finished build is given to `log`, on the
/// launch's thread when it waited for it, else on the build's own thread when it finishes in the
/// background.
#[allow(
    clippy::too_many_arguments,
    reason = "each input of section 4.3 and the launch budget"
)]
pub fn current_index(
    home: &Path,
    wine_root: &Path,
    host_fp: u64,
    list: impl FnOnce() -> Option<Vec<u8>>,
    host_ok: HostOk,
    helper: Option<&Path>,
    deadline: Instant,
    log: fn(&IndexOutcome),
) -> IndexOutcome {
    let out = IndexOutcome::default();
    let Ok(data) = data_files(wine_root) else {
        return out;
    };
    let fp = index_fingerprint(host_fp, data.as_ref(), helper.and_then(helper_file));
    let hour = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 3600);
    let dir = home.join("cache/font-index");
    let engine = engine_key(data.as_ref().map(|(d, _)| d.as_path()));
    let normal = format!("{engine:016x}-{fp:016x}-{INDEX_REVISION}.index");
    let degraded = format!(
        "{engine:016x}-{:016x}-{INDEX_REVISION}-degraded.index",
        degraded_fingerprint(fp, hour)
    );
    let candidates = [dir.join(&normal), dir.join(&degraded)];
    if let Some(p) = reuse(&candidates, index::MAX_INDEX, index::valid) {
        return IndexOutcome {
            path: Some(p),
            ..out
        };
    }
    let Some(list) = list() else {
        return out;
    };
    let helper = helper.map(Path::to_path_buf);
    let d = dir.clone();
    let built = off_path(
        home,
        deadline,
        move |late| {
            let t = Instant::now();
            let b = build_index_late(data.as_ref(), &list, host_ok, helper.as_deref(), late);
            let mut o = IndexOutcome {
                built: true,
                degraded: b.degraded,
                helper_ran: b.helper_ran,
                version: b.version,
                stderr: b.stderr,
                ..IndexOutcome::default()
            };
            if let Some(bytes) = b.bytes {
                let n = if b.degraded { &degraded } else { &normal };
                o.path = store(&d, n, &bytes);
                if let Some(p) = &o.path {
                    prune(&d, "index", p);
                    remember(p);
                }
            }
            o.build_ms = u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX);
            o
        },
        move |o| log(&o),
    );
    match built {
        Waited::Done(o) => {
            log(&o);
            o
        }
        Waited::Busy | Waited::Late => IndexOutcome {
            degraded: true,
            pending: true,
            ..out
        },
    }
}

#[cfg(test)]
mod tests;
