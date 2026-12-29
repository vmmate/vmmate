//! Live frame metrics of presenting windows (docs/designs/frame-metrics.md): the present
//! cadence per window, summarised over the last second, written as a small record file the
//! controller serves over MCP (`frame_stats`), and the text of the optional HUD.
//!
//! Record `<VMMATE_PERF_DIR>/<pid>-<hwnd hex>-<n>.perf`, 64 bytes, little-endian:
//! ```text
//!   0 magic "VMMP"   4 version (1)   8 hwnd (u64)   16 pid (u32)   20 sync interval (u32)
//!  24 presents (u64)  32 written at (u64, Unix ms)
//!  40 fps x 1000 (u32)  44 avg us (u32)  48 p99 us (u32)  52 max us (u32)
//!  56 FNV-1a 64 of bytes 0..56
//! ```
//! Record version 2, 96 bytes, written instead while a performance mode is on
//! (docs/designs/perfmode.md; a reader that knows only version 1 skips it, so a perfmode
//! number is never read as native FPS): bytes 0..56 as version 1 (version 2), then
//! ```text
//!  56 perf (u32: mode | scale << 8, vmmate-upscale profile::Perf::word)
//!  60 generated FPS x 1000 (u32, images generated and shown per second)
//!  64 generated (u64, cumulative)  72 upscaled presents (u64, cumulative)
//!  80 generated images not shown (u64, cumulative; 0 from writers that kept it reserved)
//!  88 FNV-1a 64 of bytes 0..88
//! ```
//! `fps` stays the app's presents (rendered); displayed = fps + generated FPS.
//!
//! Written with one `pwrite` of the whole record; a reader that races it sees a bad sum and
//! retries (or skips the record).
//!
//! Hitch record `<pid>-<hwnd hex>-<n>.hitch` beside it (docs/designs/zero-stutter.md; a
//! sidecar so readers of the 64-byte record above keep working), 128 bytes, little-endian,
//! cumulative since the window's first Present:
//! ```text
//!   0 magic "VMMH"   4 version (1)   8 hwnd (u64)   16 pid (u32)   20 threshold us (u32)
//!  24 frames (u64, intervals)  32 written at (u64, Unix ms)  40 hitches (u64)
//!  48 hitch us (u64, time above the median)  56 compile-wait frames (u64)
//!  64 compile waits (u64, the executor's)  72 skipped draws (u64, the executor's)
//!  80 histogram (8 x u32, frames per bucket of [`HIST_BOUNDS_MS`])  112 compile hitches (u32)
//! 116 reserved (u32)  120 FNV-1a 64 of bytes 0..120
//! ```
//! A hitch is a frame interval longer than twice the median interval of the last second and
//! at least [`HITCH_FLOOR_MS`] (before the first median: longer than [`HITCH_COLD_MS`]); a
//! compile-wait frame is one during which a draw waited for (or built) a pipeline.
//! `VMMATE_HITCH_LOG=1` also logs these per window on stderr every [`HITCH_LOG_EVERY`].
//!
//! Pure std: no Metal, so the controller reads records and the tests run anywhere.

use std::collections::HashMap;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MAGIC: &[u8; 4] = b"VMMP";
pub const VERSION: u32 = 1;
pub const RECORD: usize = 64;
pub const VERSION2: u32 = 2;
pub const RECORD2: usize = 96;
/// Intervals kept per window (a second at up to 512 FPS).
pub const RING: usize = 512;
/// The stats window.
pub const WINDOW_NS: u64 = 1_000_000_000;
/// Records (and the HUD) are refreshed at most this often.
pub const WRITE_EVERY: Duration = Duration::from_millis(250);

pub const HITCH_MAGIC: &[u8; 4] = b"VMMH";
pub const HITCH_VERSION: u32 = 1;
pub const HITCH_RECORD: usize = 128;
/// Upper bounds (ms) of the frame-time histogram's first buckets; the last bucket holds the
/// rest. With slack over 120 / 60 / 30 Hz so a refresh-paced interval stays in its bucket.
pub const HIST_BOUNDS_MS: [u64; 7] = [9, 18, 25, 35, 50, 100, 250];
pub const HIST: usize = HIST_BOUNDS_MS.len() + 1;
/// A hitch is at least this long (a 2x spike at 240 FPS is not a visible stutter).
pub const HITCH_FLOOR_MS: u64 = 25;
/// Before the first median (the first quarter second): intervals longer than this.
pub const HITCH_COLD_MS: u64 = 50;
/// `VMMATE_HITCH_LOG=1`: how often each window's hitch line is logged.
pub const HITCH_LOG_EVERY: Duration = Duration::from_secs(10);

/// Hitch accounting of one window (cumulative).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hitches {
    /// Frame intervals seen.
    pub frames: u64,
    pub hitches: u64,
    /// Time of the hitches above the median interval (ns).
    pub hitch_ns: u64,
    /// Frames during which a draw waited for a pipeline, and the hitches among them.
    pub compile_wait_frames: u64,
    pub compile_hitches: u64,
    pub hist: [u32; HIST],
}

/// The hitch threshold for median interval `median_ns` (0: no median yet).
pub fn hitch_threshold_ns(median_ns: u64) -> u64 {
    if median_ns == 0 {
        HITCH_COLD_MS * 1_000_000
    } else {
        median_ns.saturating_mul(2).max(HITCH_FLOOR_MS * 1_000_000)
    }
}

fn hist_bucket(iv_ns: u64) -> usize {
    HIST_BOUNDS_MS
        .iter()
        .position(|&b| iv_ns <= b * 1_000_000)
        .unwrap_or(HIST - 1)
}

/// One window's present cadence: the times of its last [`RING`] Presents.
pub struct FrameClock {
    /// Present times (ns, any monotonic origin), oldest first once full.
    times: Box<[u64; RING + 1]>,
    head: usize,
    len: usize,
    presents: u64,
    /// Median interval of the last stats refresh (0: none yet): the hitch threshold's base.
    median_ns: u64,
    hitches: Hitches,
}

impl Default for FrameClock {
    fn default() -> Self {
        FrameClock {
            times: Box::new([0; RING + 1]),
            head: 0,
            len: 0,
            presents: 0,
            median_ns: 0,
            hitches: Hitches::default(),
        }
    }
}

/// The last second of a window's Presents.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    pub fps: f64,
    pub avg_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
    pub presents: u64,
    /// Median interval of the second (ns; 0 without intervals).
    pub median_ns: u64,
}

impl FrameClock {
    /// A Present at `now_ns` (non-decreasing; an earlier time counts as `now` of the last).
    pub fn record(&mut self, now_ns: u64) {
        self.record_frame(now_ns, false);
    }

    /// [`Self::record`] of a frame during which a draw waited for a pipeline when
    /// `compile_wait` (counted, and its hitch attributed). O(1): the threshold comes from the
    /// last [`Self::set_median`].
    pub fn record_frame(&mut self, now_ns: u64, compile_wait: bool) {
        let last = self.last();
        let now = match last {
            Some(l) if now_ns < l => l,
            _ => now_ns,
        };
        let h = &mut self.hitches;
        if compile_wait {
            h.compile_wait_frames += 1;
        }
        if let Some(l) = last {
            let iv = now - l;
            h.frames += 1;
            let b = &mut h.hist[hist_bucket(iv)];
            *b = b.saturating_add(1);
            if iv > hitch_threshold_ns(self.median_ns) {
                h.hitches += 1;
                h.hitch_ns += iv - self.median_ns.min(iv);
                if compile_wait {
                    h.compile_hitches += 1;
                }
            }
        }
        self.times[self.head] = now;
        self.head = (self.head + 1) % self.times.len();
        self.len = (self.len + 1).min(self.times.len());
        self.presents += 1;
    }

    /// The hitch threshold's median (from a [`Self::stats`] refresh; 0 keeps the old one, as
    /// a second without intervals says nothing about the app's cadence).
    pub fn set_median(&mut self, median_ns: u64) {
        if median_ns != 0 {
            self.median_ns = median_ns;
        }
    }

    pub fn hitches(&self) -> Hitches {
        self.hitches
    }

    /// The current hitch threshold (ns).
    pub fn threshold_ns(&self) -> u64 {
        hitch_threshold_ns(self.median_ns)
    }

    fn last(&self) -> Option<u64> {
        (self.len > 0).then(|| self.times[(self.head + self.times.len() - 1) % self.times.len()])
    }

    /// Present times newest first.
    fn newest_first(&self) -> impl Iterator<Item = u64> + '_ {
        let n = self.times.len();
        (0..self.len).map(move |i| self.times[(self.head + n - 1 - i) % n])
    }

    /// Stats over the Presents of the second before `now_ns`. p99 is the nearest-rank
    /// percentile, so with 100 intervals or fewer in the second (60 FPS) it equals the max. No Present in that second:
    /// zero FPS (the app stopped presenting), the other fields zero too.
    pub fn stats(&self, now_ns: u64) -> Stats {
        let mut st = Stats {
            presents: self.presents,
            ..Stats::default()
        };
        let from = now_ns.saturating_sub(WINDOW_NS);
        let mut iv: Vec<u64> = Vec::with_capacity(self.len);
        let mut newer: Option<u64> = None;
        let mut first_in = None;
        for t in self.newest_first() {
            if let Some(n) = newer {
                // the interval ending at `n` counts when `n` lies in the window
                if n >= from {
                    iv.push(n - t);
                }
            }
            if t < from {
                break;
            }
            first_in = Some(t);
            newer = Some(t);
        }
        let (Some(newest), Some(_)) = (self.last(), first_in) else {
            return st;
        };
        if newest < from || iv.is_empty() {
            return st;
        }
        let total: u64 = iv.iter().sum();
        let avg_ns = total / iv.len() as u64;
        if avg_ns > 0 {
            st.fps = 1e9 / avg_ns as f64;
        }
        st.avg_us = (avg_ns / 1000).min(u32::MAX as u64) as u32;
        iv.sort_unstable();
        st.median_ns = iv[iv.len() / 2];
        let p99 = iv[((iv.len() * 99).div_ceil(100))
            .saturating_sub(1)
            .min(iv.len() - 1)];
        st.p99_us = (p99 / 1000).min(u32::MAX as u64) as u32;
        st.max_us = (iv[iv.len() - 1] / 1000).min(u32::MAX as u64) as u32;
        st
    }
}

fn fnv1a(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &x in b {
        h ^= x as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// A decoded record.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Record {
    pub hwnd: u64,
    pub pid: u32,
    pub sync_interval: u32,
    pub presents: u64,
    /// Unix ms when written.
    pub written_ms: u64,
    pub fps: f64,
    pub avg_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
    /// The performance mode (version 2; 0: off, a version 1 record).
    pub perf: u32,
    /// Generated images shown per second (version 2).
    pub gen_fps: f64,
    /// Generated images shown so far (version 2).
    pub generated: u64,
    /// Presents scaled up into a larger image so far (version 2).
    pub upscaled: u64,
    /// Generated images not shown so far: a generation failure or timeout, or a failed show
    /// (version 2).
    pub gen_skipped: u64,
}

impl Record {
    /// The bytes written: version 2 while a performance mode is on, else version 1.
    pub fn bytes(&self) -> Vec<u8> {
        if self.perf != 0 {
            self.encode_v2().to_vec()
        } else {
            self.encode().to_vec()
        }
    }

    pub fn encode_v2(&self) -> [u8; RECORD2] {
        let mut b = [0u8; RECORD2];
        b[..RECORD].copy_from_slice(&self.encode());
        b[4..8].copy_from_slice(&VERSION2.to_le_bytes());
        b[56..60].copy_from_slice(&self.perf.to_le_bytes());
        let gen_fps = (self.gen_fps * 1000.0).round().clamp(0.0, u32::MAX as f64) as u32;
        b[60..64].copy_from_slice(&gen_fps.to_le_bytes());
        b[64..72].copy_from_slice(&self.generated.to_le_bytes());
        b[72..80].copy_from_slice(&self.upscaled.to_le_bytes());
        b[80..88].copy_from_slice(&self.gen_skipped.to_le_bytes());
        let sum = fnv1a(&b[..88]);
        b[88..96].copy_from_slice(&sum.to_le_bytes());
        b
    }

    /// Displayed images per second: the app's presents plus the generated ones.
    pub fn displayed_fps(&self) -> f64 {
        self.fps + self.gen_fps
    }

    pub fn encode(&self) -> [u8; RECORD] {
        let mut b = [0u8; RECORD];
        b[0..4].copy_from_slice(MAGIC);
        b[4..8].copy_from_slice(&VERSION.to_le_bytes());
        b[8..16].copy_from_slice(&self.hwnd.to_le_bytes());
        b[16..20].copy_from_slice(&self.pid.to_le_bytes());
        b[20..24].copy_from_slice(&self.sync_interval.to_le_bytes());
        b[24..32].copy_from_slice(&self.presents.to_le_bytes());
        b[32..40].copy_from_slice(&self.written_ms.to_le_bytes());
        let fps = (self.fps * 1000.0).round().clamp(0.0, u32::MAX as f64) as u32;
        b[40..44].copy_from_slice(&fps.to_le_bytes());
        b[44..48].copy_from_slice(&self.avg_us.to_le_bytes());
        b[48..52].copy_from_slice(&self.p99_us.to_le_bytes());
        b[52..56].copy_from_slice(&self.max_us.to_le_bytes());
        let sum = fnv1a(&b[..56]);
        b[56..64].copy_from_slice(&sum.to_le_bytes());
        b
    }

    /// None: not a complete, consistent record of version 1 (64 bytes) or 2 (96 bytes).
    pub fn decode(b: &[u8]) -> Option<Record> {
        if (b.len() != RECORD && b.len() != RECORD2) || &b[..4] != MAGIC {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        let ok = match b.len() {
            RECORD => u32_at(4) == VERSION && u64_at(56) == fnv1a(&b[..56]),
            _ => u32_at(4) == VERSION2 && u64_at(88) == fnv1a(&b[..88]),
        };
        if !ok {
            return None;
        }
        let v2 = b.len() == RECORD2;
        Some(Record {
            perf: if v2 { u32_at(56) } else { 0 },
            gen_fps: if v2 { u32_at(60) as f64 / 1000.0 } else { 0.0 },
            generated: if v2 { u64_at(64) } else { 0 },
            upscaled: if v2 { u64_at(72) } else { 0 },
            gen_skipped: if v2 { u64_at(80) } else { 0 },
            hwnd: u64_at(8),
            pid: u32_at(16),
            sync_interval: u32_at(20),
            presents: u64_at(24),
            written_ms: u64_at(32),
            fps: u32_at(40) as f64 / 1000.0,
            avg_us: u32_at(44),
            p99_us: u32_at(48),
            max_us: u32_at(52),
        })
    }
}

/// A decoded hitch record (the `.hitch` sidecar).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HitchRecord {
    pub hwnd: u64,
    pub pid: u32,
    /// The hitch threshold when written (us).
    pub threshold_us: u32,
    /// Unix ms when written.
    pub written_ms: u64,
    pub hitches: Hitches,
    /// The executor's cumulative compile waits and skipped draws.
    pub compile_waits: u64,
    pub skipped_draws: u64,
}

impl HitchRecord {
    pub fn encode(&self) -> [u8; HITCH_RECORD] {
        let mut b = [0u8; HITCH_RECORD];
        let h = &self.hitches;
        b[0..4].copy_from_slice(HITCH_MAGIC);
        b[4..8].copy_from_slice(&HITCH_VERSION.to_le_bytes());
        b[8..16].copy_from_slice(&self.hwnd.to_le_bytes());
        b[16..20].copy_from_slice(&self.pid.to_le_bytes());
        b[20..24].copy_from_slice(&self.threshold_us.to_le_bytes());
        b[24..32].copy_from_slice(&h.frames.to_le_bytes());
        b[32..40].copy_from_slice(&self.written_ms.to_le_bytes());
        b[40..48].copy_from_slice(&h.hitches.to_le_bytes());
        b[48..56].copy_from_slice(&(h.hitch_ns / 1000).to_le_bytes());
        b[56..64].copy_from_slice(&h.compile_wait_frames.to_le_bytes());
        b[64..72].copy_from_slice(&self.compile_waits.to_le_bytes());
        b[72..80].copy_from_slice(&self.skipped_draws.to_le_bytes());
        for (i, v) in h.hist.iter().enumerate() {
            b[80 + 4 * i..84 + 4 * i].copy_from_slice(&v.to_le_bytes());
        }
        let ch = h.compile_hitches.min(u32::MAX as u64) as u32;
        b[112..116].copy_from_slice(&ch.to_le_bytes());
        let sum = fnv1a(&b[..120]);
        b[120..128].copy_from_slice(&sum.to_le_bytes());
        b
    }

    /// None: not a complete, consistent hitch record of this version.
    pub fn decode(b: &[u8]) -> Option<HitchRecord> {
        if b.len() != HITCH_RECORD || &b[..4] != HITCH_MAGIC {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        if u32_at(4) != HITCH_VERSION || u64_at(120) != fnv1a(&b[..120]) {
            return None;
        }
        let mut hist = [0u32; HIST];
        for (i, v) in hist.iter_mut().enumerate() {
            *v = u32_at(80 + 4 * i);
        }
        Some(HitchRecord {
            hwnd: u64_at(8),
            pid: u32_at(16),
            threshold_us: u32_at(20),
            written_ms: u64_at(32),
            hitches: Hitches {
                frames: u64_at(24),
                hitches: u64_at(40),
                hitch_ns: u64_at(48).saturating_mul(1000),
                compile_wait_frames: u64_at(56),
                compile_hitches: u64::from(u32_at(112)),
                hist,
            },
            compile_waits: u64_at(64),
            skipped_draws: u64_at(72),
        })
    }
}

/// The executor's cumulative counters a Present carries (`vmmate_gpu::PresentInfo`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecCounters {
    /// Draws that waited for (or built) their pipeline at first use.
    pub compile_waits: u64,
    /// Draws skipped instead of waiting (`VMMATE_SKIP_DRAW`).
    pub skipped_draws: u64,
    /// Presents scaled up into a larger image (performance mode's upscale; process total).
    pub upscaled: u64,
    /// Generated images shown (performance mode's interpolation; process total).
    pub generated: u64,
    /// Generated images not shown (process total).
    pub gen_skipped: u64,
}

/// The `VMMATE_HITCH_LOG=1` line of one window.
pub fn hitch_line(hwnd: u64, h: &Hitches, exec: &ExecCounters, threshold_ns: u64) -> String {
    let hist: Vec<String> = h.hist.iter().map(u32::to_string).collect();
    format!(
        "vmmate hitches hwnd {hwnd:x}: frames {} hitches {} (compile {}) hitch_ms {:.1} threshold_ms {:.1} compile_wait_frames {} compile_waits {} skipped_draws {} hist_ms<=9,18,25,35,50,100,250,more {}",
        h.frames,
        h.hitches,
        h.compile_hitches,
        h.hitch_ns as f64 / 1e6,
        threshold_ns as f64 / 1e6,
        h.compile_wait_frames,
        exec.compile_waits,
        exec.skipped_draws,
        hist.join(",")
    )
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// What `list` reads of the environment-writable record dir at most, so a guest that plants
/// many files cannot stall the controller's `frame_stats` (security audit V3).
pub const LIST_MAX_NAMES: usize = 4096;
pub const LIST_MAX_RECORDS: usize = 256;
/// Re-reads of torn records (a writer's pwrite racing the read) per `list` call, in all.
const LIST_MAX_RETRIES: usize = 8;

/// The state of one record file opened in the dir.
enum Read<const N: usize> {
    Ok([u8; N]),
    /// A regular file of exactly one record's size: a torn record may read whole next time.
    Retry,
    /// Anything else (not a regular file, another size, a link, gone): skipped.
    Skip,
}

/// One record's bytes of `name` in directory `dir`: only from a regular file of exactly that
/// size, opened relative to the directory without following a link (O_NOFOLLOW) or
/// blocking (O_NONBLOCK: a FIFO), so nothing planted there is followed or read whole.
fn read_record_at<const N: usize>(
    dir: &std::os::fd::OwnedFd,
    name: &std::ffi::CStr,
    valid: &dyn Fn(&[u8]) -> bool,
) -> Read<N> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: a valid directory descriptor and a NUL-terminated name; the descriptor
    // returned is owned below.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Read::Skip;
    }
    // SAFETY: fd was just opened and is owned by nobody else.
    let f = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let Ok(m) = f.metadata() else {
        return Read::Skip;
    };
    if !m.is_file() || m.len() != N as u64 {
        return Read::Skip;
    }
    let mut b = [0u8; N];
    use std::os::unix::fs::FileExt;
    match f.read_exact_at(&mut b, 0) {
        Ok(()) if valid(&b) => Read::Ok(b),
        Ok(()) => Read::Retry,
        Err(_) => Read::Skip,
    }
}

/// Every valid record in `dir`, a real directory (not a link: opened with O_NOFOLLOW and
/// listed through that descriptor, so the checked directory is the one read). At most
/// [`LIST_MAX_NAMES`] names are looked at and [`LIST_MAX_RECORDS`] records returned; a torn
/// record is read again a few times in all ([`LIST_MAX_RETRIES`]), then skipped.
pub fn list(dir: &Path) -> Vec<(PathBuf, Record)> {
    let mut v = list_files::<RECORD, Record>(dir, b".perf", Record::decode);
    v.extend(list_files::<RECORD2, Record>(dir, b".perf", Record::decode));
    v
}

/// Every valid hitch record (`.hitch`) in `dir`, with [`list`]'s rules and caps.
pub fn list_hitches(dir: &Path) -> Vec<(PathBuf, HitchRecord)> {
    list_files::<HITCH_RECORD, HitchRecord>(dir, b".hitch", HitchRecord::decode)
}

fn list_files<const N: usize, T>(
    dir: &Path,
    suffix: &[u8],
    decode: fn(&[u8]) -> Option<T>,
) -> Vec<(PathBuf, T)> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return Vec::new();
    };
    // SAFETY: a NUL-terminated path; the descriptor is owned below.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Vec::new();
    }
    // SAFETY: fd was just opened and is owned by nobody else.
    let dirfd = unsafe { OwnedFd::from_raw_fd(fd) };
    // fdopendir takes its descriptor over: give it a duplicate
    // SAFETY: a close-on-exec duplicate of a valid descriptor (the controller spawns
    // processes from other threads).
    let d = unsafe { libc::fcntl(dirfd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if d < 0 {
        return Vec::new();
    }
    // SAFETY: d is a fresh directory descriptor; on success the DIR owns it.
    let dp = unsafe { libc::fdopendir(d) };
    if dp.is_null() {
        // SAFETY: fdopendir failed, so d is still ours.
        unsafe { libc::close(d) };
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut retries = 0;
    for _ in 0..LIST_MAX_NAMES {
        // SAFETY: dp is a live DIR; the entry is valid until the next readdir/closedir.
        let e = unsafe { libc::readdir(dp) };
        if e.is_null() || out.len() >= LIST_MAX_RECORDS {
            break;
        }
        // SAFETY: d_name is NUL-terminated within the entry.
        let name = unsafe { std::ffi::CStr::from_ptr((*e).d_name.as_ptr()) }.to_owned();
        if !name.to_bytes().ends_with(suffix) {
            continue;
        }
        loop {
            match read_record_at::<N>(&dirfd, &name, &|b| decode(b).is_some()) {
                Read::Ok(b) => {
                    if let Some(r) = decode(&b) {
                        let p = dir.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
                        out.push((p, r));
                    }
                    break;
                }
                Read::Retry if retries < LIST_MAX_RETRIES => {
                    retries += 1;
                    std::thread::sleep(Duration::from_millis(1));
                }
                _ => break,
            }
        }
    }
    // SAFETY: dp is live and closed once (it owns d).
    unsafe { libc::closedir(dp) };
    out
}

/// A record file for writing: never through a link planted in the (environment-writable)
/// dir, not inherited by children, owner-only.
fn open_record(path: &Path) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(path)
        .ok()
}

/// One window's clock and record file.
struct Window {
    clock: FrameClock,
    file: Option<std::fs::File>,
    path: PathBuf,
    /// The hitch sidecar (`.hitch`).
    hitch_file: Option<std::fs::File>,
    hitch_path: PathBuf,
    written: Option<u64>,
    /// Last `VMMATE_HITCH_LOG` line (monotonic ns).
    logged: Option<u64>,
    sync: u32,
    hud: String,
    /// (monotonic ns, generated images) at the last refresh: the generated FPS.
    gen_at: Option<(u64, u64)>,
    gen_fps: f64,
}

/// The frame metrics of one executor session (a D3D device's ring): a clock per presenting
/// window; records under `dir` (removed on drop).
pub struct Perf {
    dir: PathBuf,
    pid: u32,
    /// Distinguishes sessions of one process (two devices presenting to one window).
    n: u64,
    windows: HashMap<u64, Window>,
    hud: bool,
    /// `VMMATE_HITCH_LOG=1`.
    hitch_log: bool,
    /// The executor's counters at the last Present (any window): a frame waited for a
    /// pipeline when its Present's compile waits grew past these. With several windows on
    /// one executor the waits go to the window presenting next (the executor does not know
    /// which window a draw is for); `compile_wait_frames` is exact for one window.
    exec: ExecCounters,
    /// The performance mode's record word (vmmate-upscale `Perf::word`; 0 off).
    perf: u32,
}

impl Perf {
    /// From the environment: `VMMATE_PERF_DIR` (records) and `VMMATE_HUD=1` (the HUD
    /// text is kept). None when neither is set: Presents cost one check.
    pub fn from_env() -> Option<Perf> {
        let dir = std::env::var_os("VMMATE_PERF_DIR").map(PathBuf::from);
        let hud = std::env::var("VMMATE_HUD").is_ok_and(|v| v == "1");
        if dir.is_none() && !hud {
            return None;
        }
        Some(Perf::new(dir.unwrap_or_default(), hud))
    }

    /// `dir` empty: no records (HUD only).
    pub fn new(dir: PathBuf, hud: bool) -> Perf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Perf {
            dir,
            pid: std::process::id(),
            n: N.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            windows: HashMap::new(),
            hud,
            hitch_log: std::env::var("VMMATE_HITCH_LOG").is_ok_and(|v| v == "1"),
            exec: ExecCounters::default(),
            perf: vmmate_upscale::profile::Perf::current().word(),
        }
    }

    /// Records and the HUD as in the performance mode of record word `perf` (tests; the
    /// process's own mode is read once in [`Self::new`]).
    pub fn set_perf(&mut self, perf: u32) {
        self.perf = perf;
    }

    /// A Present of `hwnd` at `now_ns` (monotonic) with `sync` interval. Refreshes the
    /// record (and HUD text) when [`WRITE_EVERY`] passed since the last refresh.
    pub fn present(&mut self, hwnd: u64, sync: u32, now_ns: u64) {
        let exec = self.exec;
        self.present_frame(hwnd, sync, now_ns, exec);
    }

    /// [`Self::present`] with the executor's cumulative counters (`exec`), for the hitch
    /// record's compile-wait frames and skipped draws.
    pub fn present_frame(&mut self, hwnd: u64, sync: u32, now_ns: u64, exec: ExecCounters) {
        let compile_wait = exec.compile_waits > self.exec.compile_waits;
        self.exec = exec;
        // A handful of windows per device; bounded anyway (destroyed windows drop out).
        if self.windows.len() >= 64 && !self.windows.contains_key(&hwnd) {
            self.clear();
        }
        let (dir, pid, n) = (&self.dir, self.pid, self.n);
        let w = self.windows.entry(hwnd).or_insert_with(|| Window {
            clock: FrameClock::default(),
            file: None,
            path: dir.join(format!("{pid}-{hwnd:x}-{n}.perf")),
            hitch_file: None,
            hitch_path: dir.join(format!("{pid}-{hwnd:x}-{n}.hitch")),
            written: None,
            logged: None,
            sync,
            hud: String::new(),
            gen_at: None,
            gen_fps: 0.0,
        });
        w.clock.record_frame(now_ns, compile_wait);
        w.sync = sync;
        let due = w
            .written
            .is_none_or(|t| now_ns.saturating_sub(t) >= WRITE_EVERY.as_nanos() as u64);
        if !due {
            return;
        }
        w.written = Some(now_ns);
        let st = w.clock.stats(now_ns);
        w.clock.set_median(st.median_ns);
        if let Some((t, g)) = w.gen_at
            && now_ns > t
        {
            w.gen_fps = exec.generated.saturating_sub(g) as f64 * 1e9 / (now_ns - t) as f64;
        }
        w.gen_at = Some((now_ns, exec.generated));
        if self.hud {
            w.hud = hud_text(&st, self.perf, w.gen_fps);
        }
        if self.hitch_log
            && w.logged
                .is_none_or(|t| now_ns.saturating_sub(t) >= HITCH_LOG_EVERY.as_nanos() as u64)
        {
            w.logged = Some(now_ns);
            eprintln!(
                "{}",
                hitch_line(hwnd, &w.clock.hitches(), &exec, w.clock.threshold_ns())
            );
        }
        if self.dir.as_os_str().is_empty() {
            return;
        }
        let rec = Record {
            hwnd,
            pid,
            sync_interval: sync,
            presents: st.presents,
            written_ms: unix_ms(),
            fps: st.fps,
            avg_us: st.avg_us,
            p99_us: st.p99_us,
            max_us: st.max_us,
            perf: self.perf,
            gen_fps: w.gen_fps,
            generated: exec.generated,
            upscaled: exec.upscaled,
            gen_skipped: exec.gen_skipped,
        };
        if w.file.is_none() {
            w.file = open_record(&w.path);
        }
        if let Some(f) = &w.file {
            let _ = f.write_all_at(&rec.bytes(), 0);
        }
        let hrec = HitchRecord {
            hwnd,
            pid,
            threshold_us: (w.clock.threshold_ns() / 1000).min(u32::MAX as u64) as u32,
            written_ms: rec.written_ms,
            hitches: w.clock.hitches(),
            compile_waits: exec.compile_waits,
            skipped_draws: exec.skipped_draws,
        };
        if w.hitch_file.is_none() {
            w.hitch_file = open_record(&w.hitch_path);
        }
        if let Some(f) = &w.hitch_file {
            let _ = f.write_all_at(&hrec.encode(), 0);
        }
    }

    /// The HUD text of `hwnd` (empty before its first refresh, or with the HUD off).
    pub fn hud(&self, hwnd: u64) -> Option<&str> {
        self.hud
            .then(|| self.windows.get(&hwnd).map(|w| w.hud.as_str()))
            .flatten()
            .filter(|s| !s.is_empty())
    }

    fn clear(&mut self) {
        for (hwnd, w) in self.windows.drain() {
            if self.hitch_log && w.clock.hitches().frames > 0 {
                eprintln!(
                    "{}",
                    hitch_line(hwnd, &w.clock.hitches(), &self.exec, w.clock.threshold_ns())
                );
            }
            if w.file.is_some() {
                let _ = std::fs::remove_file(&w.path);
            }
            if w.hitch_file.is_some() {
                let _ = std::fs::remove_file(&w.hitch_path);
            }
        }
    }
}

impl Drop for Perf {
    fn drop(&mut self) {
        self.clear();
    }
}

/// "60.0 FPS 16.7 MS" (the HUD font has upper case only), and in a performance mode
/// (`perf`, vmmate-upscale `Perf::word`) its tag: "PERF S67" (S spatial, T temporal, I
/// interp). FPS is always the rendered rate: generated frames never count as FPS (PM3), so
/// interp shows the displayed rate (rendered + `gen_fps`) after the tag as "D", and the HUD never
/// shows a performance-mode number without its label.
/// Fixed width per mode (a shorter text would leave the old box's columns where a
/// dirty-region present does not repaint them).
pub fn hud_text(st: &Stats, perf: u32, gen_fps: f64) -> String {
    use vmmate_upscale::profile::PerfMode;
    let ms = (st.avg_us as f64 / 1000.0).min(9999.9);
    let fps = st.fps.min(9999.9);
    let Some(mode) = PerfMode::from_code((perf & 0xff) as u8).filter(|m| *m != PerfMode::Off)
    else {
        return format!("{fps:>6.1} FPS {ms:>6.1} MS");
    };
    let scale = (perf >> 8).min(99);
    if mode.generates() {
        let shown = (st.fps + gen_fps).min(9999.9);
        return format!("{fps:>6.1} FPS {ms:>6.1} MS PERF I{scale:02} D {shown:>6.1}");
    }
    format!("{fps:>6.1} FPS {ms:>6.1} MS PERF {}{scale:02}", mode.tag())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    fn steady(clock: &mut FrameClock, start: u64, every: u64, n: u64) -> u64 {
        for i in 0..n {
            clock.record(start + i * every);
        }
        start + (n - 1) * every
    }

    #[test]
    fn steady_60hz() {
        let mut c = FrameClock::default();
        let every = 16_666_667;
        let last = steady(&mut c, 5 * WINDOW_NS, every, 120);
        let st = c.stats(last);
        assert!((st.fps - 60.0).abs() < 0.01, "{st:?}");
        assert_eq!(st.avg_us, 16_666);
        assert_eq!(st.p99_us, 16_666);
        assert_eq!(st.max_us, 16_666);
        assert_eq!(st.presents, 120);
    }

    #[test]
    fn a_hitch_shows_in_max_and_p99() {
        let mut c = FrameClock::default();
        let mut t = 10 * WINDOW_NS;
        for i in 0..59 {
            t += if i == 30 { 100 * MS } else { 10 * MS };
            c.record(t);
        }
        let st = c.stats(t);
        assert_eq!(st.max_us, 100_000);
        assert_eq!(st.p99_us, 100_000);
        assert!(st.avg_us > 10_000 && st.avg_us < 12_000, "{st:?}");
    }

    #[test]
    fn hitches_counted_against_the_median() {
        let mut c = FrameClock::default();
        let mut t = 10 * WINDOW_NS;
        // before any median: only intervals over HITCH_COLD_MS count
        c.record(t);
        t += 40 * MS;
        c.record(t);
        assert_eq!(c.hitches().hitches, 0);
        t += 60 * MS;
        c.record(t);
        assert_eq!(c.hitches().hitches, 1);
        assert_eq!(
            c.hitches().hitch_ns,
            60 * MS,
            "no median: the whole interval"
        );
        // a steady 60 Hz second sets the median
        let every = 16_666_667;
        for _ in 0..60 {
            t += every;
            c.record(t);
        }
        let st = c.stats(t);
        assert_eq!(st.median_ns, every);
        c.set_median(st.median_ns);
        assert_eq!(c.threshold_ns(), 2 * every);
        // a 2x frame is not a hitch, a 40 ms frame is; a waited-for compile is attributed
        t += 2 * every;
        c.record(t);
        assert_eq!(c.hitches().hitches, 1);
        t += 40 * MS;
        c.record_frame(t, true);
        let h = c.hitches();
        assert_eq!(
            (h.hitches, h.compile_hitches, h.compile_wait_frames),
            (2, 1, 1)
        );
        assert_eq!(h.hitch_ns, 60 * MS + 40 * MS - every);
        // an empty second keeps the median
        c.set_median(0);
        assert_eq!(c.threshold_ns(), 2 * every);
        // at 240 FPS the floor holds: a 2x spike (8.3 ms) is not a hitch
        c.set_median(4_166_667);
        assert_eq!(c.threshold_ns(), HITCH_FLOOR_MS * MS);
        // histogram: 40 (35..50), 60 (50..100), 60x 16.7 (9..18), 33.3 (25..35), 40 (35..50)
        assert_eq!(h.hist, [0, 60, 0, 1, 2, 1, 0, 0]);
        assert_eq!(h.frames, 64);
        // slow but steady (30 FPS) after the median follows it: no hitches
        let mut s = FrameClock::default();
        let mut t = WINDOW_NS;
        for _ in 0..31 {
            t += 33 * MS;
            s.record(t);
        }
        s.set_median(s.stats(t).median_ns);
        for _ in 0..30 {
            t += 34 * MS;
            s.record(t);
        }
        assert_eq!(s.hitches().hitches, 0);
        assert_eq!(hist_bucket(9 * MS), 0);
        assert_eq!(hist_bucket(9 * MS + 1), 1);
        assert_eq!(hist_bucket(u64::MAX), HIST - 1);
    }

    #[test]
    fn record_files_never_follow_a_planted_link_and_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("vmm-perf-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let victim = d.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        std::os::unix::fs::symlink(&victim, d.join("1-a-0.hitch")).unwrap();
        assert!(open_record(&d.join("1-a-0.hitch")).is_none());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        let f = open_record(&d.join("1-a-0.perf")).expect("a new record");
        let mode = f.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn hitch_record_round_trip_and_torn() {
        let r = HitchRecord {
            hwnd: 0x55,
            pid: 9,
            threshold_us: 33_333,
            written_ms: 1_760_000_000_000,
            hitches: Hitches {
                frames: 1000,
                hitches: 4,
                hitch_ns: 123_456_000,
                compile_wait_frames: 3,
                compile_hitches: 2,
                hist: [1, 2, 3, 4, 5, 6, 7, 8],
            },
            compile_waits: 17,
            skipped_draws: 5,
        };
        let b = r.encode();
        assert_eq!(HitchRecord::decode(&b), Some(r));
        let mut torn = b;
        torn[90] ^= 1;
        assert_eq!(HitchRecord::decode(&torn), None);
        assert_eq!(HitchRecord::decode(&b[..127]), None);
        let mut ver = b;
        ver[4] = 2;
        assert_eq!(HitchRecord::decode(&ver), None);
        // never mistaken for the frame record, nor the other way round
        assert_eq!(Record::decode(&b[..RECORD]), None);
        let line = hitch_line(0x55, &r.hitches, &ExecCounters::default(), 33_333_000);
        assert!(line.contains("hitches 4 (compile 2)"), "{line}");
        assert!(line.ends_with("1,2,3,4,5,6,7,8"), "{line}");
    }

    #[test]
    fn idle_reads_zero() {
        let mut c = FrameClock::default();
        let last = steady(&mut c, WINDOW_NS, 10 * MS, 50);
        let st = c.stats(last + 2 * WINDOW_NS);
        assert_eq!(st.fps, 0.0);
        assert_eq!(st.presents, 50);
        // a single Present has no interval yet
        let mut one = FrameClock::default();
        one.record(WINDOW_NS);
        assert_eq!(one.stats(WINDOW_NS).fps, 0.0);
    }

    #[test]
    fn ring_wraps_and_time_never_goes_back() {
        let mut c = FrameClock::default();
        let last = steady(&mut c, WINDOW_NS, MS, 3 * RING as u64);
        let st = c.stats(last);
        assert!((st.fps - 1000.0).abs() < 0.5, "{st:?}");
        c.record(last - 5 * MS); // an earlier time counts as the last one
        assert_eq!(c.stats(last).max_us, 1000);
    }

    #[test]
    fn record_round_trip_and_torn_record() {
        let r = Record {
            hwnd: 0x1234,
            pid: 77,
            sync_interval: 1,
            presents: 999,
            written_ms: 1_760_000_000_000,
            fps: 59.94,
            avg_us: 16_683,
            p99_us: 17_000,
            max_us: 20_000,
            ..Record::default()
        };
        let b = r.encode();
        assert_eq!(Record::decode(&b), Some(r));
        let mut torn = b;
        torn[44] ^= 1;
        assert_eq!(Record::decode(&torn), None);
        assert_eq!(Record::decode(&b[..63]), None);
        let mut ver = b;
        ver[4] = 2;
        assert_eq!(Record::decode(&ver), None);
    }

    #[test]
    fn writes_throttled_listed_and_removed_on_drop() {
        let d = std::env::temp_dir().join(format!("vmm-perf-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("junk.perf"), b"not a record").unwrap();
        // a link to a valid record elsewhere is never followed; a longer file is not a record
        let outside = d.join("outside.bin");
        std::fs::write(
            &outside,
            Record::decode(&[0; RECORD]).map_or([0; RECORD], |r| r.encode()),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, d.join("link.perf")).unwrap();
        let mut long = vec![0u8; 4096];
        long[..RECORD].copy_from_slice(
            &Record {
                hwnd: 1,
                pid: 1,
                sync_interval: 0,
                presents: 1,
                written_ms: 1,
                fps: 1.0,
                avg_us: 1,
                p99_us: 1,
                max_us: 1,
                ..Record::default()
            }
            .encode(),
        );
        std::fs::write(d.join("long.perf"), &long).unwrap();
        std::fs::write(&outside, &long[..RECORD]).unwrap();
        // reads never follow a link (O_NOFOLLOW), even to a valid record
        {
            use std::os::fd::{FromRawFd, OwnedFd};
            let c = std::ffi::CString::new(d.to_str().unwrap()).unwrap();
            // SAFETY: a NUL-terminated path; the descriptor is owned below.
            let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
            assert!(fd >= 0);
            // SAFETY: just opened.
            let dirfd = unsafe { OwnedFd::from_raw_fd(fd) };
            let at = |n: &str| {
                read_record_at::<RECORD>(&dirfd, &std::ffi::CString::new(n).unwrap(), &|b| {
                    Record::decode(b).is_some()
                })
            };
            assert!(matches!(at("outside.bin"), Read::Ok(_)));
            assert!(matches!(at("link.perf"), Read::Skip));
            assert!(matches!(at("long.perf"), Read::Skip));
            assert!(matches!(at("junk.perf"), Read::Skip));
        }
        std::fs::write(d.join("other.txt"), b"x").unwrap();
        let mut p = Perf::new(d.clone(), true);
        let t0 = 100 * WINDOW_NS;
        p.present(0xab, 1, t0);
        let first = list(&d);
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(first[0].1.presents, 1);
        assert!(p.hud(0xab).is_some());
        // within 250 ms: not rewritten
        for i in 1..10 {
            p.present(0xab, 1, t0 + i * 10 * MS);
        }
        assert_eq!(list(&d)[0].1.presents, 1);
        p.present(0xab, 0, t0 + 260 * MS);
        let r = list(&d)[0].1;
        assert_eq!(
            (r.presents, r.sync_interval, r.hwnd, r.pid),
            (11, 0, 0xab, std::process::id())
        );
        assert!(r.fps > 30.0, "{r:?}");
        assert_eq!(
            p.hud(0xab),
            Some(hud_text(&p.windows[&0xab].clock.stats(t0 + 260 * MS), 0, 0.0).as_str())
        );
        assert_eq!(p.hud(0xcd), None);
        // the hitch sidecar is written with the record, listed apart from it
        let h = list_hitches(&d);
        assert_eq!(h.len(), 1, "{h:?}");
        assert_eq!((h[0].1.hwnd, h[0].1.hitches.frames), (0xab, 10));
        p.present_frame(
            0xab,
            0,
            t0 + 600 * MS,
            ExecCounters {
                compile_waits: 3,
                skipped_draws: 2,
                ..Default::default()
            },
        );
        let h = list_hitches(&d)[0].1;
        assert_eq!((h.compile_waits, h.skipped_draws), (3, 2));
        assert_eq!(h.hitches.compile_wait_frames, 1);
        // the 170 ms gap before any median (over HITCH_COLD_MS) and the 340 ms one
        assert_eq!(h.hitches.hitches, 2, "{h:?}");
        assert_eq!(h.hitches.compile_hitches, 1);
        drop(p);
        assert!(list(&d).is_empty());
        assert!(list_hitches(&d).is_empty());
        assert!(d.join("junk.perf").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn hud_only_writes_no_files_and_hud_off_has_no_text() {
        let mut p = Perf::new(PathBuf::new(), true);
        p.present(1, 1, WINDOW_NS);
        assert!(p.windows[&1].file.is_none());
        assert!(p.hud(1).is_some());
        let d = std::env::temp_dir().join(format!("vmm-perf-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&d).unwrap();
        let mut q = Perf::new(d.clone(), false);
        q.present(1, 1, WINDOW_NS);
        assert_eq!(q.hud(1), None);
        drop(q);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn hud_text_format() {
        let st = Stats {
            fps: 59.96,
            avg_us: 16_678,
            ..Stats::default()
        };
        assert_eq!(hud_text(&st, 0, 0.0), "  60.0 FPS   16.7 MS");
        let slow = Stats {
            fps: 0.5,
            avg_us: 2_000_000,
            ..Stats::default()
        };
        assert_eq!(hud_text(&slow, 0, 0.0).len(), hud_text(&st, 0, 0.0).len());
        let huge = Stats {
            fps: 1e9,
            avg_us: u32::MAX,
            ..Stats::default()
        };
        assert_eq!(hud_text(&huge, 0, 0.0).len(), hud_text(&st, 0, 0.0).len());
    }

    #[test]
    fn record_v2_carries_the_perfmode_and_v1_is_unchanged() {
        let off = Record {
            hwnd: 7,
            pid: 3,
            presents: 40,
            fps: 40.0,
            ..Record::default()
        };
        assert_eq!(
            off.bytes(),
            off.encode().to_vec(),
            "off: version 1, byte-identical"
        );
        let on = Record {
            perf: 3 | (67 << 8),
            gen_fps: 20.0,
            generated: 400,
            upscaled: 800,
            gen_skipped: 7,
            ..off
        };
        let b = on.bytes();
        assert_eq!(b.len(), RECORD2);
        assert_eq!(Record::decode(&b), Some(on));
        assert_eq!(Record::decode(&b).unwrap().displayed_fps(), 60.0);
        // a version-1 reader (exact 64 bytes, version 1) never takes it
        assert_eq!(Record::decode(&b[..RECORD]), None);
        let mut torn = b.clone();
        torn[70] ^= 1;
        assert_eq!(Record::decode(&torn), None);
        let mut ver = b.clone();
        ver[4] = 1;
        assert_eq!(Record::decode(&ver), None, "a v2 body with version 1");
        let d = std::env::temp_dir().join(format!("pm1-perf-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("a.perf"), off.bytes()).unwrap();
        std::fs::write(d.join("b.perf"), on.bytes()).unwrap();
        let mut got: Vec<u32> = list(&d).iter().map(|(_, r)| r.perf).collect();
        got.sort();
        assert_eq!(got, vec![0, on.perf]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hud_names_the_performance_mode() {
        let st = Stats {
            fps: 40.0,
            avg_us: 25_000,
            ..Stats::default()
        };
        assert_eq!(hud_text(&st, 0, 0.0), "  40.0 FPS   25.0 MS");
        assert_eq!(
            hud_text(&st, 1 | (67 << 8), 0.0),
            "  40.0 FPS   25.0 MS PERF S67"
        );
        assert_eq!(
            hud_text(&st, 2 | (50 << 8), 0.0),
            "  40.0 FPS   25.0 MS PERF T50"
        );
        assert_eq!(
            hud_text(&st, 3 | (67 << 8), 20.0),
            "  40.0 FPS   25.0 MS PERF I67 D   60.0",
            "FPS is the rendered rate; generated frames only in D (displayed)"
        );
        let fast = Stats {
            fps: 1e9,
            avg_us: u32::MAX,
            ..Stats::default()
        };
        for w in [1 | (67 << 8), 3 | (67 << 8)] {
            assert_eq!(hud_text(&fast, w, 1e9).len(), hud_text(&st, w, 20.0).len());
        }
        for c in hud_text(&st, 3 | (67 << 8), 20.0)
            .chars()
            .chain("T50".chars())
        {
            assert!(c == ' ' || crate::hud::has_glyph(c), "{c:?}");
        }
    }

    #[test]
    fn records_and_hud_follow_the_performance_mode() {
        let d = std::env::temp_dir().join(format!("pm1-perf-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir(&d).unwrap();
        let mut p = Perf::new(d.clone(), true);
        p.set_perf(3 | (67 << 8));
        let mut exec = ExecCounters::default();
        let mut t = 1_000 * MS;
        for i in 0..120u64 {
            exec.generated = i / 2;
            exec.upscaled = i;
            exec.gen_skipped = i / 10;
            p.present_frame(0xab, 0, t, exec);
            t += 25 * MS;
        }
        let recs = list(&d);
        assert_eq!(recs.len(), 1);
        let r = recs[0].1;
        assert_eq!(r.perf, 3 | (67 << 8));
        assert!((r.gen_fps - 20.0).abs() < 1.5, "{}", r.gen_fps);
        assert!(r.upscaled > 100 && r.generated > 50, "{r:?}");
        assert!(
            r.gen_skipped >= 10 && r.gen_skipped <= exec.gen_skipped,
            "{r:?}"
        );
        assert!(p.hud(0xab).unwrap().contains("PERF I67"));
        drop(p);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn rec(hwnd: u64) -> Record {
        Record {
            hwnd,
            pid: 1,
            sync_interval: 0,
            presents: 1,
            written_ms: 1,
            fps: 1.0,
            avg_us: 1,
            p99_us: 1,
            max_us: 1,
            ..Record::default()
        }
    }

    /// The record dir is opened without following a link; what is read of it is capped,
    /// and torn records cost a bounded number of re-reads in all (security audit V3).
    #[test]
    fn list_is_bounded_and_never_follows_the_dir_link() {
        let d = std::env::temp_dir().join(format!("vmm-perf-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&d);
        let real = d.join("real");
        std::fs::create_dir_all(&real).unwrap();
        for i in 0..(LIST_MAX_RECORDS as u64 + 40) {
            std::fs::write(real.join(format!("{i}.perf")), rec(i).encode()).unwrap();
        }
        assert_eq!(list(&real).len(), LIST_MAX_RECORDS);
        // a link in place of the dir: nothing
        std::os::unix::fs::symlink(&real, d.join("perf")).unwrap();
        assert!(list(&d.join("perf")).is_empty());
        // many torn records (exactly RECORD bytes, bad sums): bounded re-reads
        let torn = d.join("torn");
        std::fs::create_dir_all(&torn).unwrap();
        for i in 0..200 {
            std::fs::write(torn.join(format!("{i}.perf")), [0xa5u8; RECORD]).unwrap();
        }
        // a FIFO is not opened for reading in a blocking way
        let fifo = std::ffi::CString::new(torn.join("pipe.perf").to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let t0 = std::time::Instant::now();
        assert!(list(&torn).is_empty());
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "{:?}",
            t0.elapsed()
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}
