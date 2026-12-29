//! winemagic core: VMMate's headless display driver, written in Rust.
//!
//! Wine's display-driver interface is a C table of callbacks (`user_driver_funcs`); a thin
//! C glue (`engine/winemagic/glue.c`) fills it and forwards here. Every top-level window
//! gets a per-window frame file whose pixel pages are also the window surface's own bits
//! (a DIB section on the file), memory-mapped by the owning process, by any other process
//! that draws into the window (`dc.rs`: Chromium's GPU process presenting into the browser
//! window) and by VMMate (reader); a flush only publishes the dirty rectangle. An agent screenshot becomes a memory read: no helper process, no hook
//! DLL, no macOS window, no Screen Recording permission, and it includes drawing that
//! happens outside WM_PAINT (games, video) which the stock null driver discards.
//!
//! Frame file `<VMMATE_FRAMES>/<hwnd as hex>.frame`, little-endian:
//! ```text
//!   0  magic "VMMF"        4  version (1)       8  width        12 height
//!  16  stride (bytes)     20  format (1 = BGRX8888, top-down)
//!  24  seq (u64): odd while a writer holds it, even when stable (seqlock; writers in
//!      any process take it by compare-exchange)
//!  32  dirty rect of the last flush: left, top, right, bottom (i32)
//!  48  window rect   (screen coordinates, i32 x4)
//!  64  client rect   (screen coordinates, i32 x4)
//!  80  visible rect  (screen coordinates; the surface's pixel (0,0) is its top-left)
//!  96  flags (u32): bit 0 = a GPU (GL or Direct3D) present wrote this frame; bit 1 = a
//!      process other than the owner wrote it (cross-process drawing, see `glue.c`'s
//!      private popup surfaces); bit 2 = bytes 108..124 hold the virtual client rect
//! 100  shown (u32): 1 the window is shown, 2 hidden, 0 not reported (older engines)
//! 104  owner (u32): Unix pid of the process that created the frame; a frame whose
//!      owner is gone is stale (the process exited without destroying its windows)
//! 108  virtual client rect (i32 x4, flags bit 2): the client rect in the coordinates the
//!      window's app sees, recorded by Direct3D presents. It differs from the client
//!      rect at 64 (screen pixels) while win32u emulates a display mode smaller than the
//!      screen: presents are then scaled to the screen pixels
//! 124  in-process layer offer (u32, flags bit 3): a CAContext id the presenter may host
//!      (PR1, `VMMATE_PRESENT_INPROC=1`, vmmate-presentlink, docs/designs/present-inproc.md)
//! 128  pixels: height rows of `stride` bytes
//!      (the file is padded to a multiple of 16 KiB, see `FILE_ALIGN`)
//! ```
//! Portable Rust with no x86 assumptions: built x86_64 today (the engine runs under
//! Rosetta) and aarch64 for the native Apple Silicon track.

pub mod dc;
pub mod doorbell;
#[cfg(target_os = "macos")]
pub mod gamemode;
pub mod gl;
pub mod glcompat;
/// The Direct3D 11 GPU executor bridge (Metal); feature `gpu` (on in winemagic.so builds).
#[cfg(all(feature = "gpu", target_os = "macos"))]
mod glpresent;
#[cfg(all(feature = "gpu", target_os = "macos"))]
pub mod gpu;
/// The native GPU process (`VMMATE_GPU_PROCESS=1`): the executor out of the Wine process.
#[cfg(all(feature = "gpu", target_os = "macos"))]
pub mod gpuproc;
/// Headless frame cap (`VMMATE_HEADLESS_FRAME_CAP=1`, docs/designs/headless-frame-cap.md).
pub mod headless_cap;
pub mod hud;
mod pace;
pub mod perf;
/// Present placement cache (`VMMATE_PLACE_CACHE=1`, docs/designs/place-cache.md).
pub mod placecache;
mod renderqos;
/// The completeness stats line's writer (OBS1, `VMMATE_STATS_LINE`).
pub mod statline;
#[cfg(all(test, feature = "gpu", target_os = "macos"))]
mod testguard;
pub mod winmeta;

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock};

pub const MAGIC: &[u8; 4] = b"VMMF";
pub const VERSION: u32 = 2;
pub const FORMAT_BGRX: u32 = 1;
pub const HEADER: usize = 128;

/// Frame files are sized in whole 16 KiB pages (Apple Silicon's page size, a multiple of
/// Rosetta's 4 KiB): the mapping can then be handed to the GPU as-is (a no-copy Metal
/// buffer needs a page-aligned, page-multiple range), so Direct3D presents are copied
/// into the frame by the GPU (`gpu.rs`).
pub const FILE_ALIGN: usize = 16384;

/// A shared mapping of a frame file, unmapped when the last holder drops it: the frame
/// itself and any GPU copy into it still in flight (`gpu.rs`), so the pages outlive
/// every writer even when the window is resized or destroyed meanwhile.
pub(crate) struct Mapping {
    ptr: *mut u8,
    len: usize,
    /// The odd seqlock word this process acquired by taking the lock over from a writer
    /// that held it too long (0: none). That publication's dirty rect is the whole surface,
    /// since the other writer's pixels may be anywhere (an on-screen presenter copies only
    /// dirty rects). Words are unique per acquisition, so the flag belongs to exactly one.
    taken: AtomicU64,
}

// SAFETY: plain shared memory; writers serialize on the seqlock word in the header, in
// any thread or process.
unsafe impl Send for Mapping {}
// SAFETY: as above.
unsafe impl Sync for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: ptr/len come from a successful mmap (`Frame::create` / `Frame::open`),
        // unmapped once.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

impl Mapping {
    fn seq(&self) -> &AtomicU64 {
        // SAFETY: offset 24 is 8-byte aligned (mmap is page aligned) and lives as long as
        // the mapping.
        unsafe { &*self.ptr.add(24).cast::<AtomicU64>() }
    }

    fn set_u32(&self, off: usize, v: u32) {
        debug_assert!(off + 4 <= HEADER);
        // SAFETY: off + 4 <= HEADER <= len; the mapping is writable.
        unsafe { std::ptr::write_unaligned(self.ptr.add(off).cast::<u32>(), v.to_le()) }
    }

    /// Atomically OR `bits` into the header word at `off` (4-aligned): flags written by
    /// different processes do not clobber each other.
    fn or_u32(&self, off: usize, bits: u32) {
        debug_assert!(off + 4 <= HEADER && off.is_multiple_of(4));
        // SAFETY: off is 4-aligned inside the page-aligned, writable header.
        let w = unsafe { &*self.ptr.add(off).cast::<std::sync::atomic::AtomicU32>() };
        w.fetch_or(bits.to_le(), Ordering::AcqRel);
    }

    /// Atomically clear `bits` in the header word at `off` (4-aligned).
    fn and_not_u32(&self, off: usize, bits: u32) {
        debug_assert!(off + 4 <= HEADER && off.is_multiple_of(4));
        // SAFETY: off is 4-aligned inside the page-aligned, writable header.
        let w = unsafe { &*self.ptr.add(off).cast::<std::sync::atomic::AtomicU32>() };
        w.fetch_and(!bits.to_le(), Ordering::AcqRel);
    }

    /// Draw the HUD box with `text` at surface pixel (`x`, `y`) of a `width` x `height`
    /// surface (`stride` bytes per row). The caller holds the seqlock (`begin_write`).
    /// Returns the rectangle written.
    #[cfg_attr(
        not(all(feature = "gpu", target_os = "macos")),
        allow(
            dead_code,
            reason = "used only by the Metal presenter (gpu feature on macOS)"
        )
    )]
    pub(crate) fn draw_hud_locked(
        &self,
        (width, height, stride): (u32, u32, u32),
        x: i32,
        y: i32,
        text: &str,
    ) -> Option<[i32; 4]> {
        if self.len <= HEADER || x < 0 || y < 0 {
            return None;
        }
        // SAFETY: HEADER..len is the mapped, writable pixel area; writers in any thread or
        // process serialize on the seqlock, which the caller holds (readers retry).
        let px = unsafe { std::slice::from_raw_parts_mut(self.ptr.add(HEADER), self.len - HEADER) };
        hud::draw(
            px,
            stride as usize,
            width as usize,
            height as usize,
            x as usize,
            y as usize,
            text,
        )
        .map(|r| r.map(|v| v as i32))
    }

    fn get_u32(&self, off: usize) -> u32 {
        debug_assert!(off + 4 <= HEADER);
        // SAFETY: off + 4 <= HEADER <= len.
        u32::from_le(unsafe { std::ptr::read_unaligned(self.ptr.add(off).cast::<u32>()) })
    }

    /// Take the writer side of the seqlock: even -> odd by compare-exchange, so writers
    /// in different processes (the window's owner and a process drawing into its DC) and
    /// threads (an asynchronous GPU present) exclude each other. A writer that died
    /// mid-write leaves the word odd; after ~50 ms the lock is taken over rather than
    /// hanging the app.
    fn begin_write(&self) -> u64 {
        let seq = self.seq();
        let start = std::time::Instant::now();
        loop {
            let s = seq.load(Ordering::Relaxed);
            let stuck = start.elapsed() > std::time::Duration::from_millis(50);
            // A take-over moves the word to a new odd value: the writer it was taken from
            // then sees the word moved on and neither publishes nor releases.
            let next = if s & 1 == 0 { s | 1 } else { s.wrapping_add(2) };
            if (s & 1 == 0 || stuck)
                && seq
                    .compare_exchange(s, next, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
            {
                if s & 1 == 1 {
                    self.taken.store(next, Ordering::Relaxed);
                }
                fence(Ordering::Release);
                return next;
            }
            std::thread::yield_now();
        }
    }

    /// Publish `dirty` and release the seqlock taken as `odd`. Only if it is still ours:
    /// a writer that took it over (see `begin_write`) and released it already must not
    /// have its next holder's lock released here.
    fn end_write(&self, odd: u64, dirty: [i32; 4]) {
        // A writer whose lock was taken over (the word moved on) leaves the rect to the
        // writer that took it, which publishes the whole surface.
        let whole = self
            .taken
            .compare_exchange(odd, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok();
        if self.seq().load(Ordering::Relaxed) == odd {
            let dirty = if whole {
                [0, 0, i32::MAX, i32::MAX]
            } else {
                dirty
            };
            for (i, v) in dirty.into_iter().enumerate() {
                self.set_u32(32 + i * 4, v as u32);
            }
        }
        fence(Ordering::Release);
        let _ = self
            .seq()
            .compare_exchange(odd, odd + 1, Ordering::Release, Ordering::Relaxed);
        // an on-screen presenter, if one listens, refreshes now instead of polling
        doorbell::ring();
    }
}

/// One window's frame: a shared mapping of its frame file.
pub struct Frame {
    /// `mapping`'s address and length (cached: every pixel write uses them).
    map: *mut u8,
    len: usize,
    mapping: Arc<Mapping>,
    width: u32,
    height: u32,
    stride: u32,
    path: PathBuf,
    /// Identity (dev, inode) of the mapped file: a resized surface replaces the file
    /// (rename), so holders of the old mapping can tell it is stale.
    id: (u64, u64),
    /// The frame file, for sharing its pages as the window surface's own pixels.
    file: std::fs::File,
    /// Created by this process (the window's owner): removes the file when dropped.
    /// Frames opened by other processes (cross-process drawing) never do.
    owned: bool,
    /// What this process's last GPU present left in the frame (dirty-region presents).
    #[cfg_attr(
        not(all(feature = "gpu", target_os = "macos")),
        allow(
            dead_code,
            reason = "used only by the Metal presenter (gpu feature on macOS)"
        )
    )]
    gpu_present: GpuPresent,
}

/// Bookkeeping for Direct3D presents that copy only their dirty region (`gpu.rs`): such a
/// copy is right only if the rest of the frame still holds this process's previous
/// present, at the same place.
#[derive(Default)]
#[cfg_attr(
    not(all(feature = "gpu", target_os = "macos")),
    allow(
        dead_code,
        reason = "used only by the Metal presenter (gpu feature on macOS)"
    )
)]
pub(crate) struct GpuPresent {
    /// The window of the last present, its image's screen position and size, and the
    /// surface origin (visible rect) it was placed with; None until a present, or after
    /// a skipped one.
    /// (window, placement, clip generation: [`ClipRegion::generation`], 0 unclipped)
    pub(crate) last: Option<(u64, [i32; 6], u64)>,
    pub(crate) sync: Arc<PresentSync>,
    /// `VMMATE_HEADLESS_FRAME_CAP=1`: copies into this frame while no presenter reads it.
    pub(crate) cap: crate::headless_cap::FrameCap,
}

/// Shared with the presenter thread's publication of each present.
#[derive(Default)]
#[cfg_attr(
    not(all(feature = "gpu", target_os = "macos")),
    allow(
        dead_code,
        reason = "used only by the Metal presenter (gpu feature on macOS)"
    )
)]
pub(crate) struct PresentSync {
    /// The frame's seqlock word after our last publication (0: none yet).
    pub(crate) expect: AtomicU64,
    /// Someone else wrote the frame between two of our presents (or our lock was taken
    /// over): the next present copies everything.
    pub(crate) stale: std::sync::atomic::AtomicBool,
    /// Consecutive presents whose GPU copy failed (gpu.rs falls back to the CPU path).
    pub(crate) failures: std::sync::atomic::AtomicU32,
    /// PC1: publications of this frame encoded and not yet released (gpu.rs `FramePublish`).
    pub(crate) inflight: AtomicU64,
    /// PC1: when a present found the backlog full, so the executor waits for the oldest
    /// publication (gpu.rs `mono_ns`; 0: none waiting). Timed only while present waits count.
    pub(crate) backlog_since: AtomicU64,
    /// PC1 (`VMMATE_PRESENT_CAP=1` or present waits counted): the averages of this frame's
    /// publishing phases and of the gaps between them (vmmate-gpucmd
    /// `presentwait::publish_average`), and when the last publication was released (gpu.rs
    /// `mono_ns`). Written by the presenter thread only.
    pub(crate) publish_avg_ns: AtomicU64,
    pub(crate) gap_avg_ns: AtomicU64,
    pub(crate) released_at: AtomicU64,
    /// PC1 (`VMMATE_PRESENT_CAP=1`): turns this frame's drops off for a cooldown when they
    /// cost published frames (vmmate-gpucmd `presentwait::Backstop`).
    pub(crate) backstop: vmmate_gpucmd::presentwait::Backstop,
}

// SAFETY: writers serialize on the seqlock word in the shared header (`begin_write`),
// which also orders writers in different processes.
unsafe impl Send for Frame {}

fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

fn frame_path(dir: &Path, hwnd: u64) -> PathBuf {
    dir.join(format!("{hwnd:x}.frame"))
}

impl Frame {
    fn header_u32(&self, off: usize, v: u32) {
        self.mapping.set_u32(off, v);
    }

    fn read_u32(&self, off: usize) -> u32 {
        self.mapping.get_u32(off)
    }

    fn seq(&self) -> &AtomicU64 {
        self.mapping.seq()
    }

    fn begin_write(&self) -> u64 {
        self.mapping.begin_write()
    }

    fn end_write(&self, odd: u64, dirty: [i32; 4]) {
        self.mapping.end_write(odd, dirty);
    }

    /// Create (or replace) the frame file for `hwnd` with a `width` x `height` surface.
    /// The new file is renamed over the old one, so a previous mapping (still held by the
    /// surface being replaced, or by another process) keeps valid memory.
    pub fn create(dir: &Path, hwnd: u64, width: u32, height: u32) -> Option<Frame> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return None;
        }
        let stride = width.checked_mul(4)?;
        let len = (HEADER + stride as usize * height as usize).next_multiple_of(FILE_ALIGN);
        let path = frame_path(dir, hwnd);
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let tmp = dir.join(format!(
            "{hwnd:x}.frame.{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp)
            .ok()?;
        if file.set_len(len as u64).is_err() || std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
        let id = {
            use std::os::unix::fs::MetadataExt;
            let m = file.metadata().ok()?;
            (m.dev(), m.ino())
        };
        // SAFETY: fresh shared mapping of a file we just sized; checked for MAP_FAILED.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        let f = Frame {
            map: map.cast(),
            len,
            mapping: Arc::new(Mapping {
                ptr: map.cast(),
                len,
                taken: AtomicU64::new(0),
            }),
            width,
            height,
            stride,
            path,
            id,
            file,
            owned: true,
            gpu_present: GpuPresent::default(),
        };
        // SAFETY: header bytes are inside the mapping.
        unsafe { std::ptr::copy_nonoverlapping(MAGIC.as_ptr(), f.map, 4) };
        f.header_u32(4, VERSION);
        f.header_u32(8, width);
        f.header_u32(12, height);
        f.header_u32(16, stride);
        f.header_u32(20, FORMAT_BGRX);
        f.header_u32(104, std::process::id());
        f.seq().store(0, Ordering::Release);
        Some(f)
    }

    /// Map the existing frame of `hwnd` for writing from a process that does not own the
    /// window (Wine gives such processes no window surface: their drawing reaches the
    /// display driver's DC functions instead).
    pub fn open(dir: &Path, hwnd: u64) -> Option<Frame> {
        use std::os::unix::fs::MetadataExt;
        let path = frame_path(dir, hwnd);
        let file = OpenOptions::new().read(true).write(true).open(&path).ok()?;
        let meta = file.metadata().ok()?;
        let len = meta.len() as usize;
        if len < HEADER {
            return None;
        }
        // SAFETY: shared mapping of the file's current length; checked for failure.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return None;
        }
        let mut f = Frame {
            map: map.cast(),
            len,
            mapping: Arc::new(Mapping {
                ptr: map.cast(),
                len,
                taken: AtomicU64::new(0),
            }),
            width: 0,
            height: 0,
            stride: 0,
            path,
            id: (meta.dev(), meta.ino()),
            file,
            owned: false,
            gpu_present: GpuPresent::default(),
        };
        // SAFETY: the header is inside the mapping (len >= HEADER).
        let magic = unsafe { std::slice::from_raw_parts(f.map, 4) } == MAGIC;
        let (w, h, stride) = (f.read_u32(8), f.read_u32(12), f.read_u32(16));
        if !magic
            || f.read_u32(4) != VERSION
            || f.read_u32(20) != FORMAT_BGRX
            || (stride as usize) < w as usize * 4
            || HEADER + stride as usize * h as usize > len
        {
            return None; // dropped: unmapped, file left alone (not owned)
        }
        (f.width, f.height, f.stride) = (w, h, stride);
        Some(f)
    }

    /// Publish a rectangle drawn directly into the pixels (surface coordinates).
    pub fn damage(&mut self, dirty: [i32; 4]) {
        let (w, h) = (self.width as i32, self.height as i32);
        let (l, t) = (dirty[0].clamp(0, w), dirty[1].clamp(0, h));
        let (r, b) = (dirty[2].clamp(l, w), dirty[3].clamp(t, h));
        if l == r || t == b {
            return;
        }
        let odd = self.begin_write();
        self.end_write(odd, [l, t, r, b]);
    }

    /// Whether the frame file at our path is still the one we mapped.
    fn is_current(&self) -> bool {
        file_id(&self.path) == Some(self.id)
    }

    /// Draw part of a 32-bit image whose pixel (`img.x`, `img.y`) lands at screen position
    /// (`sx`, `sy`); only inside the screen-space `clips` (all of it if empty) and the
    /// surface. The frame's visible rect maps screen to surface coordinates.
    pub fn put(&mut self, sx: i32, sy: i32, img: &Image, clips: &[[i32; 4]]) {
        let (vx, vy) = (self.read_u32(80) as i32, self.read_u32(84) as i32);
        let (fw, fh) = (self.width as i32, self.height as i32);
        // destination rectangle in surface coordinates, clipped to the surface
        let dst = [
            (sx - vx).max(0),
            (sy - vy).max(0),
            (sx - vx + img.w as i32).min(fw),
            (sy - vy + img.h as i32).min(fh),
        ];
        let whole = [[i32::MIN, i32::MIN, i32::MAX, i32::MAX]];
        let clips = if clips.is_empty() { &whole[..] } else { clips };
        let odd = self.begin_write();
        let mut dirty = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
        for c in clips {
            let l = dst[0].max(c[0].saturating_sub(vx));
            let t = dst[1].max(c[1].saturating_sub(vy));
            let r = dst[2].min(c[2].saturating_sub(vx));
            let b = dst[3].min(c[3].saturating_sub(vy));
            if l >= r || t >= b {
                continue;
            }
            let n = (r - l) as usize * 4;
            for y in t..b {
                let Some(row) = img.row(img.y + (y - (sy - vy)), img.x + (l - (sx - vx)), n) else {
                    continue;
                };
                let doff = HEADER + y as usize * self.stride as usize + l as usize * 4;
                // SAFETY: l..r and t..b are inside the surface; `row` is n bytes.
                unsafe { std::ptr::copy_nonoverlapping(row.as_ptr(), self.map.add(doff), n) };
            }
            dirty = [
                dirty[0].min(l),
                dirty[1].min(t),
                dirty[2].max(r),
                dirty[3].max(b),
            ];
        }
        if dirty[0] > dirty[2] {
            dirty = [0, 0, 0, 0];
        }
        self.end_write(odd, dirty);
    }
}

/// A 32-bit source image: `h` rows of `w` pixels starting at pixel (`x`, `y`) of `bits`,
/// a buffer of `src_h` rows of `stride` bytes. Negative `stride`: bottom-up rows (GDI
/// DIBs with a positive height), i.e. row 0 is the last one in memory.
pub struct Image<'a> {
    pub bits: &'a [u8],
    pub stride: isize,
    pub src_w: u32,
    pub src_h: u32,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Image<'_> {
    /// `n` bytes of row `y` from pixel `x`, or None when outside the buffer.
    fn row(&self, y: i32, x: i32, n: usize) -> Option<&[u8]> {
        if y < 0 || x < 0 || y >= self.src_h as i32 || x as usize * 4 + n > self.src_w as usize * 4
        {
            return None;
        }
        let pitch = self.stride.unsigned_abs();
        let line = if self.stride < 0 {
            self.src_h as usize - 1 - y as usize
        } else {
            y as usize
        };
        let off = line * pitch + x as usize * 4;
        self.bits.get(off..off + n)
    }
}

impl Frame {
    /// Records the window's client rect in its app's (virtual) coordinates, when changed.
    pub fn set_virtual_client(&mut self, r: [i32; 4]) {
        if self.virtual_client() == Some(r) {
            return;
        }
        for (i, v) in r.into_iter().enumerate() {
            self.header_u32(108 + i * 4, v as u32);
        }
        self.mapping.or_u32(96, FLAG_VIRTUAL_CLIENT);
    }

    /// The virtual client rect recorded by [`Frame::set_virtual_client`].
    pub fn virtual_client(&self) -> Option<[i32; 4]> {
        (self.read_u32(96) & FLAG_VIRTUAL_CLIENT != 0)
            .then(|| [0, 1, 2, 3].map(|i| self.read_u32(108 + i * 4) as i32))
    }

    /// The client rect in screen pixels ([`Frame::set_rects`]).
    pub fn client(&self) -> [i32; 4] {
        [0, 1, 2, 3].map(|i| self.read_u32(64 + i * 4) as i32)
    }

    /// Record where the window is (screen coordinates), so readers can crop the
    /// surface to the window or its client area without asking the app.
    pub fn set_rects(&mut self, window: [i32; 4], client: [i32; 4], visible: [i32; 4]) {
        let mut changed = false;
        for (base, r) in [(48, window), (64, client), (80, visible)] {
            for (i, v) in r.into_iter().enumerate() {
                changed |= self.read_u32(base + i * 4) != v as u32;
                self.header_u32(base + i * 4, v as u32);
            }
        }
        if changed {
            doorbell::ring();
        }
    }

    /// The in-process layer this window offers its presenter (PR1), or None.
    pub fn layer_offer(&self) -> Option<u32> {
        vmmate_presentlink::offer_of(
            self.read_u32(96),
            self.read_u32(vmmate_presentlink::OFFER_OFFSET),
        )
    }

    /// Offers context `id` to the presenter, or withdraws the offer (None): the id is written
    /// before the flag is set and after it is cleared, so a reader never sees the flag with a
    /// stale id. Returns whether the header changed (the doorbell rings then).
    pub fn set_layer_offer(&mut self, id: Option<u32>) -> bool {
        use vmmate_presentlink::{FLAG_LAYER_OFFER, OFFER_OFFSET};
        if self.layer_offer() == id {
            return false;
        }
        match id {
            Some(id) => {
                self.header_u32(OFFER_OFFSET, id);
                self.mapping.or_u32(96, FLAG_LAYER_OFFER);
            }
            None => {
                self.mapping.and_not_u32(96, FLAG_LAYER_OFFER);
                self.header_u32(OFFER_OFFSET, 0);
            }
        }
        doorbell::ring();
        true
    }

    /// Record whether the window is shown (WS_VISIBLE): a hidden window keeps its frame,
    /// and an on-screen presenter must not show it.
    pub fn set_shown(&mut self, shown: bool) {
        let v = if shown { SHOWN } else { HIDDEN };
        if self.read_u32(100) != v {
            self.header_u32(100, v);
            doorbell::ring();
        }
    }

    /// Copy the dirty rectangle of a 32-bit top-down source surface into the frame.
    /// `src_stride` is in bytes; rectangles are clamped to both surfaces.
    pub fn flush(
        &mut self,
        dirty: [i32; 4],
        src: &[u8],
        src_stride: usize,
        src_w: u32,
        src_h: u32,
    ) {
        let w = self.width.min(src_w) as i32;
        let h = self.height.min(src_h) as i32;
        let (l, t) = (dirty[0].clamp(0, w), dirty[1].clamp(0, h));
        let (r, b) = (dirty[2].clamp(l, w), dirty[3].clamp(t, h));
        if l == r || t == b {
            return;
        }
        let odd = self.begin_write();
        let row_bytes = (r - l) as usize * 4;
        for y in t..b {
            let so = y as usize * src_stride + l as usize * 4;
            let doff = HEADER + y as usize * self.stride as usize + l as usize * 4;
            if so + row_bytes > src.len() || doff + row_bytes > self.len {
                break;
            }
            // SAFETY: bounds checked above; source and mapping never overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(src.as_ptr().add(so), self.map.add(doff), row_bytes)
            };
        }
        self.end_write(odd, [l, t, r, b]);
    }
}

impl Frame {
    /// Write BGRA rows (`w` x `h`, top-down, or bottom-up as GL reads them back when
    /// `bottom_up`) at screen position (`sx`, `sy`); the frame's visible rect maps screen
    /// to surface coordinates. Clipped to the surface.
    ///
    /// While win32u emulates a display mode smaller than the screen (the frame holds a
    /// virtual client rect), the image is first scaled (bilinear) to the
    /// screen pixels it covers, like the GPU path's `GpuTarget::scaled`.
    pub fn blit(&mut self, sx: i32, sy: i32, w: u32, h: u32, bgra: &[u8], bottom_up: bool) {
        let need = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(4));
        if need.is_none_or(|n| bgra.len() < n) {
            return;
        }
        // bounded by the frame's pixel count (header values may come from another process)
        let limit = u64::from(self.width) * u64::from(self.height);
        if let Some((x, y, dw, dh)) = self
            .virtual_client()
            .and_then(|v| scale_place(v, self.client(), sx, sy, w, h))
            .filter(|&(_, _, dw, dh)| u64::from(dw) * u64::from(dh) <= limit)
        {
            let scaled = scale_bgra(bgra, w, h, bottom_up, dw, dh);
            self.blit_raw(x, y, dw, dh, &scaled, false);
            return;
        }
        self.blit_raw(sx, sy, w, h, bgra, bottom_up);
    }

    /// [`Frame::blit`] only inside the screen rectangles `clips` (a present of a window
    /// that other windows partly cover). In an emulated display mode the clips are not
    /// applied (presents are scaled there; the old behaviour).
    #[allow(
        clippy::too_many_arguments,
        reason = "blit's inputs plus the clip rectangles"
    )]
    pub fn blit_clipped(
        &mut self,
        sx: i32,
        sy: i32,
        w: u32,
        h: u32,
        bgra: &[u8],
        bottom_up: bool,
        clips: &[[i32; 4]],
    ) {
        let need = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(4));
        if need.is_none_or(|n| bgra.len() < n) {
            return;
        }
        let scaled = self
            .virtual_client()
            .and_then(|v| scale_place(v, self.client(), sx, sy, w, h))
            .is_some();
        if clips.is_empty() || scaled {
            return self.blit(sx, sy, w, h, bgra, bottom_up);
        }
        self.blit_raw_clipped(sx, sy, w, h, bgra, bottom_up, clips);
    }

    /// [`Frame::blit`] at screen pixels, unscaled.
    fn blit_raw(&mut self, sx: i32, sy: i32, w: u32, h: u32, bgra: &[u8], bottom_up: bool) {
        self.blit_raw_clipped(sx, sy, w, h, bgra, bottom_up, &[]);
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "blit_raw's inputs plus the clip rectangles"
    )]
    fn blit_raw_clipped(
        &mut self,
        sx: i32,
        sy: i32,
        w: u32,
        h: u32,
        bgra: &[u8],
        bottom_up: bool,
        clips: &[[i32; 4]],
    ) {
        let pitch = w as isize * 4;
        let img = Image {
            bits: bgra,
            stride: if bottom_up { -pitch } else { pitch },
            src_w: w,
            src_h: h,
            x: 0,
            y: 0,
            w,
            h,
        };
        self.put(sx, sy, &img, clips);
        self.mapping.or_u32(96, FLAG_GPU);
    }
}

/// `w` x `h` BGRA pixels (`bottom_up`: rows from the bottom) scaled bilinearly to
/// `dw` x `dh`, top-down (CPU presents in an emulated display mode).
pub fn scale_bgra(src: &[u8], w: u32, h: u32, bottom_up: bool, dw: u32, dh: u32) -> Vec<u8> {
    let (w, h, dw, dh) = (w as usize, h as usize, dw as usize, dh as usize);
    let mut out = vec![0u8; dw * dh * 4];
    if w == 0
        || h == 0
        || w.checked_mul(h)
            .and_then(|n| n.checked_mul(4))
            .is_none_or(|n| src.len() < n)
    {
        return out;
    }
    let row = |y: usize| if bottom_up { h - 1 - y } else { y };
    // source coordinate of a destination pixel centre, in 1/256 texels
    let map = |d: usize, dn: usize, sn: usize| -> (usize, usize, u32) {
        let c = ((2 * d + 1) * sn * 256 / (2 * dn)) as i64 - 128;
        let c = c.clamp(0, ((sn - 1) * 256) as i64) as usize;
        let i = c / 256;
        (i, (i + 1).min(sn - 1), (c % 256) as u32)
    };
    let xs: Vec<(usize, usize, u32)> = (0..dw).map(|x| map(x, dw, w)).collect();
    for y in 0..dh {
        let (y0, y1, fy) = map(y, dh, h);
        let (r0, r1) = (row(y0) * w * 4, row(y1) * w * 4);
        for (x, &(x0, x1, fx)) in xs.iter().enumerate() {
            for c in 0..4 {
                let p = |r: usize, xx: usize| u32::from(src[r + xx * 4 + c]);
                let top = p(r0, x0) * (256 - fx) + p(r0, x1) * fx;
                let bot = p(r1, x0) * (256 - fx) + p(r1, x1) * fx;
                out[(y * dw + x) * 4 + c] = ((top * (256 - fy) + bot * fy + 32768) >> 16) as u8;
            }
        }
    }
    out
}

/// Header flag: GPU-rendered content was presented into the frame.
pub const FLAG_GPU: u32 = 1;
/// Header flags bit 1: a process other than the owner wrote this frame.
const FLAG_FOREIGN: u32 = 2;
/// Header flags bit 2: bytes 108..124 hold the window's virtual client rect.
pub const FLAG_VIRTUAL_CLIENT: u32 = 4;

/// Where an image the app placed at (`x`, `y`), `w` x `h` (its virtual screen
/// coordinates) lands on the screen, given the window's client rect in both (left, top,
/// right, bottom): (x, y, w, h) in screen pixels, or None when the two are the same size
/// (no display mode emulated: no scaling). Win32u maps one coordinate space onto the other
/// with one ratio per axis, the mode centred; within a client rect that is this.
pub fn scale_place(
    virt: [i32; 4],
    raw: [i32; 4],
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) -> Option<(i32, i32, u32, u32)> {
    let (vw, vh) = (
        i64::from(virt[2]) - i64::from(virt[0]),
        i64::from(virt[3]) - i64::from(virt[1]),
    );
    let (rw, rh) = (
        i64::from(raw[2]) - i64::from(raw[0]),
        i64::from(raw[3]) - i64::from(raw[1]),
    );
    if vw <= 0 || vh <= 0 || rw <= 0 || rh <= 0 || (vw, vh) == (rw, rh) {
        return None;
    }
    // i128: header values are untrusted (another process may write the frame)
    let map = |p: i64, v0: i64, r0: i64, r: i64, v: i64| -> i64 {
        let m = i128::from(r0)
            + ((i128::from(p) - i128::from(v0)) * i128::from(r) + i128::from(v) / 2)
                .div_euclid(i128::from(v));
        m.clamp(i128::from(i64::MIN / 4), i128::from(i64::MAX / 4)) as i64
    };
    let sx = map(i64::from(x), i64::from(virt[0]), i64::from(raw[0]), rw, vw);
    let sy = map(i64::from(y), i64::from(virt[1]), i64::from(raw[1]), rh, vh);
    let ex = map(
        i64::from(x) + i64::from(w),
        i64::from(virt[0]),
        i64::from(raw[0]),
        rw,
        vw,
    );
    let ey = map(
        i64::from(y) + i64::from(h),
        i64::from(virt[1]),
        i64::from(raw[1]),
        rh,
        vh,
    );
    let (dw, dh) = (ex - sx, ey - sy);
    if dw <= 0 || dh <= 0 || dw > 16384 || dh > 16384 {
        return None;
    }
    Some((
        sx.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        sy.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        dw as u32,
        dh as u32,
    ))
}
/// Present scaling (`vmmate_gpucmd::cmd::present_flags` SCALE_*): 1:1, stretched over the
/// client, fitted into it with bars.
pub const SCALE_NONE: u32 = 0;
pub const SCALE_STRETCH: u32 = 1;
pub const SCALE_ASPECT: u32 = 2;

/// Where a Present lands on the screen (pixels): the `image` drawn into a `canvas` whose other
/// pixels are black (`canvas == image`: no bars).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fit {
    pub canvas: [i32; 4],
    pub image: [i32; 4],
}

/// The screen placement of an app's `w` x `h` image presented at (`x`, `y`) (its virtual
/// coordinates) into a window whose rects are given (screen pixels, from the frame header;
/// `virt`: the client rect in the app's coordinates while win32u emulates a display mode).
/// None: copied 1:1 as it is (no mode emulated, same size or SCALE_NONE).
///
/// - A Present at the client's origin of another size than the client is stretched over it
///   (`SCALE_STRETCH`) or fitted into it, aspect kept and centred (`SCALE_ASPECT`), as DXGI
///   and D3D9 do on Windows; then mapped from mode to screen pixels.
/// - Otherwise a Present in an emulated mode is mapped as it is ([`scale_place`]).
/// - The canvas is the client (or the image), widened on each side where the client touches
///   the window's edge and the visible rect reaches past the window: the surface a fullscreen
///   window gets beyond its rect in a mode of another aspect (its letterbox / pillarbox bars,
///   black). Never into the window's own non-client area.
///
/// Every input is untrusted (another process may write the frame): i64 arithmetic, sizes
/// capped at 16384, None when anything is empty or absurd.
#[allow(
    clippy::too_many_arguments,
    reason = "the scaling, the frame's four rects and the present's placement are separate inputs"
)]
pub fn fit_present(
    scaling: u32,
    virt: Option<[i32; 4]>,
    client: [i32; 4],
    window: [i32; 4],
    visible: [i32; 4],
    (x, y): (i32, i32),
    (w, h): (u32, u32),
) -> Option<Fit> {
    const MAX: i64 = 16384;
    let dims = |r: [i32; 4]| {
        (
            i64::from(r[2]) - i64::from(r[0]),
            i64::from(r[3]) - i64::from(r[1]),
        )
    };
    let ok = |(a, b): (i64, i64)| a > 0 && b > 0 && a <= MAX && b <= MAX;
    let vclient = virt.unwrap_or(client);
    let (vw, vh) = dims(vclient);
    let (iw, ih) = (i64::from(w), i64::from(h));
    if !ok(dims(client)) || !ok((vw, vh)) || !ok((iw, ih)) {
        return None;
    }
    let at_origin = (x, y) == (vclient[0], vclient[1]);
    let resized = (iw, ih) != (vw, vh);
    // the image in the app's coordinates
    let vimage = match scaling {
        SCALE_STRETCH if at_origin && resized => Some((x, y, vw, vh)),
        SCALE_ASPECT if at_origin && resized => {
            let (fw, fh) = if iw * vh > ih * vw {
                (vw, ((vw * ih + iw / 2) / iw).max(1))
            } else {
                (((vh * iw + ih / 2) / ih).max(1), vh)
            };
            let fx = i64::from(vclient[0]) + (vw - fw) / 2;
            let fy = i64::from(vclient[1]) + (vh - fh) / 2;
            Some((fx as i32, fy as i32, fw, fh))
        }
        _ => None,
    };
    let fitted = vimage.is_some();
    let (vx, vy, vwi, vhi) = vimage.unwrap_or((x, y, iw, ih));
    // mode -> screen pixels (identity without an emulated mode or at the same size)
    let image = match virt.and_then(|v| scale_place(v, client, vx, vy, vwi as u32, vhi as u32)) {
        Some((sx, sy, sw, sh)) => [
            sx,
            sy,
            sx.saturating_add(sw as i32),
            sy.saturating_add(sh as i32),
        ],
        // no mode emulated (or the same size): a fitted image stays in screen pixels as it is
        None if fitted => [
            vx,
            vy,
            vx.saturating_add(vwi as i32),
            vy.saturating_add(vhi as i32),
        ],
        None => return None,
    };
    if !ok(dims(image)) {
        return None;
    }
    let mut canvas = if fitted { client } else { image };
    // the bars beyond a fullscreen window's rect (only where the client has no border)
    if canvas[0] <= window[0] && client[0] == window[0] && visible[0] < window[0] {
        canvas[0] = visible[0];
    }
    if canvas[1] <= window[1] && client[1] == window[1] && visible[1] < window[1] {
        canvas[1] = visible[1];
    }
    if canvas[2] >= window[2] && client[2] == window[2] && visible[2] > window[2] {
        canvas[2] = visible[2];
    }
    if canvas[3] >= window[3] && client[3] == window[3] && visible[3] > window[3] {
        canvas[3] = visible[3];
    }
    let contains = canvas[0] <= image[0]
        && canvas[1] <= image[1]
        && canvas[2] >= image[2]
        && canvas[3] >= image[3];
    if !ok(dims(canvas)) || !contains {
        return None;
    }
    Some(Fit { canvas, image })
}

/// Header shown state (offset 100).
pub const SHOWN: u32 = 1;
pub const HIDDEN: u32 = 2;

type Shared = Arc<Mutex<Frame>>;

/// Frames by top-level window, so GL presents (render threads) and surface flushes
/// (window threads) of one window serialize on the same frame.
fn registry() -> &'static Mutex<HashMap<u64, Shared>> {
    static R: OnceLock<Mutex<HashMap<u64, Shared>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Top-level window `hwnd` is this process's (it has a surface here), so its changes reach
/// this process's window hooks (`VMMATE_PLACE_CACHE` caches only such windows).
#[cfg_attr(
    not(all(feature = "gpu", target_os = "macos")),
    allow(dead_code, reason = "used by the GPU present path (gpu.rs) only")
)]
pub(crate) fn owns_frame(hwnd: u64) -> bool {
    registry().lock().is_ok_and(|r| r.contains_key(&hwnd))
}

pub(crate) fn registry_blit(
    root: u64,
    sx: i32,
    sy: i32,
    w: u32,
    h: u32,
    bgra: &[u8],
    bottom_up: bool,
) {
    with_window_frame(root, |f| f.blit(sx, sy, w, h, bgra, bottom_up));
}

/// [`registry_blit`] of a present of window `hwnd`: only inside its visible region
/// ([`clip_of`]) when other windows cover part of it.
#[allow(
    clippy::too_many_arguments,
    reason = "registry_blit's inputs plus the presenting window"
)]
pub(crate) fn registry_blit_of(
    hwnd: u64,
    root: u64,
    sx: i32,
    sy: i32,
    w: u32,
    h: u32,
    bgra: &[u8],
    bottom_up: bool,
) {
    match clip_of(hwnd) {
        None => registry_blit(root, sx, sy, w, h, bgra, bottom_up),
        // entirely covered: nothing of it shows
        Some(c) if c.is_empty() => {}
        Some(c) => with_window_frame(root, |f| f.blit_clipped(sx, sy, w, h, bgra, bottom_up, &c)),
    }
}

/// Most rectangles of a window's visible region kept for its presents (the glue sends
/// none, i.e. no clipping, for a region of more).
pub const MAX_CLIP_RECTS: usize = 32;

/// Visible regions (screen rectangles: left, top, right, bottom) of windows whose
/// Direct3D presents other windows partly cover, by window. A window not in the map is
/// presented whole (the old behaviour, and every top-level window without children).
type Clips = HashMap<u64, ClipRegion>;

/// A window's recorded visible region.
#[derive(Clone)]
pub(crate) struct ClipRegion {
    /// Changes whenever the window's region changes (never 0): a present whose region
    /// differs from the previous one's copies its whole image, so pixels a child window
    /// covered before (now uncovered) are drawn again.
    #[cfg_attr(
        not(all(feature = "gpu", target_os = "macos")),
        allow(dead_code, reason = "read by the GPU present path (gpu.rs) only")
    )]
    pub(crate) generation: u64,
    pub(crate) rects: Arc<[[i32; 4]]>,
}

fn clips() -> &'static Mutex<Clips> {
    static C: OnceLock<Mutex<Clips>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The visible region of window `hwnd`'s client area for its presents: None = all of it.
pub(crate) fn clip_of(hwnd: u64) -> Option<Arc<[[i32; 4]]>> {
    clip_region(hwnd).map(|c| c.rects)
}

/// [`clip_of`] with its generation.
pub(crate) fn clip_region(hwnd: u64) -> Option<ClipRegion> {
    clips().lock().ok()?.get(&hwnd).cloned()
}

/// Records window `hwnd`'s visible region (`rects`: `count` screen rectangles of four i32,
/// Wine's region data) for its presents; a negative count (or more than
/// [`MAX_CLIP_RECTS`]) forgets it, i.e. the window is presented whole. 0 rectangles: the
/// window is entirely covered. The glue calls it from its placement lookup, on the
/// presenting thread, right before each present
/// (Chromium's web views are child windows over the browser's own swap-chain window; their
/// pixels were overwritten by the browser window's next full present).
fn set_clip(hwnd: u64, rects: Option<&[i32]>) {
    let Ok(mut m) = clips().lock() else { return };
    let Some(rects) = rects.filter(|r| r.len() / 4 <= MAX_CLIP_RECTS) else {
        m.remove(&hwnd);
        return;
    };
    let it = rects
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .filter(|r| r[0] < r[2] && r[1] < r[3]);
    // the same region as last time (every present of a window that did not move): no allocation
    if m.get(&hwnd)
        .is_some_and(|old| old.rects.iter().copied().eq(it.clone()))
    {
        return;
    }
    static GENERATION: AtomicU64 = AtomicU64::new(1);
    let v = ClipRegion {
        generation: GENERATION.fetch_add(1, Ordering::Relaxed),
        rects: it.collect(),
    };
    // A handful of covered windows per process; bounded anyway (stale handles drop out).
    if m.len() >= 256 && !m.contains_key(&hwnd) {
        m.clear();
    }
    m.insert(hwnd, v);
}

/// C: `frame_set_clip` (see [`set_clip`]).
///
/// # Safety
/// `rects` is null or points to `count * 4` readable i32 values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_frame_set_clip(hwnd: u64, rects: *const i32, count: i32) {
    // the glue places a presenter (VMMATE_PLACE_CACHE: a new one changes its root's clips)
    if placecache::on() {
        placecache::CACHE.placed(hwnd);
    }
    let n = match usize::try_from(count) {
        Ok(n) if n <= MAX_CLIP_RECTS && (n == 0 || !rects.is_null()) => n,
        _ => return set_clip(hwnd, None),
    };
    let r = if n == 0 {
        &[][..]
    } else {
        // SAFETY: per the contract, `rects` holds n * 4 readable values (n > 0, not null).
        unsafe { std::slice::from_raw_parts(rects, n * 4) }
    };
    set_clip(hwnd, Some(r));
}

/// Run `f` on the frame of top-level window `hwnd`: this process's own surface if it owns
/// the window, else the owner's frame file mapped by path (cross-process drawing: a
/// Direct3D/GL present or GDI blit from a process that did not create the window, e.g.
/// Chromium's GPU process drawing into the browser's window).
/// Runs `f` on `hwnd`'s frame when this process owns it (never another process's frame).
#[cfg_attr(
    not(all(feature = "gpu", target_os = "macos")),
    allow(
        dead_code,
        reason = "used only by the in-process present (gpu feature on macOS)"
    )
)]
pub(crate) fn with_own_frame(hwnd: u64, f: impl FnOnce(&mut Frame)) {
    let own = registry().lock().ok().and_then(|r| r.get(&hwnd).cloned());
    if let Some(fr) = own
        && let Ok(mut fr) = fr.lock()
    {
        f(&mut fr);
    }
}

pub(crate) fn with_window_frame(hwnd: u64, f: impl FnOnce(&mut Frame)) {
    let own = registry().lock().ok().and_then(|r| r.get(&hwnd).cloned());
    if let Some(fr) = own {
        if let Ok(mut fr) = fr.lock() {
            f(&mut fr);
        }
        return;
    }
    let Some(dir) = frames_dir() else { return };
    with_foreign_frame(&dir, hwnd, f);
}

/// Frames of other processes' windows, mapped on first use and re-mapped when the owner
/// replaced the file (resize). One `stat` per draw call keeps the mapping honest.
pub(crate) fn with_foreign_frame(dir: &Path, hwnd: u64, f: impl FnOnce(&mut Frame)) {
    static FOREIGN: OnceLock<Mutex<HashMap<u64, Frame>>> = OnceLock::new();
    let Ok(mut map) = FOREIGN.get_or_init(|| Mutex::new(HashMap::new())).lock() else {
        return;
    };
    if map
        .get(&hwnd)
        .is_some_and(|fr| !fr.is_current() || fr.path.parent() != Some(dir))
    {
        map.remove(&hwnd);
    }
    if !map.contains_key(&hwnd) {
        let Some(fr) = Frame::open(dir, hwnd) else {
            return;
        };
        if map.len() >= 64 {
            map.retain(|_, fr| fr.is_current());
        }
        map.insert(hwnd, fr);
    }
    if let Some(fr) = map.get_mut(&hwnd) {
        // The owner learns that its windows are drawn from outside (its popup
        // surfaces then share the frame's pages too).
        fr.mapping.or_u32(96, FLAG_FOREIGN);
        f(fr);
    }
}

/// The version of the C boundary to winemagic's glue (engine/winemagic/vmmate_display_api.h, whose
/// entries `scripts/check-ffi.py` checks against these exports). The glue loads this crate as
/// libvmmate_display.dylib at run time and refuses another version (engine/winemagic/
/// vmmate_display.h, VMMATE_DISPLAY_ABI): bump both when an `vmm_*` export changes.
pub const GLUE_ABI: u32 = 7;

/// The boundary version, the first symbol the glue resolves.
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_display_abi_version() -> u32 {
    GLUE_ABI
}

/// Whether this process's window surfaces must draw straight into their frame file (a
/// DIB section on it) rather than into private memory copied at flush: true once any of
/// its frames was written by another process (Chromium's GPU process drawing into its
/// windows: a private surface's next flush would overwrite that drawing), or with
/// `VMMATE_POPUP_SURFACES=shared`. Sticky for the process. Top-level windows always
/// share; this decides for owned popups (menus, tooltips, autocomplete lists), whose
/// private surfaces cost no wineserver round trip.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_frames_shared_popups() -> i32 {
    static SHARED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static FORCED: OnceLock<bool> = OnceLock::new();
    if SHARED.load(Ordering::Relaxed)
        || *FORCED
            .get_or_init(|| std::env::var("VMMATE_POPUP_SURFACES").is_ok_and(|v| v == "shared"))
    {
        return 1;
    }
    let foreign = registry().lock().is_ok_and(|r| {
        r.values()
            .any(|f| f.lock().is_ok_and(|f| f.read_u32(96) & FLAG_FOREIGN != 0))
    });
    if foreign {
        SHARED.store(true, Ordering::Relaxed);
    }
    i32::from(foreign)
}

/// Present top-down BGRA pixels (`w` x `h`) at screen position (`sx`, `sy`) into the frame
/// of top-level window `root` (Direct3D swap chains, via winemagic.drv's present entry).
///
/// # Safety
/// `bgra` points to `w * h * 4` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_frame_blit(
    root: u64,
    sx: i32,
    sy: i32,
    w: u32,
    h: u32,
    bgra: *const u8,
) {
    let Some(len) = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
    else {
        return;
    };
    if bgra.is_null() || len == 0 {
        return;
    }
    // SAFETY: per the contract (len = w * h * 4, not overflowed).
    let px = unsafe { std::slice::from_raw_parts(bgra, len) };
    registry_blit(root, sx, sy, w, h, px, false);
}

/// [`vmm_frame_blit`] of a present of window `hwnd` (the CPU present path, winemagic's unix
/// call 1): only inside its visible region ([`vmm_frame_set_clip`]), like the GPU presents.
///
/// # Safety
/// `bgra` points to `w * h * 4` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_frame_blit_of(
    hwnd: u64,
    root: u64,
    sx: i32,
    sy: i32,
    w: u32,
    h: u32,
    bgra: *const u8,
) {
    let Some(len) = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
    else {
        return;
    };
    if bgra.is_null() || len == 0 {
        return;
    }
    // SAFETY: per the contract (len = w * h * 4, not overflowed).
    let px = unsafe { std::slice::from_raw_parts(bgra, len) };
    registry_blit_of(hwnd, root, sx, sy, w, h, px, false);
}

/// What C holds for a window surface.
struct Handle {
    hwnd: u64,
    frame: Shared,
}

impl Drop for Frame {
    fn drop(&mut self) {
        // The mapping goes with the last `Arc<Mapping>` (a GPU copy may still hold it).
        // Only the owner removes the file, and only if a newer surface of the same window
        // has not already replaced it.
        if self.owned && self.is_current() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// A consistent copy of a frame: tightly packed RGB rows, top row first.
pub struct Snapshot {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub seq: u64,
    pub window: [i32; 4],
    pub client: [i32; 4],
    pub visible: [i32; 4],
    /// GPU content was presented here: authoritative even if it is a single colour.
    pub gpu: bool,
    /// The client rect in the coordinates the window's app sees (the ones input takes),
    /// recorded by Direct3D and OpenGL presents; differs from `client` (screen pixels) while
    /// win32u emulates a display mode smaller than the screen.
    pub virtual_client: Option<[i32; 4]>,
}

impl Snapshot {
    /// Crop to a screen-space rectangle (window or client), clamped to the surface.
    /// Returns (rgb, width, height).
    pub fn crop(&self, screen: [i32; 4]) -> (Vec<u8>, u32, u32) {
        let (ox, oy) = (self.visible[0], self.visible[1]);
        // saturating: the rects are header values a guest process writes
        let l = screen[0].saturating_sub(ox).clamp(0, self.width as i32) as usize;
        let t = screen[1].saturating_sub(oy).clamp(0, self.height as i32) as usize;
        let r = screen[2]
            .saturating_sub(ox)
            .clamp(l as i32, self.width as i32) as usize;
        let b = screen[3]
            .saturating_sub(oy)
            .clamp(t as i32, self.height as i32) as usize;
        let (w, h) = (r - l, b - t);
        let mut out = Vec::with_capacity(w * h * 3);
        for y in t..b {
            let row = (y * self.width as usize + l) * 3;
            out.extend_from_slice(&self.rgb[row..row + w * 3]);
        }
        (out, w as u32, h as u32)
    }

    /// Screen pixels per app (client) coordinate unit, (x, y), while win32u emulates a
    /// display mode smaller than the screen and a present recorded the window's virtual
    /// client rect; None at 1:1. Header values come from the guest: only ratios of 1 to 8
    /// count (an emulated mode is never larger than the screen, so a capture never grows).
    pub fn client_scale(&self) -> Option<(f64, f64)> {
        let v = self.virtual_client?;
        let c = self.client;
        let size = |r: [i32; 4]| {
            (
                i64::from(r[2]) - i64::from(r[0]),
                i64::from(r[3]) - i64::from(r[1]),
            )
        };
        let ((vw, vh), (cw, ch)) = (size(v), size(c));
        if vw <= 0 || vh <= 0 || cw <= 0 || ch <= 0 || (vw, vh) == (cw, ch) {
            return None;
        }
        let (sx, sy) = (cw as f64 / vw as f64, ch as f64 / vh as f64);
        let sane = |s: f64| (1.0..=8.0).contains(&s);
        (sane(sx) && sane(sy)).then_some((sx, sy))
    }

    /// [`Snapshot::crop`] of `screen`, then, while [`Snapshot::client_scale`] is not 1:1,
    /// scaled (bilinear) so that one image pixel is one client coordinate unit: pixel (x, y)
    /// of a client-area capture is the client point (x, y) that input takes. Returns (rgb,
    /// width, height, the scale applied: screen pixels per image pixel).
    pub fn crop_client_units(&self, screen: [i32; 4]) -> (Vec<u8>, u32, u32, Option<(f64, f64)>) {
        let (rgb, w, h) = self.crop(screen);
        let Some((sx, sy)) = self.client_scale() else {
            return (rgb, w, h, None);
        };
        let dw = ((f64::from(w) / sx).round() as u32).max(1);
        let dh = ((f64::from(h) / sy).round() as u32).max(1);
        if w == 0 || h == 0 || (dw, dh) == (w, h) {
            return (rgb, w, h, None);
        }
        (scale_rgb(&rgb, w, h, dw, dh), dw, dh, Some((sx, sy)))
    }
}

/// `w` x `h` RGB pixels scaled bilinearly to `dw` x `dh` (screenshots in client units).
pub fn scale_rgb(src: &[u8], w: u32, h: u32, dw: u32, dh: u32) -> Vec<u8> {
    let (w, h, dw, dh) = (w as usize, h as usize, dw as usize, dh as usize);
    let mut out = vec![0u8; dw * dh * 3];
    if w == 0 || h == 0 || src.len() < w * h * 3 {
        return out;
    }
    // source coordinate of a destination pixel centre, in 1/256 pixels
    let map = |d: usize, dn: usize, sn: usize| -> (usize, usize, u32) {
        let c = ((2 * d + 1) * sn * 256 / (2 * dn)) as i64 - 128;
        let c = c.clamp(0, ((sn - 1) * 256) as i64) as usize;
        let i = c / 256;
        (i, (i + 1).min(sn - 1), (c % 256) as u32)
    };
    for y in 0..dh {
        let (y0, y1, fy) = map(y, dh, h);
        for x in 0..dw {
            let (x0, x1, fx) = map(x, dw, w);
            let px = |xx: usize, yy: usize, k: usize| u32::from(src[(yy * w + xx) * 3 + k]);
            for k in 0..3 {
                let top = px(x0, y0, k) * (256 - fx) + px(x1, y0, k) * fx;
                let bot = px(x0, y1, k) * (256 - fx) + px(x1, y1, k) * fx;
                out[(y * dw + x) * 3 + k] = ((top * (256 - fy) + bot * fy + (1 << 15)) >> 16) as u8;
            }
        }
    }
    out
}

/// A frame's header without its pixels: which window it is and where (VMMate side; a
/// 128-byte read, no mapping).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameInfo {
    pub hwnd: u64,
    pub width: u32,
    pub height: u32,
    pub window: [i32; 4],
    pub visible: [i32; 4],
    /// The window is hidden (an engine without the shown state reports every frame shown).
    pub hidden: bool,
    /// Unix pid of the process that created the frame (0: not reported).
    pub owner: u32,
    /// The in-process layer (a CAContext id) the window offers (PR1), or None.
    pub offer: Option<u32>,
}

impl FrameInfo {
    /// The creating process still exists (or the engine does not report it): a frame left
    /// behind by a process that exited is stale.
    pub fn owner_alive(&self) -> bool {
        if self.owner == 0 {
            return true;
        }
        // SAFETY: signal 0 only checks for existence and permission.
        let r = unsafe { libc::kill(self.owner as libc::pid_t, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

/// Open `<dir>/<hwnd>.frame` for reading. The frames directory is the guest's and the reader
/// (controller, presenter) is not confined: the directory and the file are opened without
/// following links, `O_NONBLOCK` (a FIFO cannot block the open), and only a regular file of at
/// least a header and at most `MAX_FRAME` bytes is returned, with its length.
fn open_frame(dir: &Path, hwnd: u64) -> std::io::Result<(std::fs::File, u64)> {
    use std::io::{Error, ErrorKind};
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    const MAX_FRAME: u64 = 256 << 20;
    let d = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "NUL in path"))?;
    // SAFETY: d is a valid NUL-terminated path.
    let dfd = unsafe {
        libc::open(
            d.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dfd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: dfd was just opened and is owned here.
    let dfd = unsafe { std::os::fd::OwnedFd::from_raw_fd(dfd) };
    let name = std::ffi::CString::new(format!("{hwnd:x}.frame")).expect("no NUL");
    // SAFETY: dfd is an open directory, name valid.
    let fd = unsafe {
        libc::openat(
            dfd.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: fd was just opened and is owned by the File.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let m = file.metadata()?;
    if !m.file_type().is_file() || m.len() < HEADER as u64 || m.len() > MAX_FRAME {
        return Err(Error::new(ErrorKind::InvalidData, "not a frame file"));
    }
    Ok((file, m.len()))
}

/// Frame files [`list`] looks at, at most (other names in the directory do not count).
pub const LIST_SCAN_MAX: usize = 8192;

/// Headers of every frame in `dir` (one per visible top-level window), in no particular
/// order. Files that are not complete VMMate frames are skipped.
pub fn list(dir: &Path) -> Vec<FrameInfo> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    // the directory is the guest's: a flood of frames must not make every listing unbounded
    // (only frame names count: side files and the rest never crowd frames out)
    rd.flatten()
        .filter_map(|e| {
            let name = e.file_name();
            u64::from_str_radix(name.to_str()?.strip_suffix(".frame")?, 16).ok()
        })
        .take(LIST_SCAN_MAX)
        .filter_map(|hwnd| info(dir, hwnd))
        .collect()
}

fn info(dir: &Path, hwnd: u64) -> Option<FrameInfo> {
    use std::os::unix::fs::FileExt;
    let mut h = [0u8; HEADER];
    let (file, len) = open_frame(dir, hwnd).ok()?;
    file.read_exact_at(&mut h, 0).ok()?;
    let rd = |off: usize| u32::from_le_bytes([h[off], h[off + 1], h[off + 2], h[off + 3]]);
    if &h[..4] != MAGIC || rd(4) != VERSION || rd(20) != FORMAT_BGRX {
        return None;
    }
    // the sizes a reader would allocate from must fit the file (another process writes it)
    let (w, ht, stride) = (u64::from(rd(8)), u64::from(rd(12)), u64::from(rd(16)));
    if w == 0 || ht == 0 || stride < w * 4 || HEADER as u64 + stride * ht > len {
        return None;
    }
    let rect = |off: usize| {
        [
            rd(off) as i32,
            rd(off + 4) as i32,
            rd(off + 8) as i32,
            rd(off + 12) as i32,
        ]
    };
    Some(FrameInfo {
        hwnd,
        width: rd(8),
        height: rd(12),
        window: rect(48),
        visible: rect(80),
        hidden: rd(100) == HIDDEN,
        owner: rd(104),
        offer: vmmate_presentlink::offer_of(rd(96), rd(vmmate_presentlink::OFFER_OFFSET)),
    })
}

/// The publish counter of `hwnd`'s frame (header offset 24, even when stable): a 32-byte
/// read, so a presenter can tell whether anything changed before reading the pixels.
pub fn frame_seq(dir: &Path, hwnd: u64) -> Option<u64> {
    use std::os::unix::fs::FileExt;
    let mut h = [0u8; 32];
    open_frame(dir, hwnd)
        .ok()?
        .0
        .read_exact_at(&mut h, 0)
        .ok()?;
    (&h[..4] == MAGIC)
        .then(|| u64::from_le_bytes([h[24], h[25], h[26], h[27], h[28], h[29], h[30], h[31]]))
}

/// [`frame_seq`] and the identity (dev, inode) of the file it was read from: a resized
/// surface replaces the file, whose publications count from 0 again.
pub fn frame_seq_id(dir: &Path, hwnd: u64) -> Option<(u64, (u64, u64))> {
    use std::os::unix::fs::{FileExt, MetadataExt};
    let mut h = [0u8; 32];
    let (file, _) = open_frame(dir, hwnd).ok()?;
    file.read_exact_at(&mut h, 0).ok()?;
    let m = file.metadata().ok()?;
    (&h[..4] == MAGIC).then(|| {
        (
            u64::from_le_bytes(h[24..32].try_into().expect("8 bytes")),
            (m.dev(), m.ino()),
        )
    })
}

/// Read the frame of `hwnd` (VMMate side). Retries while a flush is in progress.
pub fn read(dir: &Path, hwnd: u64) -> std::io::Result<Snapshot> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::FileExt;
    // Read with pread into our own memory, never mapped: a guest truncating a mapped file would
    // raise SIGBUS in the reader (`open_frame` for the open itself).
    let (file, len) = open_frame(dir, hwnd)?;
    let mut hdr = [0u8; HEADER];
    file.read_exact_at(&mut hdr, 0)?;
    let rd =
        |b: &[u8], off: usize| u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]);
    if hdr[..4] != *MAGIC || rd(&hdr, 4) != VERSION || rd(&hdr, 20) != FORMAT_BGRX {
        return Err(Error::new(ErrorKind::InvalidData, "not a vmmate frame"));
    }
    let (w, h, stride) = (rd(&hdr, 8), rd(&hdr, 12), rd(&hdr, 16) as usize);
    let body = stride
        .checked_mul(h as usize)
        .filter(|b| (HEADER as u64) + (*b as u64) <= len && stride >= w as usize * 4)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "frame size mismatch"))?;
    let seq_at = |f: &std::fs::File| -> std::io::Result<u64> {
        let mut b = [0u8; 8];
        f.read_exact_at(&mut b, 24)?;
        Ok(u64::from_le_bytes(b))
    };
    let rect = |b: &[u8], off: usize| {
        [
            rd(b, off) as i32,
            rd(b, off + 4) as i32,
            rd(b, off + 8) as i32,
            rd(b, off + 12) as i32,
        ]
    };
    let mut buf = vec![0u8; HEADER + body];
    for _ in 0..200 {
        let s1 = seq_at(&file)?;
        if s1 & 1 == 1 {
            std::thread::sleep(std::time::Duration::from_micros(200));
            continue;
        }
        // a short read (the file shrank meanwhile) is an error, never a fault
        file.read_exact_at(&mut buf, 0)?;
        fence(Ordering::Acquire);
        if seq_at(&file)? != s1 {
            continue;
        }
        let mut rgb = vec![0u8; w as usize * h as usize * 3];
        for y in 0..h as usize {
            let row = &buf[HEADER + y * stride..HEADER + y * stride + w as usize * 4];
            let out = &mut rgb[y * w as usize * 3..(y + 1) * w as usize * 3];
            for (o, px) in out
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(row.as_chunks::<4>().0)
            {
                o.copy_from_slice(&[px[2], px[1], px[0]]);
            }
        }
        return Ok(Snapshot {
            width: w,
            height: h,
            rgb,
            seq: s1 / 2,
            window: rect(&buf, 48),
            client: rect(&buf, 64),
            visible: rect(&buf, 80),
            gpu: rd(&buf, 96) & FLAG_GPU != 0,
            virtual_client: (rd(&buf, 96) & FLAG_VIRTUAL_CLIENT != 0).then(|| rect(&buf, 108)),
        });
    }
    Err(Error::new(ErrorKind::WouldBlock, "frame kept changing"))
}

/// What [`read_into`] copied: the frame's publication count (header seq / 2), the dirty rect of
/// its last publication (surface coordinates), its surface size, its visible rect, and the
/// identity of the file (a resize replaces it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Copied {
    pub seq: u64,
    pub dirty: [i32; 4],
    pub width: u32,
    pub height: u32,
    pub visible: [i32; 4],
    pub file: (u64, u64),
}

/// Copy part of `hwnd`'s frame straight into `dst` (BGRX rows as the frame holds them,
/// `dst_stride` bytes apart; an on-screen presenter's IOSurface): no conversion, no
/// intermediate buffer. `region` gets the header as read (publication count and last dirty
/// rect) and returns the surface rectangle to copy; it is clipped to the frame and to the
/// `dst_w` x `dst_h` destination. Consistent under the frame's seqlock, read with `pread`
/// (never mapped: a guest truncating the file cannot fault the reader). Never waits: while a
/// writer holds the lock it returns `WouldBlock`, with nothing of `dst` written (the writer's
/// release rings the doorbell again); when the frame changed during three reads in a row,
/// `Interrupted` (part of the region may hold newer pixels). Pixels outside the rectangle
/// are left as they were.
pub fn read_into(
    dir: &Path,
    hwnd: u64,
    dst: &mut [u8],
    dst_stride: usize,
    (dst_w, dst_h): (u32, u32),
    region: impl Fn(u64, [i32; 4]) -> [i32; 4],
) -> std::io::Result<Copied> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{FileExt, MetadataExt};
    let (file, len) = open_frame(dir, hwnd)?;
    let meta = file.metadata()?;
    let id = (meta.dev(), meta.ino());
    let rd =
        |b: &[u8], off: usize| u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]);
    let rect = |b: &[u8], off: usize| [0, 4, 8, 12].map(|i| rd(b, off + i) as i32);
    if dst_stride < dst_w as usize * 4 || dst.len() < dst_stride.saturating_mul(dst_h as usize) {
        return Err(Error::new(ErrorKind::InvalidInput, "destination too small"));
    }
    let mut hdr = [0u8; HEADER];
    let mut written = false;
    for _ in 0..3 {
        file.read_exact_at(&mut hdr, 0)?;
        let s1 = u64::from_le_bytes(hdr[24..32].try_into().expect("8 bytes"));
        if s1 & 1 == 1 {
            return Err(Error::new(
                if written {
                    ErrorKind::Interrupted
                } else {
                    ErrorKind::WouldBlock
                },
                "a writer holds the frame",
            ));
        }
        if hdr[..4] != *MAGIC || rd(&hdr, 4) != VERSION || rd(&hdr, 20) != FORMAT_BGRX {
            return Err(Error::new(ErrorKind::InvalidData, "not a vmmate frame"));
        }
        let (w, h, stride) = (rd(&hdr, 8), rd(&hdr, 12), rd(&hdr, 16) as usize);
        if stride < w as usize * 4
            || stride
                .checked_mul(h as usize)
                .is_none_or(|b| HEADER as u64 + b as u64 > len)
        {
            return Err(Error::new(ErrorKind::InvalidData, "frame size mismatch"));
        }
        let dirty = rect(&hdr, 32);
        let r = region(s1 / 2, dirty);
        let (cw, ch) = (w.min(dst_w) as i32, h.min(dst_h) as i32);
        let (l, t) = (r[0].clamp(0, cw), r[1].clamp(0, ch));
        let (rr, b) = (r[2].clamp(l, cw), r[3].clamp(t, ch));
        let (l, t, rr, b) = (l as usize, t as usize, rr as usize, b as usize);
        if rr > l && b > t {
            written = true;
            vmmate_bstats::unix::add(
                vmmate_bstats::col::PRESENT_PREAD_BYTES,
                ((rr - l) * 4 * (b - t)) as u64,
            );
            if l == 0 && rr * 4 == stride && stride == dst_stride {
                // whole rows, same layout: one read
                let span = &mut dst[t * dst_stride..b * dst_stride];
                file.read_exact_at(span, (HEADER + t * stride) as u64)?;
            } else {
                let n = (rr - l) * 4;
                for y in t..b {
                    let o = y * dst_stride + l * 4;
                    file.read_exact_at(&mut dst[o..o + n], (HEADER + y * stride + l * 4) as u64)?;
                }
            }
        }
        fence(Ordering::Acquire);
        let mut s2 = [0u8; 8];
        file.read_exact_at(&mut s2, 24)?;
        if u64::from_le_bytes(s2) != s1 {
            continue;
        }
        return Ok(Copied {
            seq: s1 / 2,
            dirty,
            width: w,
            height: h,
            visible: rect(&hdr, 80),
            file: id,
        });
    }
    Err(Error::new(
        if written {
            ErrorKind::Interrupted
        } else {
            ErrorKind::WouldBlock
        },
        "frame kept changing",
    ))
}

#[cfg(test)]
mod read_into_tests {
    use super::*;

    #[test]
    fn a_take_over_publishes_the_whole_surface_and_the_late_writer_nothing() {
        let d = std::env::temp_dir().join(format!("vmm-takeover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = Frame::create(&d, 0x79, 8, 4).unwrap();
        let m = f.mapping.clone();
        let a = m.begin_write(); // A holds the lock "too long"
        let m2 = m.clone();
        let b = std::thread::spawn(move || m2.begin_write()).join().unwrap();
        assert_eq!(b, a + 2, "the take-over moves the word to a new odd value");
        m.end_write(a, [1, 1, 2, 2]); // A, late: neither publishes nor releases
        assert_eq!(m.seq().load(Ordering::Relaxed), b);
        assert_eq!(m.get_u32(32), 0, "no rect of A's");
        m.end_write(b, [3, 3, 4, 4]);
        assert_eq!(m.seq().load(Ordering::Relaxed), b + 1);
        let rect = [0, 1, 2, 3].map(|i| m.get_u32(32 + i * 4) as i32);
        assert_eq!(
            rect,
            [0, 0, i32::MAX, i32::MAX],
            "the taker publishes the whole surface"
        );
        // an ordinary acquisition afterwards publishes its own rect
        let c = m.begin_write();
        m.end_write(c, [5, 5, 6, 6]);
        assert_eq!(m.get_u32(32), 5);
        drop(f);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn copies_regions_in_place_and_tracks_publications() {
        let d = std::env::temp_dir().join(format!("vmm-readinto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut f = Frame::create(&d, 0x77, 8, 4).unwrap();
        f.set_rects([10, 20, 18, 24], [10, 20, 18, 24], [10, 20, 18, 24]);
        // pixel (x, y) = [x, y, 7, 0]
        let src: Vec<u8> = (0..4u8)
            .flat_map(|y| (0..8u8).flat_map(move |x| [x, y, 7, 0]))
            .collect();
        f.flush([0, 0, 8, 4], &src, 32, 8, 4);
        // same layout, whole frame: one read
        let mut dst = vec![0xAAu8; 32 * 4];
        let c = read_into(&d, 0x77, &mut dst, 32, (8, 4), |_, _| {
            [0, 0, i32::MAX, i32::MAX]
        })
        .unwrap();
        assert_eq!(dst, src);
        assert_eq!((c.seq, c.dirty, c.width, c.height), (1, [0, 0, 8, 4], 8, 4));
        assert_eq!(c.visible, [10, 20, 18, 24]);
        // a wider destination (IOSurface row padding) and a smaller one (cropped)
        let mut dst = vec![0xAAu8; 64 * 3];
        read_into(&d, 0x77, &mut dst, 64, (5, 3), |_, _| [0, 0, 99, 99]).unwrap();
        assert_eq!(&dst[64 + 4 * 4..64 + 5 * 4], &[4, 1, 7, 0]);
        assert_eq!(
            dst[64 + 5 * 4],
            0xAA,
            "column 5 is outside the 5-wide destination"
        );
        assert_eq!(dst[2 * 64 + 20], 0xAA);
        // only the region: the last publication's dirty rect
        let blue: Vec<u8> = [255u8, 0, 0, 0].repeat(32);
        f.flush([2, 1, 4, 3], &blue, 32, 8, 4);
        let mut dst = src.clone();
        let c = read_into(&d, 0x77, &mut dst, 32, (8, 4), |seq, dirty| {
            assert_eq!(seq, 2);
            dirty
        })
        .unwrap();
        assert_eq!(c.dirty, [2, 1, 4, 3]);
        assert_eq!(&dst[32 + 8..32 + 16], &[255, 0, 0, 0, 255, 0, 0, 0]);
        assert_eq!(
            &dst[32 + 16..32 + 20],
            &[4, 1, 7, 0],
            "outside the dirty rect: kept"
        );
        // a destination smaller than it claims, and no frame
        assert!(read_into(&d, 0x77, &mut [0u8; 8], 32, (8, 4), |_, d| d).is_err());
        assert!(read_into(&d, 0x78, &mut dst, 32, (8, 4), |_, d| d).is_err());
        drop(f);
        let _ = std::fs::remove_dir_all(&d);
    }
}

// ---------------- C ABI for engine/winemagic/glue.c ----------------

fn frames_dir() -> Option<PathBuf> {
    let d = std::env::var_os("VMMATE_FRAMES")?;
    let p = PathBuf::from(d);
    p.is_dir().then_some(p)
}

/// The virtual screen agents' apps see: `VMMATE_SCREEN=<w>x<h>[@<hz>]` (default
/// 1920x1080, clamped to 640x480..7680x4320). Wine's own fallback is 1024x768, which clips
/// the windows of most modern apps and games.
pub fn screen_size() -> (u32, u32) {
    parse_screen_size(vmmate_brand::var("VMMATE_SCREEN").ok().as_deref())
}

fn parse_screen_size(spec: Option<&str>) -> (u32, u32) {
    spec.and_then(|v| {
        let (w, h) = v.split('@').next()?.split_once(['x', 'X'])?;
        Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
    })
    .map(|(w, h): (u32, u32)| (w.clamp(640, 7680), h.clamp(480, 4320)))
    .unwrap_or((1920, 1080))
}

/// The virtual screen's refresh rate (`VMMATE_SCREEN=<w>x<h>@<hz>`, default 60 Hz,
/// clamped to 24..240): what Windows reports for the display mode, and the vblank rate of
/// vmmate-d3d's DXGI outputs (same parsing as `vmmate_d3d::vblank`).
pub fn screen_refresh() -> u32 {
    parse_screen_refresh(vmmate_brand::var("VMMATE_SCREEN").ok().as_deref())
}

fn parse_screen_refresh(spec: Option<&str>) -> u32 {
    spec.and_then(|s| s.split_once('@'))
        .and_then(|(_, hz)| hz.trim().parse::<u32>().ok())
        .map_or(60, |hz| hz.clamp(24, 240))
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_screen_refresh() -> u32 {
    screen_refresh()
}

#[cfg(test)]
mod screen_tests {
    use super::*;

    #[test]
    fn screen_spec_with_and_without_refresh() {
        assert_eq!(parse_screen_size(None), (1920, 1080));
        assert_eq!(parse_screen_size(Some("1280x800")), (1280, 800));
        assert_eq!(parse_screen_size(Some("1280x800@120")), (1280, 800));
        assert_eq!(parse_screen_size(Some("100x100@30")), (640, 480));
        assert_eq!(parse_screen_refresh(None), 60);
        assert_eq!(parse_screen_refresh(Some("1280x800")), 60);
        assert_eq!(parse_screen_refresh(Some("1280x800@120")), 120);
        assert_eq!(parse_screen_refresh(Some("1280x800@5")), 24);
        assert_eq!(parse_screen_refresh(Some("1280x800@fast")), 60);
    }

    fn snap(w: u32, h: u32, client: [i32; 4], virtual_client: Option<[i32; 4]>) -> Snapshot {
        // pixel (x, y) = (x, y, 0) clamped to bytes: a gradient that shows where a crop came from
        let rgb = (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| [x.min(255) as u8, y.min(255) as u8, 0]))
            .collect();
        Snapshot {
            width: w,
            height: h,
            rgb,
            seq: 0,
            window: client,
            client,
            visible: [
                client[0],
                client[1],
                client[0] + w as i32,
                client[1] + h as i32,
            ],
            gpu: true,
            virtual_client,
        }
    }

    #[test]
    fn screenshots_are_in_client_units_in_an_emulated_mode() {
        // EU3: a 1280x960 mode on a 1920x1080 screen covers 1440x1080 screen pixels
        let s = snap(1440, 1080, [240, 0, 1680, 1080], Some([0, 0, 1280, 960]));
        assert_eq!(s.client_scale(), Some((1.125, 1.125)));
        let (rgb, w, h, scale) = s.crop_client_units(s.client);
        assert_eq!((w, h, scale), (1280, 960, Some((1.125, 1.125))));
        assert_eq!(rgb.len(), 1280 * 960 * 3);
        // client point (100, 100) shows screen pixel (112.5, 112.5)
        let o = (100 * 1280 + 100) * 3;
        assert!((i32::from(rgb[o]) - 113).abs() <= 1, "{}", rgb[o]);
        assert!((i32::from(rgb[o + 1]) - 113).abs() <= 1, "{}", rgb[o + 1]);
        // no virtual rect, or the same size: the crop as it is
        let s = snap(64, 48, [0, 0, 64, 48], None);
        assert_eq!(s.crop_client_units(s.client).1, 64);
        let s = snap(64, 48, [0, 0, 64, 48], Some([0, 0, 64, 48]));
        assert_eq!(s.crop_client_units(s.client).3, None);
        // guest-written nonsense is ignored: a virtual rect larger than the screen's
        // (the capture would grow), absurd ratios, empty rects
        for v in [[0, 0, 128, 96], [0, 0, 1, 1], [0, 0, 0, 0], [10, 10, 5, 5]] {
            let s = snap(64, 48, [0, 0, 64, 48], Some(v));
            assert_eq!(s.client_scale(), None, "{v:?}");
            assert_eq!(s.crop_client_units(s.client).1, 64);
        }
        // a whole-window capture scales by the same factor
        let s = snap(90, 90, [0, 0, 90, 90], Some([0, 0, 60, 60]));
        assert_eq!(s.crop_client_units([0, 0, 90, 90]).1, 60);
    }

    #[test]
    fn scale_rgb_keeps_solid_colours_and_corners() {
        let src: Vec<u8> = [10u8, 20, 30].repeat(9 * 6);
        let d = super::scale_rgb(&src, 9, 6, 4, 3);
        assert_eq!(d, [10u8, 20, 30].repeat(12));
        // short input: no panic, black
        assert_eq!(super::scale_rgb(&[1, 2], 9, 6, 2, 2), vec![0; 12]);
    }

    #[test]
    fn fit_present_stretches_fits_and_finds_the_bars() {
        use super::{Fit, SCALE_ASPECT, SCALE_NONE, SCALE_STRETCH, fit_present};
        // native mode, a 1920x1080 borderless window at the origin: a 960x540 swap chain
        let c = [0, 0, 1920, 1080];
        assert_eq!(
            fit_present(SCALE_STRETCH, None, c, c, c, (0, 0), (960, 540)),
            Some(Fit {
                canvas: c,
                image: c
            })
        );
        // 1:1 (SCALE_NONE, older producers) and the same size: no scaling
        assert_eq!(
            fit_present(SCALE_NONE, None, c, c, c, (0, 0), (960, 540)),
            None
        );
        assert_eq!(
            fit_present(SCALE_STRETCH, None, c, c, c, (0, 0), (1920, 1080)),
            None
        );
        // not at the client's origin (a child window's Present): 1:1
        assert_eq!(
            fit_present(SCALE_STRETCH, None, c, c, c, (8, 8), (960, 540)),
            None
        );
        // aspect: 4:3 into 16:9, pillarbox inside the client
        assert_eq!(
            fit_present(SCALE_ASPECT, None, c, c, c, (0, 0), (640, 480)),
            Some(Fit {
                canvas: c,
                image: [240, 0, 1680, 1080]
            })
        );
        // aspect: wider than the client, letterbox, rounded
        let k = [0, 0, 1000, 1000];
        assert_eq!(
            fit_present(SCALE_ASPECT, None, k, k, k, (0, 0), (3, 1)),
            Some(Fit {
                canvas: [0, 0, 1000, 1000],
                image: [0, 333, 1000, 666]
            })
        );
        // a decorated window (borders, title bar): the canvas stays the client
        let win = [100, 100, 1124, 900];
        let cl = [108, 140, 1116, 892];
        let vis = [0, 0, 1920, 1080];
        let f = fit_present(SCALE_ASPECT, None, cl, win, vis, (108, 140), (640, 480)).unwrap();
        assert_eq!(f.canvas, cl);
        // emulated 1280x720 mode on a 1920x1200 screen: the fullscreen window's raw rect is the
        // 16:9 band y 60..1140, its surface (visible) the whole screen: the bars widen the canvas
        let virt = [0, 0, 1280, 720];
        let band = [0, 60, 1920, 1140];
        let screen = [0, 0, 1920, 1200];
        assert_eq!(
            fit_present(
                SCALE_STRETCH,
                Some(virt),
                band,
                band,
                screen,
                (0, 0),
                (1280, 720)
            ),
            Some(Fit {
                canvas: screen,
                image: band
            })
        );
        // ... the same with flags 0: scaled, and the bars cleared too
        assert_eq!(
            fit_present(
                SCALE_NONE,
                Some(virt),
                band,
                band,
                screen,
                (0, 0),
                (1280, 720)
            ),
            Some(Fit {
                canvas: screen,
                image: band
            })
        );
        // ... a 640x360 swap chain stretched in that mode
        assert_eq!(
            fit_present(
                SCALE_STRETCH,
                Some(virt),
                band,
                band,
                screen,
                (0, 0),
                (640, 360)
            ),
            Some(Fit {
                canvas: screen,
                image: band
            })
        );
        // hostile header values: no panic, no scaling
        let big = [i32::MIN, i32::MIN, i32::MAX, i32::MAX];
        for (v, cl) in [
            (None, big),
            (Some(big), c),
            (Some([0, 0, 0, 0]), c),
            (None, [5, 5, 5, 5]),
        ] {
            assert_eq!(
                fit_present(SCALE_STRETCH, v, cl, big, big, (0, 0), (16, 16)),
                None,
                "{v:?} {cl:?}"
            );
        }
        assert_eq!(
            fit_present(SCALE_ASPECT, None, c, c, c, (0, 0), (0, 16)),
            None
        );
        assert_eq!(
            fit_present(SCALE_ASPECT, None, c, c, c, (0, 0), (u32::MAX, 1)),
            None
        );
        // a 1-pixel-high result still has one row
        assert_eq!(
            fit_present(SCALE_ASPECT, None, c, c, c, (0, 0), (16384, 1)).map(|f| f.image),
            Some([0, 539, 1920, 540])
        );
    }

    #[test]
    fn scale_place_maps_virtual_to_screen_pixels() {
        // 640x480 mode on a 1920x1080 screen: a fullscreen client covers 240..1680
        let virt = [0, 0, 640, 480];
        let raw = [240, 0, 1680, 1080];
        assert_eq!(
            super::scale_place(virt, raw, 0, 0, 640, 480),
            Some((240, 0, 1440, 1080))
        );
        // a child at (320, 240) of 64x48
        assert_eq!(
            super::scale_place(virt, raw, 320, 240, 64, 48),
            Some((960, 540, 144, 108))
        );
        // VLC 2.2.8 (not dpi aware) at 192 dpi: its 320x240 video window is 82, 19 from the
        // client area's corner, everything in the program's own units
        let (virt, raw) = ([555, 331, 1040, 643], [1110, 662, 2080, 1286]);
        assert_eq!(
            super::scale_place(virt, raw, 555 + 82, 331 + 19, 320, 240),
            Some((1110 + 164, 662 + 38, 640, 480))
        );
        let raw = [240, 0, 1680, 1080];
        // same size: no scaling
        assert_eq!(super::scale_place(raw, raw, 240, 0, 1440, 1080), None);
        // empty rects
        assert_eq!(super::scale_place([0, 0, 0, 0], raw, 0, 0, 1, 1), None);
        // CPU scaling: a 2x2 image doubled keeps its corners and blends the middle
        let src = [
            0u8, 0, 0, 255, 200, 0, 0, 255, // row 0: black, blue 200
            0, 0, 200, 255, 0, 200, 0, 255, // row 1: red 200, green 200
        ];
        let d = super::scale_bgra(&src, 2, 2, false, 4, 4);
        assert_eq!(&d[0..4], &[0, 0, 0, 255]);
        assert_eq!(&d[(3 * 4 + 3) * 4..][..4], &[0, 200, 0, 255]);
        let flipped = super::scale_bgra(&src, 2, 2, true, 2, 2);
        assert_eq!(
            &flipped[0..4],
            &[0, 0, 200, 255],
            "bottom-up rows read from the end"
        );
        // extreme header values (another process's frame): no overflow, no scaling
        let big = [i32::MIN, i32::MIN, i32::MAX, i32::MAX];
        assert_eq!(
            super::scale_place([0, 0, 1, 1], big, i32::MAX, i32::MIN, u32::MAX, u32::MAX),
            None
        );
        assert_eq!(
            super::scale_place(big, [0, 0, 1, 1], i32::MIN, i32::MAX, u32::MAX, 1),
            None
        );
    }
}

/// # Safety
/// `width` and `height` point to writable u32.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_screen_size(width: *mut u32, height: *mut u32) {
    let (w, h) = screen_size();
    // SAFETY: per the contract.
    unsafe {
        *width = w;
        *height = h;
    }
}

/// New frame for a window surface; null when frames are not exported.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_frame_create(hwnd: u64, width: u32, height: u32) -> *mut c_void {
    let Some(f) = frames_dir().and_then(|d| Frame::create(&d, hwnd, width, height)) else {
        return std::ptr::null_mut();
    };
    let frame: Shared = Arc::new(Mutex::new(f));
    if let Ok(mut r) = registry().lock() {
        r.insert(hwnd, frame.clone());
    }
    winmeta::framed(hwnd);
    Box::into_raw(Box::new(Handle { hwnd, frame })).cast()
}

fn with_frame(handle: *mut c_void, f: impl FnOnce(&mut Frame)) {
    if handle.is_null() {
        return;
    }
    // SAFETY: non-null handles come from `vmm_frame_create` and live until destroy.
    let h = unsafe { &*handle.cast::<Handle>() };
    if let Ok(mut fr) = h.frame.lock() {
        f(&mut fr);
    }
}

/// Copy a flushed dirty rect (surface coordinates) from 32-bit top-down `bits`. Null
/// `bits`: the surface draws straight into the frame's pages (see `vmm_frame_fd`), so only
/// the dirty rect and sequence number are published.
///
/// # Safety
/// `frame` comes from `vmm_frame_create`; `bits` is null or points to `src_h` rows of
/// `src_stride` bytes, valid for the duration of the call (Wine holds the surface lock).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_frame_flush(
    frame: *mut c_void,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    bits: *const u8,
    src_stride: i32,
    src_w: u32,
    src_h: u32,
) {
    if bits.is_null() {
        with_frame(frame, |f| f.damage([left, top, right, bottom]));
        return;
    }
    if src_stride <= 0 {
        return;
    }
    // SAFETY: per the contract above.
    let src = unsafe { std::slice::from_raw_parts(bits, src_stride as usize * src_h as usize) };
    with_frame(frame, |f| {
        f.flush(
            [left, top, right, bottom],
            src,
            src_stride as usize,
            src_w,
            src_h,
        )
    });
}

/// A new descriptor for the frame file (caller closes it) and, in `pixel_offset`, where
/// the pixels start in it: the window surface maps these pages as its own bits, so drawing
/// by other processes into the frame (`dc.rs`) is part of the surface, not overwritten by
/// the owner's next flush. -1 when there is no frame.
///
/// # Safety
/// `frame` comes from `vmm_frame_create` (or is null); `pixel_offset` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_frame_fd(frame: *mut c_void, pixel_offset: *mut u32) -> i32 {
    let mut fd = -1;
    with_frame(frame, |f| {
        // SAFETY: duplicating a descriptor we own.
        fd = unsafe { libc::dup(f.file.as_raw_fd()) };
    });
    if fd >= 0 && !pixel_offset.is_null() {
        // SAFETY: per the contract.
        unsafe { *pixel_offset = HEADER as u32 };
    }
    fd
}

/// Record the window's window/client/visible rects (screen coordinates, left top right bottom).
///
/// # Safety
/// `frame` comes from `vmm_frame_create` (or is null); `rects` points to 12 i32.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_frame_set_rects(frame: *mut c_void, rects: *const i32) {
    if rects.is_null() {
        return;
    }
    // SAFETY: per the contract.
    let r = unsafe { std::slice::from_raw_parts(rects, 12) };
    let q = |i: usize| [r[i], r[i + 1], r[i + 2], r[i + 3]];
    with_frame(frame, |f| f.set_rects(q(0), q(4), q(8)));
    if placecache::on() {
        placecache::CACHE.changed();
    }
}

/// Direct3D presents: the client rect of top-level window `hwnd` in its app's (virtual)
/// coordinates (left, top, right, bottom), so presents into its frame can be scaled while
/// win32u emulates a smaller display mode ([`scale_place`]).
///
/// # Safety
/// `rect` points to 4 i32 (or is null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_frame_set_virtual_client(hwnd: u64, rect: *const i32) {
    if rect.is_null() {
        return;
    }
    // SAFETY: per the contract.
    let r = unsafe { std::slice::from_raw_parts(rect, 4) };
    let r = [r[0], r[1], r[2], r[3]];
    let own = registry().lock().ok().and_then(|m| m.get(&hwnd).cloned());
    if let Some(fr) = own
        && let Ok(mut fr) = fr.lock()
    {
        fr.set_virtual_client(r);
    }
}

/// The window `hwnd` of this process is being destroyed: its frame (which may outlive it
/// while another holder still maps it) reads as hidden from now on.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_window_destroyed(hwnd: u64) {
    let own = registry().lock().ok().and_then(|r| r.get(&hwnd).cloned());
    if let Some(fr) = own
        && let Ok(mut fr) = fr.lock()
    {
        fr.set_shown(false);
    }
    // its visible region goes with it (a later window may get the same handle)
    set_clip(hwnd, None);
    // performance mode interp's D3D frame feed of the window
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    gpu::d3d_frames_destroyed(hwnd);
    winmeta::destroyed(hwnd);
    if placecache::on() {
        placecache::CACHE.destroyed(hwnd);
    }
}

// ---------------- window metadata for an on-screen presenter (winmeta.rs) ----------------

/// The title of top-level window `hwnd` changed (`len` UTF-16 units at `text`, not
/// terminated; null: empty).
///
/// # Safety
/// `text` is null or points to `len` readable u16.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_win_text(hwnd: u64, text: *const u16, len: u32) {
    let units: &[u16] = if text.is_null() {
        &[]
    } else {
        // SAFETY: per the contract (bounded: the stored title is cut to TITLE_MAX bytes anyway).
        unsafe { std::slice::from_raw_parts(text, (len as usize).min(winmeta::TITLE_MAX)) }
    };
    let mut t = String::from_utf16_lossy(units);
    if t.len() > winmeta::TITLE_MAX {
        let mut end = winmeta::TITLE_MAX;
        while !t.is_char_boundary(end) {
            end -= 1;
        }
        t.truncate(end);
    }
    winmeta::update(hwnd, |m| {
        let changed = m.title != t;
        m.title = t;
        changed
    });
}

/// Styles, owner and minimized/maximized state (`winmeta::STATE_*`) of top-level window `hwnd`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_win_style(hwnd: u64, style: u32, exstyle: u32, owner: u64, state: u32) {
    // every WindowPosChanged and SetWindowStyle of a top-level window lands here: placements
    // cached for presents are stale (VMMATE_PLACE_CACHE)
    if placecache::on() {
        placecache::CACHE.changed();
    }
    let owner = owner as u32;
    winmeta::update(hwnd, |m| {
        let changed = (m.style, m.exstyle, m.owner, m.state) != (style, exstyle, owner, state);
        (m.style, m.exstyle, m.owner, m.state) = (style, exstyle, owner, state);
        changed
    });
}

/// Top-level window `hwnd` became the foreground window.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_win_activated(hwnd: u64) {
    let now = winmeta::now_ns();
    winmeta::update(hwnd, |m| {
        m.activated = now;
        true
    });
}

/// The big icon of top-level window `hwnd`: `w` x `h` BGRA, straight alpha, top-down (null:
/// none).
///
/// # Safety
/// `bgra` is null or points to `w * h * 4` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_win_icon(hwnd: u64, bgra: *const u8, w: u32, h: u32) {
    let icon = if bgra.is_null() || w == 0 || h == 0 || w > 1024 || h > 1024 {
        None
    } else {
        // SAFETY: per the contract.
        let px = unsafe { std::slice::from_raw_parts(bgra, w as usize * h as usize * 4) };
        winmeta::fit_icon(px, w, h)
    };
    winmeta::update(hwnd, |m| {
        if m.icon == icon {
            return false;
        }
        m.icon = icon;
        m.icon_serial = m.icon_serial.wrapping_add(1);
        true
    });
}

/// Whether the environment is shown by an on-screen presenter as its desktop
/// (`VMMATE_PRESENTED=1`, set by the controller): windows with a caption then get a Mac title
/// bar instead of Wine's (the glue's `GetWindowStyleMasks`), and icons are reported.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_presented() -> i32 {
    static ON: OnceLock<bool> = OnceLock::new();
    i32::from(*ON.get_or_init(|| std::env::var_os("VMMATE_PRESENTED").is_some_and(|v| v == "1")))
}

/// The display's DPI (`VMMATE_SCREEN_DPI`, 96..=480; 0: not set, the system DPI). 192 on a
/// Retina screen shown at its pixel size: per-monitor aware apps draw at 2x, Wine scales
/// DPI-unaware windows.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_screen_dpi() -> u32 {
    parse_screen_dpi(vmmate_brand::var("VMMATE_SCREEN_DPI").ok().as_deref())
}

fn parse_screen_dpi(v: Option<&str>) -> u32 {
    v.and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|d| (96..=480).contains(d))
        .unwrap_or(0)
}

/// The work area (`VMMATE_SCREEN_WORK=<left>,<top>,<right>,<bottom>`, screen pixels: the
/// screen less the Mac's menu bar and Dock) into `rect` (4 x i32); 0 when not set or not
/// inside the screen.
///
/// # Safety
/// `rect` points to 4 writable i32.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_screen_work(rect: *mut i32) -> i32 {
    let (w, h) = screen_size();
    let Some(r) = parse_work(
        vmmate_brand::var("VMMATE_SCREEN_WORK").ok().as_deref(),
        w,
        h,
    ) else {
        return 0;
    };
    if rect.is_null() {
        return 0;
    }
    // SAFETY: per the contract.
    unsafe { std::ptr::copy_nonoverlapping(r.as_ptr(), rect, 4) };
    1
}

fn parse_work(v: Option<&str>, w: u32, h: u32) -> Option<[i32; 4]> {
    let p: Vec<i32> = v?
        .split(',')
        .map(|s| s.trim().parse().ok())
        .collect::<Option<_>>()?;
    let r: [i32; 4] = p.try_into().ok()?;
    let ok = r[0] >= 0
        && r[1] >= 0
        && r[2] <= w as i32
        && r[3] <= h as i32
        && r[2] - r[0] >= 320
        && r[3] - r[1] >= 240;
    ok.then_some(r)
}

#[cfg(test)]
mod presented_tests {
    use super::*;

    #[test]
    fn dpi_and_work_area() {
        assert_eq!(parse_screen_dpi(None), 0);
        assert_eq!(parse_screen_dpi(Some("192")), 192);
        assert_eq!(parse_screen_dpi(Some("12")), 0);
        assert_eq!(parse_screen_dpi(Some("x")), 0);
        assert_eq!(
            parse_work(Some("0,74,3024,1890"), 3024, 1964),
            Some([0, 74, 3024, 1890])
        );
        assert_eq!(parse_work(Some("0,74,4000,1890"), 3024, 1964), None);
        assert_eq!(parse_work(Some("0,74,3024"), 3024, 1964), None);
        assert_eq!(parse_work(Some("0,0,10,10"), 3024, 1964), None);
        assert_eq!(parse_work(None, 3024, 1964), None);
    }
}

/// Record whether the window is shown (nonzero) or hidden.
///
/// # Safety
/// `frame` comes from `vmm_frame_create` (or is null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_frame_set_shown(frame: *mut c_void, shown: i32) {
    with_frame(frame, |f| f.set_shown(shown != 0));
}

/// Destroy a frame (unmaps and removes its file once no present is using it).
///
/// # Safety
/// `frame` comes from `vmm_frame_create` and is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_frame_destroy(frame: *mut c_void) {
    if frame.is_null() {
        return;
    }
    // SAFETY: per the contract.
    let h = unsafe { Box::from_raw(frame.cast::<Handle>()) };
    let mut gone = false;
    if let Ok(mut r) = registry().lock()
        && r.get(&h.hwnd).is_some_and(|f| Arc::ptr_eq(f, &h.frame))
    {
        r.remove(&h.hwnd);
        gone = true;
    }
    // its in-process layer goes too (PR1), outside the registry's lock
    #[cfg(all(feature = "gpu", target_os = "macos"))]
    if gone {
        gpu::inproc_forget(h.hwnd);
    }
    let _ = gone;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PR1: the layer offer round-trips through the header, is listed for the presenter, and
    /// leaves the other flag bits alone.
    #[test]
    fn layer_offers_reach_the_listing_and_keep_other_flags() {
        let d = std::env::temp_dir().join(format!("vmm-frames-offer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut f = Frame::create(&d, 0x0ffe, 8, 8).unwrap();
        f.mapping.or_u32(96, FLAG_GPU | FLAG_VIRTUAL_CLIENT);
        assert_eq!(f.layer_offer(), None);
        assert!(f.set_layer_offer(Some(0x1234)));
        assert!(!f.set_layer_offer(Some(0x1234)), "unchanged");
        assert_eq!(f.layer_offer(), Some(0x1234));
        assert_eq!(info(&d, 0x0ffe).unwrap().offer, Some(0x1234));
        assert!(f.set_layer_offer(Some(0x99)));
        assert_eq!(info(&d, 0x0ffe).unwrap().offer, Some(0x99));
        assert!(f.set_layer_offer(None));
        assert_eq!(info(&d, 0x0ffe).unwrap().offer, None);
        assert_eq!(f.read_u32(96), FLAG_GPU | FLAG_VIRTUAL_CLIENT);
        assert_eq!(f.read_u32(124), 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-frames-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A FIFO, a link or a truncated file in the guest's frames directory never blocks, is never
    /// followed and never faults the reader.
    #[test]
    fn hostile_frame_files_are_refused() {
        let d = std::env::temp_dir().join(format!("vmm-frames-hostile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let fifo = std::ffi::CString::new(d.join("1.frame").to_str().unwrap()).unwrap();
        // SAFETY: valid path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        assert!(read(&d, 1).is_err());
        assert!(frame_seq(&d, 1).is_none());
        let outside = d.join("outside");
        std::fs::write(&outside, vec![0u8; 4096]).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("2.frame")).unwrap();
        assert!(read(&d, 2).is_err());
        assert!(list(&d).is_empty());
        // a header claiming more rows than the file holds: an error, not a fault
        let mut h = vec![0u8; HEADER];
        h[..4].copy_from_slice(MAGIC);
        h[4..8].copy_from_slice(&VERSION.to_le_bytes());
        h[8..12].copy_from_slice(&64u32.to_le_bytes());
        h[12..16].copy_from_slice(&64u32.to_le_bytes());
        h[16..20].copy_from_slice(&256u32.to_le_bytes());
        h[20..24].copy_from_slice(&FORMAT_BGRX.to_le_bytes());
        std::fs::write(d.join("3.frame"), &h).unwrap();
        assert!(read(&d, 3).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An owned popup gets private memory until another process writes one of this
    /// process's frames; that write is recorded in the frame's header (flags bit 1) and
    /// makes later popups share their frame's pages (sticky).
    #[test]
    fn a_foreign_write_makes_popup_surfaces_shared() {
        let d = dir();
        let hwnd = 0x7e57_0142;
        let own = Frame::create(&d, hwnd, 8, 8).unwrap();
        registry()
            .lock()
            .unwrap()
            .insert(hwnd, Arc::new(Mutex::new(own)));
        assert_eq!(vmm_frames_shared_popups(), 0, "no foreign writer yet");
        // what another process's drawing does: it maps the file by path and writes
        with_foreign_frame(&d, hwnd, |f| f.flush([0, 0, 1, 1], &[0u8; 4], 4, 1, 1));
        assert_eq!(vmm_frames_shared_popups(), 1);
        registry().lock().unwrap().remove(&hwnd);
        assert_eq!(vmm_frames_shared_popups(), 1, "sticky for the process");
    }

    #[test]
    fn flush_then_read_round_trips_the_dirty_rect_only() {
        let d = dir();
        let mut f = Frame::create(&d, 0x10, 4, 3).unwrap();
        // 4x3 BGRX source, every pixel blue-ish (B=200,G=10,R=20)
        let src: Vec<u8> = std::iter::repeat_n([200u8, 10, 20, 0], 12)
            .flatten()
            .collect();
        f.flush([1, 1, 3, 2], &src, 16, 4, 3);
        let s = read(&d, 0x10).unwrap();
        assert_eq!((s.width, s.height, s.seq), (4, 3, 1));
        let px = |x: usize, y: usize| &s.rgb[(y * 4 + x) * 3..(y * 4 + x) * 3 + 3];
        assert_eq!(px(1, 1), &[20, 10, 200]); // copied, BGR -> RGB
        assert_eq!(px(2, 1), &[20, 10, 200]);
        assert_eq!(px(0, 0), &[0, 0, 0]); // outside the dirty rect: untouched
        assert_eq!(px(3, 2), &[0, 0, 0]);
        f.set_rects([100, 50, 104, 53], [101, 51, 103, 53], [100, 50, 104, 53]);
        let s = read(&d, 0x10).unwrap();
        let (c, cw, ch) = s.crop(s.client);
        assert_eq!((cw, ch), (2, 2));
        assert_eq!(&c[..3], &[20, 10, 200]); // client (1,1) of the surface
        f.blit(102, 51, 1, 1, &[1, 2, 3, 0], false); // screen (102,51) = surface (2,1)
        let s = read(&d, 0x10).unwrap();
        assert_eq!(&s.rgb[(4 + 2) * 3..(4 + 2) * 3 + 3], &[3, 2, 1]);
        assert!(s.gpu, "a blit marks the frame as GPU-presented");
        drop(f);
        assert!(read(&d, 0x10).is_err(), "file removed with the frame");
    }

    /// A present of a window that a child window partly covers (Chromium's browser
    /// window under its web view, Steam's store page) leaves the child's pixels alone.
    #[test]
    fn a_covered_windows_present_skips_the_covering_childs_pixels() {
        let d = dir().join("clip");
        std::fs::create_dir_all(&d).unwrap();
        let mut f = Frame::create(&d, 0x30104, 8, 6).unwrap();
        f.set_rects([100, 50, 108, 56], [100, 50, 108, 56], [100, 50, 108, 56]);
        // the child (web view) presented at screen (102, 52), 4x2: colour A
        let a: Vec<u8> = std::iter::repeat_n([10u8, 20, 30, 0], 8)
            .flatten()
            .collect();
        f.blit(102, 52, 4, 2, &a, false);
        // the parent's full present (colour B) with its visible region: the client minus the child
        let b: Vec<u8> = std::iter::repeat_n([200u8, 100, 50, 0], 48)
            .flatten()
            .collect();
        let vis = [
            [100, 50, 108, 52],
            [100, 52, 102, 54],
            [106, 52, 108, 54],
            [100, 54, 108, 56],
        ];
        f.blit_clipped(100, 50, 8, 6, &b, false, &vis);
        let s = read(&d, 0x30104).unwrap();
        let px = |x: usize, y: usize| s.rgb[(y * 8 + x) * 3..(y * 8 + x) * 3 + 3].to_vec();
        assert_eq!(px(3, 2), vec![30, 20, 10], "the child's pixels stay");
        assert_eq!(px(5, 3), vec![30, 20, 10]);
        assert_eq!(
            px(0, 0),
            vec![50, 100, 200],
            "the parent's visible parts are drawn"
        );
        assert_eq!(px(1, 3), vec![50, 100, 200]);
        assert_eq!(px(7, 5), vec![50, 100, 200]);
        // without clips, a full present covers everything (the old behaviour)
        f.blit_clipped(100, 50, 8, 6, &b, false, &[]);
        let s = read(&d, 0x30104).unwrap();
        assert_eq!(s.rgb[(2 * 8 + 3) * 3..(2 * 8 + 3) * 3 + 3], [50, 100, 200]);
    }

    #[test]
    fn clip_records_are_bounded_and_forgotten_on_a_negative_count() {
        let h = 0xc11b;
        let r = [1, 2, 3, 4, 5, 6, 5, 9]; // the second rectangle is empty: dropped
        // SAFETY: 2 rectangles of 4 values.
        unsafe { vmm_frame_set_clip(h, r.as_ptr(), 2) };
        assert_eq!(clip_of(h).as_deref(), Some(&[[1, 2, 3, 4]][..]));
        // SAFETY: count 0 reads nothing.
        unsafe { vmm_frame_set_clip(h, std::ptr::null(), 0) };
        assert_eq!(clip_of(h).as_deref(), Some(&[][..]), "entirely covered");
        // SAFETY: a negative count reads nothing.
        unsafe { vmm_frame_set_clip(h, r.as_ptr(), -1) };
        assert!(clip_of(h).is_none(), "presented whole");
        let big = vec![0i32; (MAX_CLIP_RECTS + 1) * 4];
        // SAFETY: MAX_CLIP_RECTS + 1 rectangles.
        unsafe { vmm_frame_set_clip(h, big.as_ptr(), (MAX_CLIP_RECTS + 1) as i32) };
        assert!(clip_of(h).is_none(), "too many rectangles: presented whole");
        // SAFETY: null with a positive count is refused, nothing read.
        unsafe { vmm_frame_set_clip(h, std::ptr::null(), 3) };
        assert!(clip_of(h).is_none());
        // SAFETY: 2 rectangles of 4 values.
        unsafe { vmm_frame_set_clip(h, r.as_ptr(), 2) };
        assert!(clip_of(h).is_some());
        vmm_window_destroyed(h);
        assert!(
            clip_of(h).is_none(),
            "a destroyed window's region is forgotten"
        );
    }

    #[test]
    fn list_reads_every_frame_header() {
        let d = dir().join("list");
        std::fs::create_dir_all(&d).unwrap();
        let mut a = Frame::create(&d, 0x10020, 8, 4).unwrap();
        a.set_rects([0, 0, 8, 4], [0, 0, 8, 4], [0, 0, 8, 4]);
        let mut b = Frame::create(&d, 0x1006e, 4, 2).unwrap();
        b.set_rects([10, 20, 14, 22], [11, 21, 13, 22], [10, 20, 14, 22]);
        std::fs::write(d.join("junk.frame"), b"not a frame").unwrap();
        std::fs::write(d.join("1234.frame"), b"VMMF short").unwrap();
        let mut got = list(&d);
        got.sort_by_key(|f| f.hwnd);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!((got[0].hwnd, got[0].window), (0x10020, [0, 0, 8, 4]));
        assert_eq!(
            (got[1].hwnd, got[1].width, got[1].window, got[1].visible),
            (0x1006e, 4, [10, 20, 14, 22], [10, 20, 14, 22])
        );
        drop((a, b));
        assert!(list(&d).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rects_are_clamped_and_bad_sizes_refused() {
        let d = dir();
        let mut f = Frame::create(&d, 0x20, 2, 2).unwrap();
        let src = vec![255u8; 2 * 2 * 4];
        f.flush([-5, -5, 50, 50], &src, 8, 2, 2);
        assert_eq!(read(&d, 0x20).unwrap().rgb, vec![255u8; 12]);
        assert!(Frame::create(&d, 0x21, 0, 10).is_none());
        assert!(Frame::create(&d, 0x22, 20000, 10).is_none());
    }
}
