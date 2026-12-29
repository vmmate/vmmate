//! The Direct3D 9 device core: D3D9 state and resources -> [`Recorder`] calls. Platform
//! independent (no COM, no Windows types), so host tests drive it against the real
//! Metal executor; `d3d9/com.rs` only translates COM calls into these.
//!
//! - Resources: [`Image`] (textures, cube/volume textures, render targets, depth
//!   surfaces, offscreen surfaces), [`Buffer9`] (vertex/index buffers), [`Shader9`],
//!   [`Decl9`]. Each keeps the D3D9 layout of its contents on the CPU where D3D9 lets the
//!   app read or lock them; executor objects are created through the recorder.
//! - Executor ids of released objects go to the [`Graveyard`] and are destroyed by the
//!   next device call that holds the recorder (a COM release may happen while the
//!   recorder is locked: never lock it from `Drop`).
//! - State: raw D3D9 values (render/stage/sampler states, constants, transforms,
//!   lights, material, viewport, scissor, streams, bindings). At draw time the dirty parts
//!   become recorder state: cached blend/raster/depth/sampler objects (keyed by the D3D9
//!   values that feed them), shader variants (translated SM1-3 or generated fixed
//!   function), input layouts, inline constants (`SetConstantBytes`, see abi.rs layout).

use crate::fasthash::FastMap as HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use vmmate_d3d9::abi::{
    self, Fog, PackedInputs, PsVariant, SamplerDim, Semantic, ShaderInfo, VsVariant,
};
use vmmate_d3d9::cpustore::{CpuBytes, CpuStore};
use vmmate_d3d9::format::{self, Format, Palette, d3dfmt};
use vmmate_d3d9::fvf::{self, VertexElement};
use vmmate_d3d9::resource;
use vmmate_d3d9::rs::{self, RenderStates, SamplerStates, StageStates, d3drs, d3dsamp, d3dtss};
use vmmate_d3d9::{ff, sm};
use vmmate_gpucmd::cmd::{
    Box3, BufferDesc, InputElement, Rect, ShaderStage, Texture2DDesc, Texture3DDesc, VertexBuffer,
    ViewDesc, ViewKind, Viewport,
};

use crate::recorder::{Mapping, Recorder, Region, Target, Upload, Volume};

/// D3D11_CPU_ACCESS_WRITE: what a D3DUSAGE_DYNAMIC texture tells the executor (it is rewritten by
/// the CPU, so it is created without GPU-optimised contents).
const CPU_ACCESS_WRITE: u32 = 0x10000;

/// HRESULTs the core returns.
pub const D3DERR_INVALIDCALL: i32 = 0x8876_086c_u32 as i32;
pub const D3DERR_NOTAVAILABLE: i32 = 0x8876_086a_u32 as i32;
pub const D3DERR_OUTOFVIDEOMEMORY: i32 = 0x8876_017c_u32 as i32;
pub const D3DERR_WASSTILLDRAWING: i32 = 0x8876_021c_u32 as i32;
pub const E_OUTOFMEMORY: i32 = 0x8007_000e_u32 as i32;
pub type Hr<T> = Result<T, i32>;

/// D3DPOOL values and D3DUSAGE bits (vmmate-d3d9's resource rules).
pub use vmmate_d3d9::resource::{pool, usage};

/// D3DLOCK bits.
pub mod lock {
    pub const READONLY: u32 = 0x10;
    pub const DISCARD: u32 = 0x2000;
    pub const NOOVERWRITE: u32 = 0x1000;
    pub const NO_DIRTY_UPDATE: u32 = 0x8000;
    pub const DONOTWAIT: u32 = 0x4000;
}

/// D3DCLEAR bits.
pub mod clear {
    pub const TARGET: u32 = 1;
    pub const ZBUFFER: u32 = 2;
    pub const STENCIL: u32 = 4;
}

// ------------------------------------------------------------------ diagnostics

/// Where the core's diagnostics go (the COM layer points it at vmmate-d3d's log file;
/// stderr by default).
pub static LOG: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();

/// `VMMATE_D3D9_TRACE` is set: new shader variants and fixed-function keys are logged.
pub fn tracing() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("VMMATE_D3D9_TRACE").is_some())
}

/// `VMMATE_D3D9_CAPS=1`: d3d9-tables.md section P's caps (CP-4; docs/designs/d3d9-caps.md):
/// every D3DDECLTYPE (UDEC3/DEC3N unpacked in the vertex shader), fixed-function vertex
/// blending with 4 matrices, ATI1N/ATI2N as BC4/BC5. Off: the caps, refusals and shaders
/// of before. Tests set it per thread with `CAPS_TEST`.
pub fn caps9() -> bool {
    #[cfg(test)]
    if let Some(on) = CAPS_TEST.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D9_CAPS"))
}

/// `VMMATE_D3D9_COMPAT=1` (block D9a, default off; docs/designs/d3d9-compat.md): the gaps
/// Half-Life 2 / Source 1 probes for: vertex texture fetch (CheckDeviceFormat
/// D3DUSAGE_QUERY_VERTEXTEXTURE, VertexTextureFilterCaps, vertex-stage textures bound at
/// draws), X8L8V8U8 textures, and D3D9Ex system-memory resources on the app's memory
/// (pSharedHandle). Off: the answers and behaviour of before.
pub fn compat9() -> bool {
    #[cfg(test)]
    if let Some(on) = COMPAT_TEST.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D9_COMPAT"))
}

/// `VMMATE_D3D9_DRAW_MEMO` (D9N W0d, default on, `=0` off; docs/designs/d3d9-wow64-native.md §6c): a
/// draw reuses the last draw's shader variants, input layout and per-slot samplers while what selects
/// them did not change, instead of looking them up again, and takes no graveyard lock when nothing was
/// buried. Off: every draw looks them up, as before.
pub fn draw_memo() -> bool {
    #[cfg(test)]
    if let Some(on) = DRAW_MEMO_TEST.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D9_DRAW_MEMO"))
}

/// `VMMATE_D3D9_DRAW_REPLAY` (with [`draw_memo`]; default on, `=0` off): a draw whose shaders,
/// declaration, streams, textures and sampler states are those of the last draw binds that draw's
/// setup again (shader ids, input layout, vertex buffers, views, samplers) instead of making it, with
/// only the constants that changed uploaded. Off (or the memo off): every draw makes its setup.
pub fn draw_replay() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    draw_memo() && *ON.get_or_init(|| crate::allon::on("VMMATE_D3D9_DRAW_REPLAY"))
}

#[cfg(test)]
thread_local! {
    /// [`draw_memo`] for this test thread; None: the environment's.
    pub(crate) static DRAW_MEMO_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// [`compat9`] for this test thread; None: the environment's.
    pub(crate) static COMPAT_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// [`caps9`] for this test thread; None: the environment's.
    pub(crate) static CAPS_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Whether the attached executor applies view swizzles (protocol 1.11); true until an attach
/// reports an older one.
static VIEW_SWIZZLE: AtomicBool = AtomicBool::new(true);

pub fn set_view_swizzle(on: bool) {
    VIEW_SWIZZLE.store(on, Ordering::Relaxed);
}

/// Whether the attached executor creates the packed 16-bit formats and applies view swizzles
/// (protocol 1.37); false until an attach confirms it.
static NATIVE_FORMATS: AtomicBool = AtomicBool::new(false);

pub fn set_native_formats(on: bool) {
    NATIVE_FORMATS.store(on, Ordering::Relaxed);
}

/// D3D9's 8- and 16-bit formats (L8, A8, A8L8, R5G6B5, X1R5G5B5, A1R5G5B5, A4R4G4B4,
/// X4R4G4B4) stored in executor formats of their own size and uploaded as they are, instead
/// of expanded to 32 bits per texel on every upload. `VMMATE_D3D9_NATIVE_FMT=0`
/// expands them as before; an executor below protocol 1.37 does too.
pub fn native_formats() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    NATIVE_FORMATS.load(Ordering::Relaxed)
        && *ON.get_or_init(|| crate::allon::on("VMMATE_D3D9_NATIVE_FMT"))
}

/// [`caps9`] for format `d3d`: ATI2N reads D3D9's channel order only through its view
/// swizzle, so on an executor below protocol 1.11 it answers as without the caps.
pub fn format_caps9(d3d: u32) -> bool {
    caps9() && (d3d != d3dfmt::ATI2 || VIEW_SWIZZLE.load(Ordering::Relaxed))
}

/// The optional format rows of format `d3d` on this device: ATI1N/ATI2N with
/// [`format_caps9`] (VMMATE_D3D9_CAPS), the depth textures with [`super::msaa_on`]
/// (VMMATE_D3D9_MSAA), X8L8V8U8 and vertex texture fetch with [`compat9`]
/// (VMMATE_D3D9_COMPAT).
pub fn ext9(d3d: u32) -> format::Ext {
    format::Ext {
        ati: format_caps9(d3d),
        msaa: super::msaa_on(),
        compat: compat9(),
        native: native_formats(),
    }
}

/// Logs `msg` once per distinct message.
pub fn log(msg: &str) {
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    if let Ok(mut seen) = SEEN.lock() {
        if seen.iter().any(|m| m == msg) || seen.len() > 256 {
            return;
        }
        seen.push(msg.to_string());
    }
    match LOG.get() {
        Some(f) => f(msg),
        None => eprintln!("{msg}"),
    }
}

// ------------------------------------------------------------------ graveyard

/// Executor ids of objects whose last COM reference is gone, and in-place buffer memory
/// queued GPU work may still read; the last field is set when something was buried since the last
/// drain ([`draw_memo`]: a drain with nothing buried takes no lock).
#[derive(Default)]
pub struct Graveyard(
    Mutex<Vec<u32>>,
    Mutex<Vec<Mapping>>,
    NowaitFrame,
    AtomicBool,
);

/// `VMMATE_D3D9_LOCK_NOWAIT`: the device's Present count and the bytes renamed since its last
/// Present (shared by its buffers through the graveyard they already hold).
#[derive(Default)]
pub struct NowaitFrame {
    frame: AtomicU64,
    bytes: AtomicU64,
}

/// `VMMATE_D3D9_LOCK_NOWAIT` bounds and process-wide accounting of rename copies.
pub mod nowait {
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Bytes a device's plain Locks may copy between two Presents; more waits instead.
    pub const FRAME_CAP: u64 = 8 << 20;
    /// Memory in regions allocated for renames, process-wide (32-bit processes have little
    /// address space); over it a rename only reuses free regions.
    pub const MEM_BUDGET: u64 = if cfg!(target_pointer_width = "32") {
        64 << 20
    } else {
        256 << 20
    };
    /// Presents after a buffer's last rename before its rename-only regions are freed.
    pub const IDLE_FRAMES: u64 = 120;

    pub(crate) static MEM: AtomicU64 = AtomicU64::new(0);
    pub(crate) static RENAMES: AtomicU64 = AtomicU64::new(0);
    pub(crate) static RENAME_BYTES: AtomicU64 = AtomicU64::new(0);
    pub(crate) static WAITS: AtomicU64 = AtomicU64::new(0);
    pub(crate) static CAPPED: AtomicU64 = AtomicU64::new(0);
    pub(crate) static TRIMMED: AtomicU64 = AtomicU64::new(0);
    pub(crate) static READBACKS_SKIPPED: AtomicU64 = AtomicU64::new(0);

    /// The summary line (logged when a device goes away).
    pub fn line() -> String {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "d3d9 lock-nowait: {} renames ({} KiB copied), {} waits for a last draw ({} with a rename refused: frame cap, budget or no free region), {} idle regions freed, {} KiB in rename regions, {} texture readbacks skipped",
            g(&RENAMES),
            g(&RENAME_BYTES) / 1024,
            g(&WAITS),
            g(&CAPPED),
            g(&TRIMMED),
            g(&MEM) / 1024,
            g(&READBACKS_SKIPPED),
        )
    }
}

impl Graveyard {
    /// A Present of the device (`VMMATE_D3D9_LOCK_NOWAIT`'s frame).
    pub fn frame_end(&self) {
        self.2.frame.fetch_add(1, Ordering::Relaxed);
        self.2.bytes.store(0, Ordering::Relaxed);
    }

    /// The device's Present count.
    pub fn frame(&self) -> u64 {
        self.2.frame.load(Ordering::Relaxed)
    }

    /// Takes `n` bytes of this frame's rename allowance; false (nothing taken) over the cap.
    fn take_frame_bytes(&self, n: u64) -> bool {
        let b = &self.2.bytes;
        let now = b.load(Ordering::Relaxed);
        if now.saturating_add(n) > nowait::FRAME_CAP {
            return false;
        }
        b.store(now + n, Ordering::Relaxed);
        true
    }

    pub fn bury(&self, ids: impl IntoIterator<Item = u32>) {
        if let Ok(mut g) = self.0.lock() {
            g.extend(ids.into_iter().filter(|i| *i != 0));
        }
        self.3.store(true, Ordering::Release);
    }

    /// Memory to free once all work recorded so far has completed.
    pub fn bury_memory(&self, m: impl IntoIterator<Item = Mapping>) {
        if let Ok(mut g) = self.1.lock() {
            g.extend(m);
        }
        self.3.store(true, Ordering::Release);
    }

    /// Destroys every buried id and retires buried memory (caller holds the recorder).
    pub fn drain(&self, rec: &mut Recorder) {
        if draw_memo() && !self.3.swap(false, Ordering::Acquire) {
            return;
        }
        if let Ok(mut g) = self.0.lock()
            && !g.is_empty()
        {
            for id in std::mem::take(&mut *g) {
                rec.destroy(id);
            }
        }
        if let Ok(mut g) = self.1.lock()
            && !g.is_empty()
        {
            for m in std::mem::take(&mut *g) {
                rec.retire_memory(m);
            }
        }
    }
}

// ------------------------------------------------------------------ in-place memory

/// Page-aligned process memory the executor reads directly (protocol 1.4 `BufferMemory`):
/// VirtualAlloc in the COM layer, plain host memory in tests.
pub static DYN_ALLOC: std::sync::OnceLock<fn(usize) -> Option<Mapping>> =
    std::sync::OnceLock::new();

fn dyn_alloc(len: usize) -> Option<Mapping> {
    let len = len.next_multiple_of(DYN_PAGE);
    match DYN_ALLOC.get() {
        Some(f) => f(len),
        None => {
            let layout = std::alloc::Layout::from_size_align(len, DYN_PAGE).ok()?;
            // SAFETY: nonzero size (a page multiple); freed by `free_page_aligned`.
            let p = unsafe { std::alloc::alloc_zeroed(layout) };
            // SAFETY: `len` zeroed bytes at `p`, released with the same layout.
            (!p.is_null()).then(|| unsafe { Mapping::from_raw(p, len, free_page_aligned) })
        }
    }
}

/// Frees host memory from `dyn_alloc`.
unsafe fn free_page_aligned(p: *mut u8, len: usize) {
    if let Ok(layout) = std::alloc::Layout::from_size_align(len, DYN_PAGE) {
        // SAFETY: allocated by `dyn_alloc` with this layout.
        unsafe { std::alloc::dealloc(p, layout) };
    }
}

/// Regions are whole 16 KiB pages (Metal wraps them without a copy).
const DYN_PAGE: usize = 16 << 10;
/// Smallest D3DUSAGE_DYNAMIC buffer kept in place (smaller ones upload at Unlock).
pub const DYN_MIN: u32 = 4 << 10;
/// Regions a dynamic buffer cycles through before a DISCARD waits for the GPU.
const DYN_VERSIONS: usize = 8;
/// Largest region a plain Lock renames with a copy ([`DynMem::rename`]).
const RENAME_MAX: usize = 4 << 20;

/// A dynamic buffer whose contents the app writes in place: D3DLOCK_DISCARD moves to a
/// region no queued GPU work reads (renaming, as a driver does), NOOVERWRITE keeps
/// writing the current one (the app promises not to touch what queued draws read). A
/// region is reusable once the fence recorded when it was left has completed.
/// A wait for the GPU a lock step stopped at (D9N W0c, docs/designs/d3d9-wow64-native.md item
/// 7). The blocking forms ([`Buffer9::lock`], [`DynMem::map`]) run it at once ([`FenceWait::run`])
/// and retry; the native provider submits it ([`FenceWait::submit`]), waits outside its call
/// (the FENCE tail) and retries with the outcome ([`FenceWait::waited`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FenceWait {
    /// The fence to wait for.
    pub value: u64,
    how: WaitHow,
    at: WaitAt,
}

/// Which recorder wait the blocking form runs (and so how it is counted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitHow {
    /// `Recorder::wait_completed`.
    Plain,
    /// `Recorder::wait_completed_for` into `FW_D9LOCK_NS`.
    D9Lock,
    /// `Recorder::wait_dyn_for` into `FW_D9LOCK_NS`.
    Dyn,
}

/// Where a step stopped: what its retry resumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitAt {
    /// Buffer9's plain lock of the region the last draw reads (`VMMATE_D3D9_LOCK_NOWAIT`).
    LastUse,
    /// Buffer9's plain lock of memory recorded work may read.
    Work,
    /// DynMem's DISCARD with every region in flight: the region freed first.
    Region(usize),
}

/// A retry's input: the wait the step asked for, and whether it timed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Waited {
    pub wait: FenceWait,
    pub timed_out: bool,
}

impl FenceWait {
    /// Today's wait, blocking: true when the fence completed in time.
    pub fn block(self, rec: &mut Recorder) -> bool {
        match self.how {
            WaitHow::Plain => rec.wait_completed(self.value),
            WaitHow::D9Lock => rec.wait_completed_for(self.value, crate::bstats::col::FW_D9LOCK_NS),
            WaitHow::Dyn => rec.wait_dyn_for(self.value, crate::bstats::col::FW_D9LOCK_NS),
        }
    }

    /// [`FenceWait::block`] as the retry's input.
    pub fn run(self, rec: &mut Recorder) -> Waited {
        self.waited(!self.block(rec))
    }

    /// What [`FenceWait::block`] does before it blocks: its counters and the submission through
    /// `value`, so a wait outside the device lock can end.
    pub fn submit(self, rec: &mut Recorder) {
        use crate::bstats::{self, col};
        if self.how == WaitHow::Dyn {
            let unsubmitted = self.value > rec.submitted_fence();
            bstats::add(
                if unsubmitted {
                    col::DYN_WAIT_UNSUB
                } else {
                    col::DYN_WAIT_SUB
                },
                1,
            );
        }
        match self.how {
            WaitHow::Plain => rec.submit_through(self.value),
            WaitHow::D9Lock | WaitHow::Dyn => {
                rec.submit_through_for(self.value, bstats::submit_cause_of_wait(col::FW_D9LOCK_NS));
            }
        }
    }

    /// The retry's input after a wait for this fence that ended (`timed_out`: before it completed).
    pub fn waited(self, timed_out: bool) -> Waited {
        Waited {
            wait: self,
            timed_out,
        }
    }
}

pub struct DynMem {
    len: usize,
    /// (region, fence after which no queued work reads it; 0 = never used).
    versions: Vec<(Mapping, u64)>,
    cur: Option<usize>,
    /// The region the executor was last told about.
    sent: Option<usize>,
    /// `VMMATE_D3D9_LOCK_NOWAIT`: per region, allocated by a rename (freed again when idle).
    spare: Vec<bool>,
    /// The bytes of the current region the app wrote since it became current by DISCARD or
    /// creation (start, end): what a rename copies (the rest is undefined in D3D9 anyway).
    valid: Option<(usize, usize)>,
    /// The device frame of the last rename.
    renamed_frame: u64,
}

impl DynMem {
    pub fn new(len: usize) -> DynMem {
        DynMem {
            len: len.next_multiple_of(DYN_PAGE),
            versions: Vec::new(),
            cur: None,
            sent: None,
            spare: Vec::new(),
            valid: None,
            renamed_frame: 0,
        }
    }

    /// Regions allocated so far.
    pub fn regions(&self) -> usize {
        self.versions.len()
    }

    /// Bytes of the current region a rename copies.
    pub fn valid_len(&self) -> usize {
        self.valid.map_or(0, |(lo, hi)| hi - lo)
    }

    /// The app may write `lo..hi` of the current region (a lock without READONLY).
    pub fn wrote(&mut self, lo: usize, hi: usize) {
        let hi = hi.min(self.len);
        let lo = lo.min(hi);
        self.valid = Some(match self.valid {
            Some((a, b)) => (a.min(lo), b.max(hi)),
            None => (lo, hi),
        });
    }

    /// Bytes in regions allocated by renames.
    pub fn spare_bytes(&self) -> u64 {
        self.spare.iter().filter(|&&s| s).count() as u64 * self.len as u64
    }

    /// Frees the rename-only regions no queued work reads once no rename happened for
    /// [`nowait::IDLE_FRAMES`] Presents: their memory, for the caller to retire.
    pub fn trim(&mut self, r: &Recorder, frame: u64) -> Vec<Mapping> {
        if !self.spare.iter().any(|&s| s)
            || frame.saturating_sub(self.renamed_frame) < nowait::IDLE_FRAMES
        {
            return Vec::new();
        }
        self.spare.resize(self.versions.len(), false);
        let done = r.completed_fence();
        let (mut keep, mut freed) = (Vec::new(), Vec::new());
        let (mut cur, mut sent, mut spare) = (None, None, Vec::new());
        for (i, (v, s)) in std::mem::take(&mut self.versions)
            .into_iter()
            .zip(std::mem::take(&mut self.spare))
            .enumerate()
        {
            let pinned = Some(i) == self.cur || Some(i) == self.sent;
            if s && !pinned && v.1 <= done {
                freed.push(v.0);
                continue;
            }
            if Some(i) == self.cur {
                cur = Some(keep.len());
            }
            if Some(i) == self.sent {
                sent = Some(keep.len());
            }
            keep.push(v);
            spare.push(s);
        }
        (self.versions, self.spare, self.cur, self.sent) = (keep, spare, cur, sent);
        freed
    }

    /// The current region's bytes (empty before the first map).
    pub fn contents(&self) -> &[u8] {
        match self.cur {
            // SAFETY: the region holds `len` bytes, alive while `self` is.
            Some(c) => unsafe { std::slice::from_raw_parts(self.versions[c].0.as_ptr(), self.len) },
            None => &[],
        }
    }

    /// The region to write: `discard` picks one the GPU is done with (waiting for the
    /// oldest when all are in use).
    pub fn map(&mut self, r: &mut Recorder, discard: bool) -> Option<*mut u8> {
        let left = r.work_fence();
        self.map_with(r, discard, left, false)
    }

    /// [`Self::map`] for a caller that writes nothing into the region before its lock scope ends
    /// (Buffer9::lock hands it to the app): the wait for a busy region is left to the scope's
    /// end (F3, `Recorder::wait_completed_after`).
    pub fn map_after(&mut self, r: &mut Recorder, discard: bool) -> Option<*mut u8> {
        let left = r.work_fence();
        self.map_with(r, discard, left, true)
    }

    /// [`DynMem::map_after`] where the GPU reads the current region until fence `used` (the
    /// last draw that read it, 0: none), not until everything recorded (`VMMATE_D3D9_LOCK_NOWAIT`).
    pub fn map_used(&mut self, r: &mut Recorder, discard: bool, used: u64) -> Option<*mut u8> {
        self.map_with(r, discard, used, true)
    }

    /// [`DynMem::map`] that never blocks (D9N W0c): Err(the wait) where `map` would wait for a
    /// region in flight; the call again with `retry` (that wait and whether it timed out) ends
    /// as `map` does after its wait.
    pub fn map_step(
        &mut self,
        r: &mut Recorder,
        discard: bool,
        retry: Option<Waited>,
    ) -> Result<Option<*mut u8>, FenceWait> {
        let left = r.work_fence();
        self.step(r, discard, left, false, retry)
    }

    /// [`DynMem::map_after`] that never blocks: see [`DynMem::map_step`].
    pub fn map_after_step(
        &mut self,
        r: &mut Recorder,
        discard: bool,
        retry: Option<Waited>,
    ) -> Result<Option<*mut u8>, FenceWait> {
        let left = r.work_fence();
        self.step(r, discard, left, true, retry)
    }

    /// [`DynMem::map_used`] that never blocks: see [`DynMem::map_step`].
    pub fn map_used_step(
        &mut self,
        r: &mut Recorder,
        discard: bool,
        used: u64,
        retry: Option<Waited>,
    ) -> Result<Option<*mut u8>, FenceWait> {
        self.step(r, discard, used, true, retry)
    }

    /// Moves to a region no queued work reads, with the current region's written bytes
    /// copied into it, leaving the current one to the GPU until fence `used` (a plain Lock of
    /// memory the GPU still reads: renaming, as a driver does). `alloc`: a new region may be
    /// allocated. None when no region is free; else the region and whether it is new.
    pub fn rename(
        &mut self,
        r: &Recorder,
        used: u64,
        alloc: bool,
        frame: u64,
    ) -> Option<(*mut u8, bool)> {
        // a copy this size costs about what waiting for one draw does (~1 ms at the M1's
        // memory bandwidth): bigger regions wait instead
        if self.len > RENAME_MAX {
            return None;
        }
        let cur = self.cur?;
        let done = r.completed_fence();
        let (next, new) =
            match (0..self.versions.len()).find(|&i| i != cur && self.versions[i].1 <= done) {
                Some(i) => (i, false),
                None if alloc && self.versions.len() < DYN_VERSIONS => {
                    self.versions.push((dyn_alloc(self.len)?, 0));
                    self.spare.resize(self.versions.len() - 1, false);
                    self.spare.push(true);
                    (self.versions.len() - 1, true)
                }
                None => return None,
            };
        Some((self.move_to(cur, next, used, frame, self.valid), new))
    }

    /// A plain Lock's region when the wait for the current one timed out: a new region whatever
    /// the rename limits, with the whole current region copied (the lock never told us what the
    /// app wrote), the GPU keeping the old one. A buffer without a region yet gets its first.
    /// On a broken stream, with the executor gone, or past the region or byte cap
    /// ([`crate::recorder::grow_after_timeout`]), the current one as before. The flag: a new
    /// region was made. None: out of memory. (As before, a lock already open on this buffer is not
    /// moved: the caller skips this while one is open, which leaves a second plain lock racing
    /// the draws; D3D9 does not allow two either.)
    pub fn fork(&mut self, r: &Recorder, used: u64, frame: u64) -> Option<(*mut u8, bool)> {
        let Some(cur) = self.cur else {
            self.versions.push((dyn_alloc(self.len)?, 0));
            self.cur = Some(0);
            self.valid = None;
            return Some((self.versions[0].0.as_ptr(), true));
        };
        if !crate::recorder::grow_after_timeout(r, self.versions.len(), self.len) {
            return Some((self.versions[cur].0.as_ptr(), false));
        }
        self.versions.push((dyn_alloc(self.len)?, 0));
        self.spare.resize(self.versions.len() - 1, false);
        self.spare.push(true);
        nowait::MEM.fetch_add(self.len as u64, Ordering::Relaxed);
        let next = self.versions.len() - 1;
        Some((
            self.move_to(cur, next, used, frame, Some((0, self.len))),
            true,
        ))
    }

    /// Makes region `next` current with `copy` (the current one's written bytes) copied in; the
    /// GPU keeps reading the old one until fence `used`.
    fn move_to(
        &mut self,
        cur: usize,
        next: usize,
        used: u64,
        frame: u64,
        copy: Option<(usize, usize)>,
    ) -> *mut u8 {
        self.versions[cur].1 = used;
        let (from, to) = (
            self.versions[cur].0.as_ptr(),
            self.versions[next].0.as_ptr(),
        );
        if let Some((lo, hi)) = copy {
            // SAFETY: two distinct regions of `len` bytes each, alive while `self` is;
            // lo <= hi <= len (`wrote`).
            unsafe { std::ptr::copy_nonoverlapping(from.add(lo), to.add(lo), hi - lo) };
        }
        self.cur = Some(next);
        self.renamed_frame = frame;
        to
    }

    /// The blocking map: [`DynMem::step`] with its wait run here.
    fn map_with(
        &mut self,
        r: &mut Recorder,
        discard: bool,
        left: u64,
        after: bool,
    ) -> Option<*mut u8> {
        let mut retry = None;
        loop {
            match self.step(r, discard, left, after, retry) {
                Ok(p) => return p,
                Err(w) => retry = Some(w.run(r)),
            }
        }
    }

    /// One attempt at a map. A DISCARD with every region in flight stops at the wait for the
    /// region freed first (`after`: counted as a dynamic buffer's wait, `wait_dyn_for`); the
    /// retry takes that region when the wait ended in time, and a new one after a timeout where
    /// [`crate::recorder::grow_after_timeout`] allows, without redoing the attempt's first part.
    fn step(
        &mut self,
        r: &mut Recorder,
        discard: bool,
        left: u64,
        after: bool,
        retry: Option<Waited>,
    ) -> Result<Option<*mut u8>, FenceWait> {
        let Some(cur) = self.cur else {
            let Some(m) = dyn_alloc(self.len) else {
                return Ok(None);
            };
            self.versions.push((m, 0));
            self.cur = Some(0);
            self.valid = None;
            return Ok(Some(self.versions[0].0.as_ptr()));
        };
        if !discard {
            return Ok(Some(self.versions[cur].0.as_ptr()));
        }
        // a retry resumes only while the region it waited for is still the one the GPU frees
        // by that fence: work recorded between the attempts (another thread, natively) makes it
        // a first attempt
        let resumed = retry.and_then(|w| match w.wait.at {
            WaitAt::Region(i)
                if i < self.versions.len() && i != cur && self.versions[i].1 <= w.wait.value =>
            {
                Some((i, w.timed_out))
            }
            _ => None,
        });
        let next = match resumed {
            // the real result of the wait, not F3's deferred one: a timeout must not hand the
            // app a region queued draws still read
            Some((i, timed_out)) => {
                // the region left keeps the later of its fence and this attempt's (equal when
                // nothing was recorded between the attempts)
                self.versions[cur].1 = self.versions[cur].1.max(left);
                if !timed_out
                    || !crate::recorder::grow_after_timeout(r, self.versions.len(), self.len)
                {
                    i
                } else {
                    let Some(m) = dyn_alloc(self.len) else {
                        return Ok(None);
                    };
                    self.versions.push((m, 0));
                    self.versions.len() - 1
                }
            }
            None => {
                self.versions[cur].1 = left;
                let done = r.completed_fence();
                match (0..self.versions.len()).find(|&i| i != cur && self.versions[i].1 <= done) {
                    Some(i) => i,
                    None if self.versions.len() < DYN_VERSIONS => {
                        let Some(m) = dyn_alloc(self.len) else {
                            return Ok(None);
                        };
                        self.versions.push((m, 0));
                        self.versions.len() - 1
                    }
                    None => {
                        let Some((i, f)) = (0..self.versions.len())
                            .filter(|&i| i != cur)
                            .map(|i| (i, self.versions[i].1))
                            .min_by_key(|&(_, f)| f)
                        else {
                            return Ok(None);
                        };
                        return Err(FenceWait {
                            value: f,
                            how: if after { WaitHow::Dyn } else { WaitHow::Plain },
                            at: WaitAt::Region(i),
                        });
                    }
                }
            }
        };
        self.cur = Some(next);
        self.valid = None;
        Ok(Some(self.versions[next].0.as_ptr()))
    }

    /// Tells the executor when buffer `id` moved to another region (before any draw
    /// reading it is recorded).
    pub fn publish(&mut self, r: &mut Recorder, id: u32) {
        if let Some(cur) = self.cur
            && self.sent != Some(cur)
        {
            r.buffer_memory(id, &self.versions[cur].0);
            self.sent = Some(cur);
        }
    }

    /// The regions, for retiring after the buffer is gone.
    pub fn into_memory(self) -> impl Iterator<Item = Mapping> {
        self.versions.into_iter().map(|(m, _)| m)
    }
}

// ------------------------------------------------------------------ buffers

/// A vertex or index buffer. The CPU copy is authoritative (Lock returns it); Unlock
/// sends the locked range to the executor buffer (none for D3DPOOL_SYSTEMMEM). Dynamic
/// buffers (D3DUSAGE_DYNAMIC in D3DPOOL_DEFAULT) are written in place instead
/// ([`DynMem`]): nothing is copied at Unlock.
pub struct Buffer9 {
    pub id: u32,
    pub size: u32,
    pub usage: u32,
    pub pool: u32,
    pub fvf: u32,
    /// D3DFMT_INDEX16 / INDEX32 for index buffers, 0 for vertex buffers.
    pub index_format: u32,
    pub data: Mutex<BufferData>,
    /// `VMMATE_D3D9_LOCK_NOWAIT`: the fence after which no recorded draw reads the current
    /// in-place region (0: none since it became current). Written under the device lock.
    pub last_use: AtomicU64,
    graveyard: Arc<Graveyard>,
}

pub struct BufferData {
    /// The CPU copy (empty for in-place buffers: see `dynamic`); cpustore's STORE_ALLOC serves it
    /// (the native provider's guest arena, D9N W3a).
    pub bytes: CpuBytes,
    /// Byte range written since the last upload.
    pub dirty: Option<(u32, u32)>,
    pub locks: u32,
    pub dynamic: Option<DynMem>,
}

impl BufferData {
    /// The buffer's bytes as the CPU sees them (the current region for in-place buffers).
    pub fn contents(&self) -> &[u8] {
        match &self.dynamic {
            Some(d) => d.contents(),
            None => &self.bytes,
        }
    }
}

impl Drop for Buffer9 {
    fn drop(&mut self) {
        self.graveyard.bury([self.id]);
        if let Some(d) = self.data.get_mut().ok().and_then(|d| d.dynamic.take()) {
            nowait::MEM.fetch_sub(d.spare_bytes(), Ordering::Relaxed);
            self.graveyard.bury_memory(d.into_memory());
        }
    }
}

impl Buffer9 {
    /// Lock: a pointer into the CPU copy (or the in-place region) at `offset` (`size` 0
    /// = to the end).
    pub fn lock(&self, rec: &mut Recorder, offset: u32, size: u32, flags: u32) -> Hr<*mut u8> {
        let mut d = self.data.lock().map_err(|_| D3DERR_INVALIDCALL)?;
        let mut retry = None;
        loop {
            match self.lock_in(&mut d, rec, offset, size, flags, retry) {
                Ok(r) => return r,
                Err(w) => retry = Some(w.run(rec)),
            }
        }
    }

    /// [`Buffer9::lock`] that never blocks (D9N W0c, docs/designs/d3d9-wow64-native.md item 7):
    /// Err(the wait) where `lock` waits for the GPU. The call again with `retry` (that wait and
    /// whether it timed out) ends as `lock` does after its wait: a plain lock whose wait timed
    /// out forks a region as today, and the attempt's first part (trim, rename, counters) is not
    /// done again. Work recorded between the attempts (the device lock is released while the
    /// native provider waits) is kept: a fork leaves its region to the later fence, and a wait that
    /// no longer covers its region makes the retry a first attempt.
    pub fn lock_step(
        &self,
        rec: &mut Recorder,
        offset: u32,
        size: u32,
        flags: u32,
        retry: Option<Waited>,
    ) -> Result<Hr<*mut u8>, FenceWait> {
        let Ok(mut d) = self.data.lock() else {
            return Ok(Err(D3DERR_INVALIDCALL));
        };
        self.lock_in(&mut d, rec, offset, size, flags, retry)
    }

    fn lock_in(
        &self,
        d: &mut BufferData,
        rec: &mut Recorder,
        offset: u32,
        size: u32,
        flags: u32,
        retry: Option<Waited>,
    ) -> Result<Hr<*mut u8>, FenceWait> {
        if offset > self.size {
            return Ok(Err(D3DERR_INVALIDCALL));
        }
        let len = if size == 0 {
            self.size - offset
        } else {
            size.min(self.size - offset)
        };
        let open = d.locks > 0;
        if let Some(dm) = d.dynamic.as_mut() {
            let discard = flags & lock::DISCARD != 0;
            let plain = !discard && flags & (lock::NOOVERWRITE | lock::READONLY) == 0;
            let p = if super::lock_nowait() {
                let frame = self.graveyard.frame();
                if retry.is_none() {
                    for m in dm.trim(rec, frame) {
                        nowait::MEM.fetch_sub(m.len() as u64, Ordering::Relaxed);
                        nowait::TRIMMED.fetch_add(1, Ordering::Relaxed);
                        rec.retire_memory(m);
                    }
                }
                // the current region is read until the last draw that bound this buffer
                let used = self.last_use.load(Ordering::Relaxed);
                let p = if let Some(w) = retry.filter(|w| w.wait.at == WaitAt::LastUse) {
                    if w.timed_out && !open {
                        // the region left is read until the later of the waited draw and one
                        // recorded between the attempts (the same one when blocking)
                        let forked = dm.fork(rec, used.max(w.wait.value), frame);
                        if forked.is_some_and(|(_, new)| new) {
                            self.last_use.store(0, Ordering::Relaxed);
                        }
                        forked.map(|(p, _)| p)
                    } else {
                        dm.map_after_step(rec, false, None)?
                    }
                } else if plain && used > rec.completed_fence() {
                    // a lock still open points into the current region: never move it then;
                    // the copy must fit this frame's allowance, a new region the budget
                    let bytes = dm.valid_len() as u64;
                    let alloc =
                        nowait::MEM.load(Ordering::Relaxed) + dm.len as u64 <= nowait::MEM_BUDGET;
                    let renamed = if open || !self.graveyard.take_frame_bytes(bytes) {
                        None
                    } else {
                        let r = dm.rename(rec, used, alloc, frame);
                        if r.is_none() {
                            // nothing copied: give the allowance back
                            self.graveyard.2.bytes.fetch_sub(bytes, Ordering::Relaxed);
                        }
                        r
                    };
                    let Some((p, new)) = renamed else {
                        if !open {
                            nowait::CAPPED.fetch_add(1, Ordering::Relaxed);
                        }
                        nowait::WAITS.fetch_add(1, Ordering::Relaxed);
                        return Err(FenceWait {
                            value: used,
                            how: WaitHow::D9Lock,
                            at: WaitAt::LastUse,
                        });
                    };
                    if new {
                        nowait::MEM.fetch_add(dm.len as u64, Ordering::Relaxed);
                    }
                    nowait::RENAMES.fetch_add(1, Ordering::Relaxed);
                    nowait::RENAME_BYTES.fetch_add(bytes, Ordering::Relaxed);
                    self.last_use.store(0, Ordering::Relaxed);
                    Some(p)
                } else {
                    let p = dm.map_used_step(rec, discard, used, retry)?;
                    if discard {
                        self.last_use.store(0, Ordering::Relaxed);
                    }
                    p
                };
                if flags & lock::READONLY == 0 {
                    dm.wrote(offset as usize, (offset + len) as usize);
                }
                p
            } else {
                // a plain lock of memory queued draws may read: wait for them (D3D9); if the wait
                // timed out, the app gets a copy in a new region (unless a lock is open on this
                // one). The real result of the wait, not F3's deferred one.
                match retry.filter(|w| w.wait.at == WaitAt::Work) {
                    Some(w) if w.timed_out && !open => {
                        // as above: work recorded between the attempts (none when blocking)
                        let used = w.wait.value.max(rec.work_fence());
                        dm.fork(rec, used, self.graveyard.frame()).map(|(p, _)| p)
                    }
                    None if plain => {
                        return Err(FenceWait {
                            value: rec.work_fence(),
                            how: WaitHow::D9Lock,
                            at: WaitAt::Work,
                        });
                    }
                    _ => dm.map_after_step(rec, discard, retry)?,
                }
            };
            let Some(p) = p else {
                return Ok(Err(E_OUTOFMEMORY));
            };
            d.locks += 1;
            // SAFETY: offset <= size <= the region's length.
            return Ok(Ok(unsafe { p.add(offset as usize) }));
        }
        if flags & lock::READONLY == 0 {
            let (lo, hi) = d.dirty.unwrap_or((offset, offset + len));
            d.dirty = Some((lo.min(offset), hi.max(offset + len)));
        }
        d.locks += 1;
        // SAFETY: offset <= len of the Vec (size bytes, never reallocated).
        Ok(Ok(unsafe { d.bytes.as_mut_ptr().add(offset as usize) }))
    }

    /// Unlock: uploads the written range when the last lock goes (in-place buffers only
    /// tell the executor about a new region).
    pub fn unlock(&self, rec: &mut Recorder) -> Hr<()> {
        let mut d = self.data.lock().map_err(|_| D3DERR_INVALIDCALL)?;
        if d.locks == 0 {
            return Err(D3DERR_INVALIDCALL);
        }
        d.locks -= 1;
        if let Some(dm) = d.dynamic.as_mut() {
            dm.publish(rec, self.id);
            return Ok(());
        }
        if d.locks == 0
            && self.id != 0
            && let Some((lo, hi)) = d.dirty.take()
            && hi > lo
        {
            rec.update_buffer(self.id, lo, &d.bytes[lo as usize..hi as usize]);
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ images

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageKind {
    Texture,
    Cube,
    Volume,
    RenderTarget,
    DepthStencil,
    Offscreen,
}

/// A texture (all levels and faces) or a standalone surface.
pub struct Image {
    pub kind: ImageKind,
    pub d3dfmt: u32,
    pub fmt: Format,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub levels: u32,
    pub faces: u32,
    pub usage: u32,
    pub pool: u32,
    pub samples: u32,
    /// D3DMULTISAMPLE_TYPE and quality the app created it with (GetDesc, present parameters).
    pub ms: (u32, u32),
    /// The app may lock it (`resource::lockable`).
    pub lock_ok: bool,
    /// Executor texture (0: CPU only).
    pub id: u32,
    /// Shader resource view (textures).
    pub srv: u32,
    /// Render-target / depth-stencil views per subresource.
    views: Mutex<HashMap<u32, u32>>,
    /// D3D9-layout contents per subresource (allocated on first lock / upload).
    pub cpu: Mutex<CpuStore>,
    /// The GPU copy may be newer than the CPU copy (rendered to): lock reads back.
    pub gpu_newer: GpuNewer,
    /// Per subresource, the count of GPU writes ([`GpuNewer`]) its CPU copy has seen (read
    /// back, or written whole and uploaded since); [`NOT_SYNCED`] when the copy was handed over
    /// to the GPU. At or above the last GPU write into the subresource ([`Image::gpu_writes`]):
    /// the CPU copy is current and a lock reads nothing back (d3d9-tables-o.md OM-2b (3),
    /// OM-4a: bytes written into it through another level's pointer are the level's).
    synced: Mutex<Vec<u64>>,
    /// Per subresource: the number of the last GPU write into it alone ([`Image::gpu_wrote`];
    /// 0: none); a write into the whole image is [`GpuNewer`]'s.
    gpu_writes: Vec<AtomicU64>,
    /// D3DUSAGE_AUTOGENMIPMAP: the app sees level 0 only; the chain is regenerated on the
    /// GPU before a draw samples the texture after level 0 changed (`mips_dirty`).
    pub autogen: bool,
    pub mips_dirty: AtomicBool,
    /// Get/SetAutoGenFilterType (D3DTEXF_LINEAR for autogen textures, else NONE; the
    /// executor's mip generation filters linearly whatever is set).
    pub autogen_filter: AtomicU32,
    /// Per subresource: the executor holds everything the copy holds. Set when the level is
    /// sent whole; cleared when bytes may have been written into the copy alone, through a
    /// lock of level 0 that did not carry them to the executor (d3d9-tables-o.md OM-4a).
    /// [`Image::release_cpu`] hands no other copy over, and no other level is read back
    /// after a hand-over (OM-5).
    on_device: Vec<AtomicBool>,
    /// Locked subresources: rect locked (texels).
    locked: Mutex<HashMap<u32, [u32; 4]>>,
    /// The level 0 whose lock mapped its face's chain, whether its unlock carries the mapped
    /// levels to the executor (a whole-level lock, d3d9-tables-o.md OM-4a), and the levels.
    chain_mapped: Mutex<HashMap<u32, (bool, Vec<u32>)>>,
    /// The GDI device context of IDirect3DSurface9::GetDC (one per texture at a time):
    /// subresource, HDC, HBITMAP.
    pub dc: Mutex<Option<(u32, usize, usize)>>,
    /// The context's surface was unlocked once since GetDC (read and written under `dc`'s
    /// lock; d3d9-tables-o.md OL-4).
    pub dc_unlocked: AtomicBool,
    /// Per subresource: an UnlockRect on this other level or face since GetDC, after which
    /// it locks and unlocks as usual while the context is out (d3d9-tables-o.md OL-4).
    pub dc_freed: Vec<AtomicBool>,
    /// Per face: the rectangles added since the last copy, counted, and the dirty region, the
    /// boxes (left, top, front, right, bottom, back) in level 0's texels that were added, each
    /// kept apart; empty when clean (d3d9-tables-o.md OL-5b). Fewer than [`MANY_RECTS`] boxes.
    dirty: Mutex<Vec<(u32, Vec<[u32; 6]>)>>,
    /// Row pitch of level 0 on application memory (0: OM-1's; d3d9-tables-o.md OM-6b).
    app_pitch: AtomicU32,
    graveyard: Arc<Graveyard>,
}

/// The rectangles added to a face since the last copy from which the face is dirty as a whole
/// (d3d9-tables-o.md OL-5b, Windows run 24).
const MANY_RECTS: u32 = 32;

/// [`Image::synced`] of a subresource whose CPU copy went to the GPU (released).
const NOT_SYNCED: u64 = u64::MAX;

/// Whether an image's GPU copy may be newer than its CPU copy, and how many GPU writes
/// (draws, clears, copies, resolves into it) were recorded: [`Image::gpu_wrote`] counts a
/// write into one subresource, `store(true, ..)` one into every subresource of the image.
#[derive(Default)]
pub struct GpuNewer {
    flag: AtomicBool,
    writes: AtomicU64,
    /// The last write that `store(true, ..)` counted, which covers every subresource.
    all_at: AtomicU64,
}

impl GpuNewer {
    pub fn load(&self, o: Ordering) -> bool {
        self.flag.load(o)
    }

    /// `true`: the GPU wrote every subresource of the image (one more write).
    pub fn store(&self, v: bool, o: Ordering) {
        if v {
            let n = self.writes.fetch_add(1, o).saturating_add(1);
            self.all_at.fetch_max(n, o);
        }
        self.flag.store(v, o);
    }

    /// One more write, into one subresource ([`Image::gpu_wrote`]): its number.
    fn wrote_one(&self) -> u64 {
        let n = self
            .writes
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        self.flag.store(true, Ordering::Relaxed);
        n
    }

    /// GPU writes recorded so far.
    pub fn writes(&self) -> u64 {
        self.writes.load(Ordering::Relaxed)
    }

    /// A CPU copy was handed over: the GPU's copy is the only one, without a GPU write.
    fn handed_over(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let views: Vec<u32> = self
            .views
            .get_mut()
            .map(|v| v.values().copied().collect())
            .unwrap_or_default();
        self.graveyard.bury(views);
        self.graveyard.bury([self.srv, self.id]);
    }
}

/// What a new image is.
#[derive(Clone, Copy, Debug)]
pub struct ImageDesc {
    pub kind: ImageKind,
    pub d3dfmt: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub levels: u32,
    pub usage: u32,
    pub pool: u32,
    pub samples: u32,
    /// The creator asked for a lockable surface (CreateRenderTarget's `Lockable`; the
    /// implicit back buffers and depth stencil, which stay lockable here).
    pub lockable: bool,
}

/// Key bit of the per-subresource shader resource views in `Image::views` (render-target
/// and depth views use the plain subresource index).
const SRV_VIEW_KEY: u32 = 0x8000_0000;
/// Key bit of sRGB views in `Image::views` (with the subresource for render targets).
const SRGB_VIEW_KEY: u32 = 0x4000_0000;
/// Key of the whole-texture sRGB shader resource view. It was SRGB_VIEW_KEY alone, which is
/// also the key of subresource 0's sRGB render target: a texture first rendered to with
/// D3DRS_SRGBWRITEENABLE and then sampled with D3DSAMP_SRGBTEXTURE bound that render target
/// view as a shader resource (CS:S: the executor's "WrongKind op 40", 2026-10-20).
const SRGB_SRV_KEY: u32 = SRV_VIEW_KEY | SRGB_VIEW_KEY;

/// The sRGB twin of an executor (DXGI) format: D3DSAMP_SRGBTEXTURE reads and
/// D3DRS_SRGBWRITEENABLE writes through views of it (None: no sRGB variant).
pub fn srgb_format(host: u32) -> Option<u32> {
    Some(match host {
        87 => 91, // B8G8R8A8
        88 => 93, // B8G8R8X8
        28 => 29, // R8G8B8A8
        71 => 72, // BC1
        74 => 75, // BC2
        77 => 78, // BC3
        _ => return None,
    })
}

/// Depth formats a texture of which is sampled as a shadow map (compared). Formats that
/// read raw depth (INTZ, DF16, DF24, RAWZ) must not be listed.
fn shadow_format(f: u32) -> bool {
    use format::d3dfmt as d;
    matches!(
        f,
        d::D16 | d::D24S8 | d::D24X8 | d::D24X4S4 | d::D15S1 | d::D32 | d::D24FS8
    )
}

/// Number of mip levels of a full chain.
pub fn full_chain(w: u32, h: u32, d: u32) -> u32 {
    32 - w.max(h).max(d).max(1).leading_zeros()
}

impl Image {
    /// Levels the app sees (GetLevelCount, LockRect, GetSurfaceLevel).
    pub fn app_levels(&self) -> u32 {
        if self.autogen { 1 } else { self.levels }
    }

    /// Level 0 of an autogen texture changed: its mips are stale.
    pub fn touched(&self, sub: u32) {
        if self.autogen && self.level_of(sub) == 0 {
            self.mips_dirty.store(true, Ordering::Relaxed);
        }
    }

    /// The GPU wrote subresource `sub` (a draw, clear, copy or resolve into it); a subresource
    /// outside the image counts as a write into all of it.
    pub fn gpu_wrote(&self, sub: u32) {
        match self.gpu_writes.get(sub as usize) {
            Some(w) => w.store(self.gpu_newer.wrote_one(), Ordering::Relaxed),
            None => self.gpu_newer.store(true, Ordering::Relaxed),
        }
    }

    /// The number of the last GPU write that covered `sub` (0: none).
    fn last_gpu_write(&self, sub: u32) -> u64 {
        let own = self
            .gpu_writes
            .get(sub as usize)
            .map_or_else(|| self.gpu_newer.writes(), |w| w.load(Ordering::Relaxed));
        own.max(self.gpu_newer.all_at.load(Ordering::Relaxed))
    }

    pub fn subresources(&self) -> u32 {
        self.levels * self.faces
    }

    pub fn level_of(&self, sub: u32) -> u32 {
        sub % self.levels.max(1)
    }

    /// Texel size of a level.
    pub fn level_size(&self, level: u32) -> (u32, u32, u32) {
        (
            (self.width >> level).max(1),
            (self.height >> level).max(1),
            (self.depth >> level).max(1),
        )
    }

    /// D3D9 row pitch and slice size (bytes) of a level's CPU copy.
    pub fn level_layout(&self, level: u32) -> (u32, usize) {
        let (w, h, _) = self.level_size(level);
        // a texture on application memory: d3d9-tables-o.md OM-6b
        let app = self.app_pitch.load(Ordering::Relaxed);
        if app != 0 && level == 0 {
            return (app, app as usize * h as usize);
        }
        (self.fmt.pitch(w), self.fmt.level_bytes(w, h))
    }

    pub fn sub_bytes(&self, sub: u32) -> usize {
        let level = self.level_of(sub);
        self.level_layout(level).1 * self.level_size(level).2 as usize
    }

    fn extent(&self, level: u32) -> Box3 {
        let (w, h, d) = self.level_size(level);
        Box3 {
            left: 0,
            top: 0,
            front: 0,
            right: w,
            bottom: h,
            back: d,
        }
    }

    /// The render-target or depth-stencil view of a subresource (created on first use).
    pub fn target_view(&self, rec: &mut Recorder, sub: u32) -> u32 {
        if self.id == 0 {
            return 0;
        }
        let Ok(mut views) = self.views.lock() else {
            return 0;
        };
        if let Some(v) = views.get(&sub) {
            return *v;
        }
        let level = self.level_of(sub);
        let face = sub / self.levels.max(1);
        let depth = self.fmt.depth;
        // D3D11's dimensions: 2D 4 / 3 (RTV / DSV), 2D array 5 / 4, multisampled 2D 6 / 5
        let (kind, dimension) = match (depth, self.faces > 1) {
            (true, false) if self.samples > 1 => (ViewKind::DepthStencil, 5),
            (false, false) if self.samples > 1 => (ViewKind::RenderTarget, 6),
            (true, false) => (ViewKind::DepthStencil, 3),
            (true, true) => (ViewKind::DepthStencil, 4),
            (false, false) => (ViewKind::RenderTarget, 4),
            (false, true) => (ViewKind::RenderTarget, 5),
        };
        let v = rec.create_view(
            kind,
            ViewDesc {
                resource: self.id,
                format: self.fmt.host,
                dimension,
                mip: level,
                mip_levels: 1,
                first_slice: face,
                slices: 1,
            },
        );
        views.insert(sub, v);
        v
    }

    /// A shader resource view of one 2D subresource (one level of one face), created on
    /// first use (StretchRect's source); 0 for images without a sampleable texture.
    pub fn sub_srv(&self, rec: &mut Recorder, sub: u32) -> u32 {
        if self.id == 0 || self.srv == 0 || self.kind == ImageKind::Volume {
            return 0;
        }
        let Ok(mut views) = self.views.lock() else {
            return 0;
        };
        let key = sub | SRV_VIEW_KEY;
        if let Some(v) = views.get(&key) {
            return *v;
        }
        let level = self.level_of(sub);
        let face = sub / self.levels.max(1);
        let desc = ViewDesc {
            resource: self.id,
            format: self.fmt.host,
            // a face of a cube is one slice of a 2D array
            dimension: if self.faces > 1 { 5 } else { 4 },
            mip: level,
            mip_levels: 1,
            first_slice: face,
            slices: 1,
        };
        // the same channels as the whole-texture view (d3d9-tables-o.md OF-10): X formats
        // stored with an alpha channel read alpha 1
        let swizzle = self.fmt.view_swizzle();
        let v = if swizzle == vmmate_gpucmd::cmd::swizzle::IDENTITY {
            rec.create_view(ViewKind::ShaderResource, desc)
        } else {
            rec.create_view_swizzled(desc, swizzle)
        };
        views.insert(key, v);
        v
    }

    /// The whole-texture shader resource view in the sRGB twin format (D3DSAMP_SRGBTEXTURE),
    /// created on first use; the plain view when the format has none.
    pub fn srgb_srv(&self, rec: &mut Recorder) -> u32 {
        let Some(f) = srgb_format(self.fmt.host).filter(|_| self.srv != 0) else {
            return self.srv;
        };
        let Ok(mut views) = self.views.lock() else {
            return self.srv;
        };
        if let Some(v) = views.get(&SRGB_SRV_KEY) {
            return *v;
        }
        let v = rec.create_view(
            ViewKind::ShaderResource,
            ViewDesc {
                resource: self.id,
                format: f,
                dimension: match self.kind {
                    ImageKind::Cube => 9,
                    ImageKind::Volume => 8,
                    _ => 4,
                },
                mip: 0,
                mip_levels: self.levels,
                first_slice: 0,
                slices: self.faces,
            },
        );
        views.insert(SRGB_SRV_KEY, v);
        v
    }

    /// The recorder target of a subresource written with sRGB conversion
    /// (D3DRS_SRGBWRITEENABLE); the plain target for formats without an sRGB twin and for
    /// multisampled images (the executor takes no format views of those).
    pub fn srgb_target(&self, rec: &mut Recorder, sub: u32) -> Target {
        let Some(f) = srgb_format(self.fmt.host)
            .filter(|_| self.id != 0 && !self.fmt.depth && self.samples <= 1)
        else {
            return self.target(rec, sub);
        };
        let key = sub | SRGB_VIEW_KEY;
        let existing = self.views.lock().ok().and_then(|v| v.get(&key).copied());
        let view = match existing {
            Some(v) => v,
            None => {
                let v = rec.create_view(
                    ViewKind::RenderTarget,
                    ViewDesc {
                        resource: self.id,
                        format: f,
                        dimension: if self.faces > 1 { 5 } else { 4 },
                        mip: self.level_of(sub),
                        mip_levels: 1,
                        first_slice: sub / self.levels.max(1),
                        slices: 1,
                    },
                );
                if let Ok(mut views) = self.views.lock() {
                    views.insert(key, v);
                }
                v
            }
        };
        Target {
            view,
            format: f,
            samples: self.samples.max(1),
        }
    }

    /// The recorder target of a subresource.
    pub fn target(&self, rec: &mut Recorder, sub: u32) -> Target {
        Target {
            view: self.target_view(rec, sub),
            format: self.fmt.host,
            samples: self.samples.max(1),
        }
    }

    /// The CPU copy of a subresource, allocated (zeroed, or read back from the GPU when
    /// it was rendered to) on first use. Err when the level's bytes are on the executor
    /// alone (its copy was handed over, d3d9-tables-o.md OM-5) and the fetch failed (a broken
    /// stream, a GPU that does not answer): the level is then not current again, so nothing
    /// reads or uploads the block's stale or zeroed bytes as the level's, and the caller
    /// refuses its lock or copy.
    fn cpu_sub<'a>(
        &self,
        cpu: &'a mut CpuStore,
        rec: Option<&mut Recorder>,
        sub: u32,
    ) -> Hr<&'a mut [u8]> {
        let handed_over = cpu.handed_over(sub as usize);
        let fetched = {
            let (data, fresh) = cpu.get_mut(sub as usize).ok_or(D3DERR_INVALIDCALL)?;
            rec.is_none_or(|rec| self.read_back(rec, sub, data, fresh))
        };
        if !fetched && handed_over && self.sent_whole(sub) {
            self.give_back(cpu, sub);
            return Err(D3DERR_INVALIDCALL);
        }
        cpu.get_mut(sub as usize)
            .map(|(data, _)| data)
            .ok_or(D3DERR_INVALIDCALL)
    }

    /// Reads `sub` back from the GPU into `data` when the GPU copy of `sub` is newer than what
    /// the CPU copy has seen (`fresh`: it was just allocated, so it has seen nothing). False: a
    /// read was due and failed.
    fn read_back(&self, rec: &mut Recorder, sub: u32, data: &mut [u8], fresh: bool) -> bool {
        // the read below sees every write recorded so far (all under the device lock)
        let writes = self.gpu_newer.writes();
        let last = self.last_gpu_write(sub);
        // d3d9-tables-o.md OM-2b (3) and OM-4a: a copy that has seen the last GPU write into
        // its level holds the level's contents, bytes written into it through another level's
        // pointer or around a rectangle lock of level 0 included, so a lock reads nothing back
        // over them; a poisoned or short table takes the safe path: read back
        if !fresh
            && self
                .synced
                .lock()
                .ok()
                .and_then(|s| s.get(sub as usize).copied())
                .is_some_and(|seen| seen != NOT_SYNCED && seen >= last)
        {
            nowait::READBACKS_SKIPPED.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        let mut ok = true;
        // d3d9-tables-o.md OM-5: the executor holds this level's bytes when it wrote the image
        // itself (a draw, clear, copy or resolve into it) or was sent the whole level. A level
        // it was sent in part, or never, reads from its system-memory copy (zeros when never
        // written), also after another level's copy was handed over.
        let held = last > 0 || self.sent_whole(sub);
        if self.gpu_newer.load(Ordering::Relaxed) && held && self.reads_back() {
            let level = self.level_of(sub);
            let (w, h, _) = self.level_size(level);
            let (pitch, _) = self.level_layout(level);
            let rg = Region {
                resource: self.id,
                subresource: sub,
                extent: self.extent(level),
                row_bytes: self.fmt.row_bytes(w) as usize,
                rows: self.fmt.rows(h) as usize,
                slices: 1,
                block: self.fmt.block,
            };
            ok = rec.readback(&rg, data, pitch as usize, 0);
        }
        // current only once the read succeeded (a failed one is tried again next lock)
        if ok
            && let Ok(mut s) = self.synced.lock()
            && let Some(s) = s.get_mut(sub as usize)
        {
            *s = writes;
        }
        ok
    }

    /// Level 0 of a mipmapped texture face maps the whole chain (D3D9: apps write all
    /// levels through level 0's pointer; d3d9-tables-o.md OM-4): the other
    /// levels of `sub`'s face, None when `sub` is not such a level 0.
    fn chain_of(&self, sub: u32) -> Option<std::ops::Range<u32>> {
        let chain = matches!(self.kind, ImageKind::Texture | ImageKind::Cube)
            && !self.autogen
            && self.levels > 1
            && self.level_of(sub) == 0;
        chain.then(|| sub + 1..sub + self.levels)
    }

    /// The resource-rules kind of this image.
    pub fn rules_kind(&self) -> resource::Kind {
        resource_kind(self.kind)
    }

    /// The row pitch and size of level 0 on application memory (d3d9-tables-o.md OM-6b): a
    /// texture in a format of one texel per block has the width times the bytes per texel,
    /// not rounded; any other image OM-1's pitch. None when the size does not fit.
    pub fn app_memory_layout(&self) -> Option<(u32, usize)> {
        if self.kind == ImageKind::Texture && self.fmt.block_w == 1 && self.fmt.block_h == 1 {
            let p = self.width.checked_mul(self.fmt.block_bytes)?;
            return Some((p, (p as usize).checked_mul(self.height as usize)?));
        }
        Some((
            self.fmt.pitch(self.width),
            self.fmt.level_bytes(self.width, self.height),
        ))
    }

    /// Puts the image's one subresource on application memory `mem`, which holds
    /// [`Image::app_memory_layout`]'s bytes (d3d9-tables-o.md OM-6, OM-6b). False, and
    /// nothing changes, for an image of several subresources or memory of another size.
    pub fn adopt(&self, mem: Box<dyn vmmate_d3d9::cpustore::AppMemory>) -> bool {
        let Some((pitch, len)) = self.app_memory_layout() else {
            return false;
        };
        let Ok(mut cpu) = self.cpu.lock() else {
            return false;
        };
        let mut store = CpuStore::new(vec![len], 1);
        if self.subresources() != 1 || !store.adopt(mem) {
            return false;
        }
        *cpu = store;
        if pitch != self.fmt.pitch(self.width) {
            self.app_pitch.store(pitch, Ordering::Relaxed);
        }
        true
    }

    /// Adds `b` (level 0's texels, inside the level; None: the whole face) to `face`'s dirty
    /// region (d3d9-tables-o.md OL-5b: the union of the rectangles added, each copied apart). A
    /// box inside one already held adds nothing; the whole face replaces every box. From the
    /// [`MANY_RECTS`]th rectangle added since the last copy the face is dirty as a whole (Windows
    /// run 24); fewer are kept apart, which the rule permits for 3 to 31 (retained).
    pub fn add_dirty(&self, face: u32, b: Option<[u32; 6]>) {
        let whole = [0, 0, 0, self.width, self.height, self.depth];
        let Ok(mut d) = self.dirty.lock() else {
            return;
        };
        let Some((added, f)) = d.get_mut(face as usize) else {
            return;
        };
        *added = added.saturating_add(1);
        let b = if *added >= MANY_RECTS {
            whole
        } else {
            b.unwrap_or(whole)
        };
        let inside =
            |o: &[u32; 6], b: &[u32; 6]| (0..3).all(|i| o[i] <= b[i] && b[i + 3] <= o[i + 3]);
        if f.iter().any(|o| inside(o, &b)) {
            return;
        }
        f.retain(|o| !inside(&b, o));
        f.push(b);
    }

    /// A lock of level 0 without D3DLOCK_NO_DIRTY_UPDATE or D3DLOCK_READONLY makes its face dirty
    /// (d3d9-tables-o.md OL-5b): with a rectangle or box (`region`, inside the level) that
    /// region and nothing else, a whole-level lock the whole face. A lock of a level n >= 1 makes
    /// nothing dirty (OL-5b (b)). On application memory (OL-5b (c), with VMMATE_D3D9_COMPAT) a lock
    /// of level 0 makes the whole face dirty: whether it covers the bytes the application wrote
    /// outside a lock is NEEDS-SOURCE, and the retained answer copies such a texture whole.
    pub fn lock_dirty(&self, sub: u32, flags: u32, region: Option<[u32; 6]>) {
        if flags & (lock::NO_DIRTY_UPDATE | lock::READONLY) != 0 || self.level_of(sub) != 0 {
            return;
        }
        let region = region.filter(|_| !self.cpu.lock().is_ok_and(|c| c.is_app_memory()));
        self.add_dirty(sub / self.levels.max(1), region);
    }

    /// `face`'s dirty boxes in level 0's texels (empty: clean; d3d9-tables-o.md OL-5b). An
    /// image on application memory follows them too (OL-5b (c)): bytes the application writes
    /// there outside a lock make nothing dirty.
    pub fn dirty_boxes(&self, face: u32) -> Vec<[u32; 6]> {
        self.dirty
            .lock()
            .ok()
            .and_then(|d| d.get(face as usize).map(|(_, f)| f.clone()))
            .unwrap_or_default()
    }

    /// Every face clean, its count of rectangles at 0: a successful UpdateTexture from this
    /// image (d3d9-tables-o.md OL-5b).
    pub fn clean(&self) {
        if let Ok(mut d) = self.dirty.lock() {
            for (added, f) in d.iter_mut() {
                *added = 0;
                f.clear();
            }
        }
    }

    /// The part of `level` that corresponds to level 0's region `b` (d3d9-tables-o.md
    /// OL-5b): scaled down, rounded outwards to whole texels and blocks, inside the level.
    pub fn region_at(&self, level: u32, b: [u32; 6]) -> [u32; 6] {
        let (w, h, d) = self.level_size(level);
        let s = level.min(32);
        let down = |v: u32| (u64::from(v) >> s) as u32;
        let up = |v: u32| ((u64::from(v) + (1u64 << s) - 1) >> s) as u32;
        let (bw, bh) = (self.fmt.block_w.max(1), self.fmt.block_h.max(1));
        let left = down(b[0]) / bw * bw;
        let top = down(b[1]) / bh * bh;
        let right = up(b[3]).div_ceil(bw).saturating_mul(bw).min(w);
        let bottom = up(b[4]).div_ceil(bh).saturating_mul(bh).min(h);
        let (front, back) = (down(b[2]).min(d.saturating_sub(1)), up(b[5]).min(d));
        [
            left.min(right.saturating_sub(1)),
            top.min(bottom.saturating_sub(1)),
            front,
            right.max(1),
            bottom.max(1),
            back.max(front.saturating_add(1)),
        ]
    }

    /// The app's LockRect / LockBox: `b` = (left, top, front, right, bottom, back) as
    /// passed (None: the whole level), checked by D3D9's rules (`resource::check_lock`:
    /// lockable resources only, lenient rects outside D3DPOOL_DEFAULT). A pointer to the
    /// box's origin (which a lenient bad rect may put outside the level, as on Windows)
    /// and the row and slice pitches.
    pub fn app_lock(
        &self,
        rec: Option<&mut Recorder>,
        sub: u32,
        b: Option<[i32; 6]>,
        flags: u32,
    ) -> Hr<(*mut u8, u32, u32)> {
        if sub >= self.subresources() || self.level_of(sub) >= self.app_levels() || !self.lock_ok {
            return Err(D3DERR_INVALIDCALL);
        }
        let level = self.level_of(sub);
        let (w, h, d) = self.level_size(level);
        let (pitch, slice) = self.level_layout(level);
        let slice = u32::try_from(slice).map_err(|_| D3DERR_INVALIDCALL)?;
        // 3Dc reports Windows' per-texel pitch over its block layout (Format::broken_pitch)
        let (pitch, slice) = if self.fmt.broken_pitch() {
            let p = self.fmt.lock_pitch(w);
            (p, p.saturating_mul(h))
        } else {
            (pitch, slice)
        };
        let l = resource::LockLevel {
            kind: self.rules_kind(),
            pool: self.pool,
            fmt: &self.fmt,
            width: w,
            height: h,
            depth: d,
            row_pitch: pitch,
            slice_pitch: slice,
        };
        let at = resource::check_lock(&l, b)?;
        // every lock of level 0 maps the face's chain (d3d9-tables-o.md OM-4a): Some(true) for
        // a writable whole-level lock, whose unlock carries the other levels to the executor;
        // Some(false) for a writable lock with a rectangle, whose bytes stay in the copy, and
        // for a read-only lock, which shows the other levels at OM-2's offsets (OM-2b (1),
        // which settles LIC-O-4; a lock of another level shows them too, its block being the
        // same) and sends nothing (CPU-only images have nothing to upload or fetch; a
        // D3DUSAGE_DYNAMIC level is not OM-2's memory)
        let chain =
            (self.id != 0 && self.usage & usage::DYNAMIC == 0 && self.chain_of(sub).is_some())
                .then_some(b.is_none() && flags & lock::READONLY == 0);
        let (p, _, _) = self.lock_at(
            rec,
            sub,
            at.offset,
            at.region.unwrap_or([0, 0, w, h]),
            flags,
            chain,
        )?;
        Ok((p, pitch, slice))
    }

    /// LockRect / LockBox for the device's own copies: a pointer to the texel at the
    /// rect's origin and the pitches. `rect` = (left, top, right, bottom) inside the
    /// level, or the whole level.
    pub fn lock(
        &self,
        rec: Option<&mut Recorder>,
        sub: u32,
        rect: Option<[u32; 4]>,
        flags: u32,
    ) -> Hr<(*mut u8, u32, u32)> {
        if sub >= self.subresources() {
            return Err(D3DERR_INVALIDCALL);
        }
        let level = self.level_of(sub);
        let (w, h, _) = self.level_size(level);
        let r = rect.unwrap_or([0, 0, w, h]);
        if r[0] >= r[2] || r[1] >= r[3] || r[2] > w || r[3] > h {
            return Err(D3DERR_INVALIDCALL);
        }
        let (pitch, _) = self.level_layout(level);
        let off = (r[1] / self.fmt.block_h) as usize * pitch as usize
            + (r[0] / self.fmt.block_w) as usize * self.fmt.block_bytes as usize;
        self.lock_at(rec, sub, off as i64, r, flags, None)
    }

    /// Locks `sub`: `offset` bytes from its CPU copy's start (may lie outside it for a
    /// lenient app rect), `r` the region the unlock uploads (inside the level). `chain`: the
    /// lock maps the face's other levels, and (true) its unlock carries them to the executor.
    fn lock_at(
        &self,
        rec: Option<&mut Recorder>,
        sub: u32,
        offset: i64,
        r: [u32; 4],
        flags: u32,
        chain: Option<bool>,
    ) -> Hr<(*mut u8, u32, u32)> {
        let level = self.level_of(sub);
        let mut locked = self.locked.lock().map_err(|_| D3DERR_INVALIDCALL)?;
        if locked.contains_key(&sub) {
            return Err(D3DERR_INVALIDCALL);
        }
        let mut cpu = self.cpu.lock().map_err(|_| D3DERR_INVALIDCALL)?;
        let mut rec = rec;
        // A lock of level 0 brings the face's chain up to date too, at every such lock
        // (d3d9-tables-o.md OM-4a: a level whose copy was never current is read back, since
        // the application may read it or write only part of it). DISCARD applies to the
        // locked level only; levels the app has locked itself are left alone. Only app_lock
        // maps a chain, and no image the application can lock is handed over (hands_over).
        let chain = chain.filter(|_| rec.is_some());
        let mut mapped = Vec::new();
        if chain.is_some() {
            for s in self.chain_of(sub).into_iter().flatten() {
                if locked.contains_key(&s) {
                    // the application's own lock holds its copy current; it is mapped all
                    // the same, for what is written through this pointer after its unlock
                    mapped.push(s);
                    continue;
                }
                let Some((d, fresh)) = cpu.get_mut(s as usize) else {
                    continue;
                };
                if fresh && let Some(r) = rec.as_deref_mut() {
                    self.read_back(r, s, d, true);
                }
                mapped.push(s);
            }
        }
        // No read-back for a level that is mapped through a locked level 0: the application
        // may have written it through that pointer already (OM-4), and its copy is current
        // since that lock (a poisoned table takes this path too). None with DISCARD either.
        let through_level_0 = self.chain_mapped.lock().map_or(true, |c| {
            c.values().any(|(_, levels)| levels.contains(&sub))
        });
        let discard = flags & lock::DISCARD != 0;
        let rec = if !discard && !through_level_0 {
            rec
        } else {
            None
        };
        self.cpu_sub(&mut cpu, rec, sub)?;
        let (pitch, slice) = self.level_layout(level);
        let slice = u32::try_from(slice).map_err(|_| D3DERR_INVALIDCALL)?;
        if flags & lock::READONLY == 0 {
            locked.insert(sub, r);
        } else {
            locked.insert(sub, [0; 4]);
        }
        // The allocation is not freed while a subresource is locked (release_cpu). The
        // pointer derives from the allocation's base: apps write later levels through
        // level 0's, and a lenient app rect (outside D3DPOOL_DEFAULT) may point outside
        // the copy, as D3D9 does on Windows (wrapping arithmetic, formed here, never
        // dereferenced here).
        let base = cpu.base_ptr().ok_or(D3DERR_INVALIDCALL)?;
        let at = cpu.offset(sub as usize).ok_or(D3DERR_INVALIDCALL)?;
        let p = base.wrapping_add(at).wrapping_offset(offset as isize);
        if let Some(carry) = chain
            && let Ok(mut c) = self.chain_mapped.lock()
        {
            c.insert(sub, (carry, mapped));
        }
        Ok((p, pitch, slice))
    }

    /// UnlockRect: uploads the locked rect (converted to the executor format).
    /// Unlocking a surface that is not locked answers `resource::unlock_unlocked`
    /// (D3D_OK for texture levels).
    pub fn unlock(&self, rec: &mut Recorder, sub: u32, palette: Option<&Palette>) -> Hr<()> {
        self.unlock_via(rec, sub, palette, false)
    }

    /// The answer of UnlockRect on a subresource that is not locked; `via_cube`: the call is
    /// IDirect3DCubeTexture9::UnlockRect (d3d9-tables-o.md OL-1).
    pub fn unlocked_answer(&self, via_cube: bool) -> Hr<()> {
        match resource::unlock_unlocked(self.rules_kind(), self.pool, via_cube) {
            0 => Ok(()),
            e => Err(e),
        }
    }

    /// [`Image::unlock`] through the interface `via_cube` names (d3d9-tables-o.md OL-1).
    pub fn unlock_via(
        &self,
        rec: &mut Recorder,
        sub: u32,
        palette: Option<&Palette>,
        via_cube: bool,
    ) -> Hr<()> {
        let Some(r) = self
            .locked
            .lock()
            .map_err(|_| D3DERR_INVALIDCALL)?
            .remove(&sub)
        else {
            return self.unlocked_answer(via_cube);
        };
        // level 0 mapped the chain (d3d9-tables-o.md OM-4, OM-4a)
        let (carry, mapped) = self
            .chain_mapped
            .lock()
            .ok()
            .and_then(|mut c| c.remove(&sub))
            .unwrap_or_default();
        if self.id == 0 {
            return Ok(());
        }
        if r == [0; 4] {
            // a read-only lock: nothing goes up (a rectangle with no texel in the level is
            // not this case: resource::check_lock makes it the whole level)
            return Ok(());
        }
        self.upload(rec, sub, Some(r), palette);
        for &s in &mapped {
            if carry {
                // a whole-level lock: the other levels go up as well, at every such lock,
                // also a level the application still has locked on its own (its own unlock
                // sends its own rectangle, or nothing when it is read-only)
                self.upload(rec, s, None, palette);
            } else if let Some(d) = self.on_device.get(s as usize) {
                // a lock with a rectangle: what was written through level 0 stays in the
                // copy and reaches the executor at the next unlock that sends the whole
                // level; until then the copy alone is current, so it is neither read back
                // nor handed over
                d.store(false, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// The read-back path can fetch a level of this image from the executor: it has a
    /// texture there, in the Direct3D 9 layout, and is not a volume.
    fn reads_back(&self) -> bool {
        self.id != 0 && self.fmt.conv == format::Conv::None && self.kind != ImageKind::Volume
    }

    /// The executor was sent the whole of `sub` at least once ([`Image::on_device`]).
    fn sent_whole(&self, sub: u32) -> bool {
        self.on_device
            .get(sub as usize)
            .is_some_and(|d| d.load(Ordering::Relaxed))
    }

    /// Whether this image's system-memory copies may be handed over once the executor holds them
    /// (d3d9-tables-o.md OM-5: only "wherever that returns the same bytes"): a later copy out of
    /// the level must get every row back bit for bit. So the read-back path must reach the image
    /// ([`Image::reads_back`]), and the executor must store exactly the copy's bytes: not a depth
    /// format (the executor may hold depth in another layout), not a format with a byte no channel
    /// owns (X8R8G8B8: the executor need not keep it), not a per-texel-pitch format (d3d9-tables.md
    /// AT-2: the copy holds more bytes than the block layout), not a multisampled surface, and no
    /// level with padding after its row's texels (the executor holds texels only). And never an
    /// image the application can lock ([`Image::lock_ok`], `resource::lockable`; our decisions
    /// of 12 and 13 Nov 2026, OM-2a): a title may keep a lock pointer past its unlock and write or
    /// read through it, and a handed-over block would be freed under that pointer. That keeps every
    /// copy of the managed, system-memory and scratch pools, of D3DUSAGE_DYNAMIC images (the
    /// application declares that it locks again), of offscreen plain surfaces and of lockable
    /// render targets, so no lock pointer the application was ever given moves or dangles. What is
    /// handed over is the default pool's images the application cannot lock, whose copies only the
    /// device writes: the destination levels of UpdateTexture and UpdateSurface (default-pool
    /// textures and cube textures without D3DUSAGE_DYNAMIC). `VMMATE_D3D9_KEEP_COPIES=1` keeps
    /// every copy. A fetch that fails is [`Image::cpu_sub`]'s case: the copy out or the device's
    /// lock is refused.
    fn hands_over(&self) -> bool {
        !self.lock_ok
            && self.reads_back()
            && !self.fmt.depth
            && !self.fmt.x_alpha()
            && !self.fmt.broken_pitch()
            && self.samples <= 1
            && (0..self.app_levels()).all(|l| {
                let (w, _, _) = self.level_size(l);
                self.fmt.row_bytes(w) == self.fmt.pitch(w)
            })
            && !super::keep_copies()
    }

    /// Hands the system-memory copy of `sub` over after an upload, when a later copy out of
    /// the level can get the same bytes back from the executor: d3d9-tables-o.md OM-5 ("An
    /// implementation may free a copy once the device holds the level, and fetch the bytes
    /// back from the device at the next lock, wherever that returns the same bytes; where it
    /// cannot ... it keeps the copy"). Which copies go is this lane's own policy
    /// (docs/designs/d3d9-section-o-clean.md): only those of an image [`Image::hands_over`]
    /// names (the application cannot lock it), only a level the executor was sent whole
    /// ([`Image::on_device`]: a level uploaded in part keeps its copy, the rest of it exists
    /// nowhere else), never a level that is locked (by the device's own lock, [`Image::lock`])
    /// or mapped through a locked level 0 (OM-4), and never application memory (OM-6, which
    /// the store keeps). The callers decide when: the destination levels of UpdateTexture and
    /// UpdateSurface ([`Image::copy_from_cpu`] with `release`, and [`Image::release_subs`]
    /// after the copies and after a rectangle copy into a level that was handed over); an unlock
    /// hands nothing over. The next access to a handed-over level (a copy out of it, [`Image::source_bytes`], or the
    /// device's lock) reads it back ([`GpuNewer::handed_over`], [`NOT_SYNCED`]) and its copy
    /// stays current until a later copy into the level hands it over again; a later access
    /// reads back only after the executor wrote the level again ([`Image::read_back`]).
    ///
    /// The memory goes back once every level of the image was handed over and none is current
    /// ([`CpuStore::release`]); the next access allocates again. A locked level is current, so
    /// no block moves while the device's lock holds a pointer into it. Every image the
    /// application can lock keeps every copy ([`Image::hands_over`]), so no pointer the
    /// application was given ever points into a block that was given back, and in the
    /// managed, system-memory and scratch pools no lock pointer ever changes (OM-2a (2), (3)).
    ///
    /// Takes `locked`, then `chain_mapped` and `cpu` under it (lock_at's order), and never
    /// `dc`: GetDC's failure path unlocks while it holds the DC slot.
    fn release_cpu(&self, sub: u32) {
        if !self.hands_over() || !self.sent_whole(sub) {
            return;
        }
        let Ok(locked) = self.locked.lock() else {
            return;
        };
        if self.in_use(&locked, sub) {
            return;
        }
        {
            let Ok(mut cpu) = self.cpu.lock() else {
                return;
            };
            if cpu.get(sub as usize).is_none() {
                return;
            }
            self.give_back(&mut cpu, sub);
            if cpu.get(sub as usize).is_some() {
                // application memory stays the contents (OM-6)
                return;
            }
        }
        self.gpu_newer.handed_over();
        if let Ok(mut s) = self.synced.lock()
            && let Some(s) = s.get_mut(sub as usize)
        {
            *s = NOT_SYNCED;
        }
    }

    /// The store's part of a hand-over of `sub`: the level is not current from here on, and
    /// the allocation goes once nothing in it is current ([`CpuStore::release`]; an
    /// autogenerated chain's lower levels are never the application's, so only level 0 has to
    /// be handed over before it goes).
    fn give_back(&self, cpu: &mut CpuStore, sub: u32) {
        cpu.release(sub as usize, |i| {
            !self.autogen || (i as u32).is_multiple_of(self.levels.max(1))
        });
    }

    /// The copy of `sub` was handed over and is not current: its bytes are on the executor
    /// alone. A copy into a part of such a level without a fetch (the device's own lock,
    /// UpdateSurface with a rectangle) leaves the rest of the block zeros or stale, so the
    /// caller hands the level over again after its unlock ([`Image::release_subs`]): a copy
    /// that is current always holds every row.
    pub fn lost(&self, sub: u32) -> bool {
        self.cpu
            .lock()
            .is_ok_and(|c| c.get(sub as usize).is_none() && c.handed_over(sub as usize))
    }

    /// The application may be writing the copy of `sub`: it is locked (`locked`, the caller's
    /// guard), or mapped through a locked level 0 (OM-4). A poisoned table says yes.
    fn in_use(&self, locked: &HashMap<u32, [u32; 4]>, sub: u32) -> bool {
        locked.contains_key(&sub)
            || self.chain_mapped.lock().map_or(true, |c| {
                c.values().any(|(_, levels)| levels.contains(&sub))
            })
    }

    /// The contents of `sub` for a copy out of the level (the source of UpdateSurface and
    /// UpdateTexture): what a read-only lock would show, so a level that was handed over is
    /// fetched back from the executor first (d3d9-tables-o.md OM-5: a caller never sees
    /// whether the copy is kept). A level the application has locked or mapped is taken as
    /// its copy stands. None: the level was never written (zeros). Err: the level was handed
    /// over and the fetch failed ([`Image::cpu_sub`]), so there is nothing to copy from.
    pub fn source_bytes(&self, rec: &mut Recorder, sub: u32) -> Hr<Option<Vec<u8>>> {
        // lock order as lock_at's: locked, then cpu
        let locked = self.locked.lock().map_err(|_| D3DERR_INVALIDCALL)?;
        let mut cpu = self.cpu.lock().map_err(|_| D3DERR_INVALIDCALL)?;
        let current = cpu.get(sub as usize).is_some();
        // A level that was never locked or handed over was never written, unless the block
        // exists: then the application may have written it through level 0's pointer (OM-4,
        // also in system memory and scratch, where nothing maps the chain), and the block's
        // bytes are its contents (zeros where nothing was written).
        if !current && !cpu.handed_over(sub as usize) && !cpu.is_allocated() {
            return Ok(None);
        }
        if current && self.in_use(&locked, sub) {
            return Ok(cpu.get(sub as usize).map(<[u8]>::to_vec));
        }
        self.cpu_sub(&mut cpu, Some(rec), sub)
            .map(|d| Some(d.to_vec()))
    }

    /// Sends `rect` (texels; None = whole) of the CPU copy of `sub` to the executor.
    pub fn upload(
        &self,
        rec: &mut Recorder,
        sub: u32,
        rect: Option<[u32; 4]>,
        palette: Option<&Palette>,
    ) {
        if self.id == 0 {
            return;
        }
        self.touched(sub);
        let Ok(cpu) = self.cpu.lock() else {
            return;
        };
        let Some(data) = cpu.get(sub as usize) else {
            return;
        };
        let level = self.level_of(sub);
        let (w, h, d) = self.level_size(level);
        let b = self.fmt.block;
        let mut r = rect.unwrap_or([0, 0, w, h]);
        // whole blocks
        r[0] = r[0] / b * b;
        r[1] = r[1] / b * b;
        r[2] = r[2].div_ceil(b).saturating_mul(b).min(w.div_ceil(b) * b);
        r[3] = r[3].div_ceil(b).saturating_mul(b).min(h.div_ceil(b) * b);
        let (pitch, slice) = self.level_layout(level);
        let (rw, rh) = (r[2] - r[0], r[3] - r[1]);
        let src_off = (r[1] / b) as usize * pitch as usize
            + (r[0] / b) as usize * self.fmt.block_bytes as usize;
        let dst_box = Box3 {
            left: r[0],
            top: r[1],
            front: 0,
            right: r[2].min(w),
            bottom: r[3].min(h),
            back: d,
        };
        let extent = self.extent(level);
        let whole = rect.is_none() || (r[0] == 0 && r[1] == 0 && r[2] >= w && r[3] >= h);
        if whole && let Some(d) = self.on_device.get(sub as usize) {
            // from here on the executor holds every byte of the level (OM-5)
            d.store(true, Ordering::Relaxed);
        }
        let src = &data[src_off.min(data.len())..];
        if self.fmt.conv == format::Conv::None {
            let up = Upload {
                src,
                src_pitch: pitch as usize,
                row_bytes: rw.div_ceil(b) as usize * self.fmt.block_bytes as usize,
                rows: rh.div_ceil(b) as usize,
                block: b,
            };
            if d > 1 {
                let v = Volume {
                    slice: up,
                    slices: d as usize,
                    depth_pitch: slice,
                };
                rec.update_volume(self.id, sub, (!whole).then_some(dst_box), extent, &v);
            } else {
                rec.update_subresource(self.id, sub, (!whole).then_some(dst_box), extent, &up);
            }
            return;
        }
        // converted formats: expand into a tightly packed host-format copy
        let (cw, ch) = (dst_box.right - dst_box.left, dst_box.bottom - dst_box.top);
        let hp = self.fmt.host_pitch(cw) as usize;
        let mut out = vec![0u8; hp * ch as usize * d as usize];
        for z in 0..d as usize {
            let s = &data[(z * slice + src_off).min(data.len())..];
            let o = &mut out[z * hp * ch as usize..];
            format::convert(&self.fmt, s, pitch as usize, cw, ch, o, palette);
        }
        let up = Upload {
            src: &out,
            src_pitch: hp,
            row_bytes: hp,
            rows: ch as usize,
            block: 1,
        };
        if d > 1 {
            let v = Volume {
                slice: up,
                slices: d as usize,
                depth_pitch: hp * ch as usize,
            };
            rec.update_volume(self.id, sub, Some(dst_box), extent, &v);
        } else {
            rec.update_subresource(self.id, sub, (!whole).then_some(dst_box), extent, &up);
        }
    }

    /// Copies `src`'s CPU contents of `src_sub` (whole) into this image's `sub` and
    /// uploads it (UpdateTexture / UpdateSurface of a whole level).
    pub fn copy_from_cpu(
        &self,
        rec: &mut Recorder,
        src: &Image,
        src_sub: u32,
        sub: u32,
        palette: Option<&Palette>,
        release: bool,
    ) -> Hr<()> {
        if src_sub >= src.subresources() {
            return Err(D3DERR_INVALIDCALL);
        }
        // not into a level the app has locked or a DC is out on
        if self.is_sub_busy(sub) {
            return Err(D3DERR_INVALIDCALL);
        }
        let data = match src.source_bytes(rec, src_sub)? {
            Some(d) => d,
            None => vec![0u8; src.sub_bytes(src_sub)],
        };
        // a level on application memory has a pitch of its own (d3d9-tables-o.md OM-6b)
        let (sp, dp) = (
            src.level_layout(src.level_of(src_sub)).0 as usize,
            self.level_layout(self.level_of(sub)).0 as usize,
        );
        let data = if sp == dp {
            data
        } else {
            let rows = self
                .level_size(self.level_of(sub))
                .1
                .div_ceil(self.fmt.block_h.max(1)) as usize;
            let n = sp.min(dp);
            let mut out = vec![0u8; self.sub_bytes(sub)];
            for y in 0..rows {
                let (so, d_o) = (y.saturating_mul(sp), y.saturating_mul(dp));
                if let (Some(s), Some(d)) = (
                    data.get(so..so.saturating_add(n)),
                    out.get_mut(d_o..d_o.saturating_add(n)),
                ) {
                    d.copy_from_slice(s);
                }
            }
            out
        };
        if !self
            .cpu
            .lock()
            .map_err(|_| D3DERR_INVALIDCALL)?
            .put(sub as usize, &data)
        {
            return Err(D3DERR_INVALIDCALL);
        }
        self.upload(rec, sub, None, palette);
        // the whole level was written on the CPU and uploaded: both copies agree
        if let Ok(mut s) = self.synced.lock()
            && let Some(s) = s.get_mut(sub as usize)
        {
            *s = self.gpu_newer.writes();
        }
        if release {
            self.release_cpu(sub);
        }
        Ok(())
    }

    /// `release_cpu` for each of `subs` (d3d9-tables-o.md OM-5).
    pub fn release_subs(&self, subs: impl IntoIterator<Item = u32>) {
        for s in subs {
            self.release_cpu(s);
        }
    }

    /// Reads subresource `sub` back from the GPU into `dst`'s CPU copy of `dst_sub`
    /// (GetRenderTargetData, GetFrontBufferData).
    pub fn read_into(&self, rec: &mut Recorder, sub: u32, dst: &Image, dst_sub: u32) -> Hr<()> {
        if self.id == 0
            || self.fmt.host != dst.fmt.host
            || self.fmt.conv != format::Conv::None
            || self.samples > 1
        {
            return Err(D3DERR_INVALIDCALL);
        }
        let level = self.level_of(sub);
        let (w, h, _) = self.level_size(level);
        let mut cpu = dst.cpu.lock().map_err(|_| D3DERR_INVALIDCALL)?;
        let data = dst.cpu_sub(&mut cpu, None, dst_sub)?;
        // d3d9-tables-o.md OM-6b: application memory is written with its own pitch
        let pitch = dst.level_layout(dst.level_of(dst_sub)).0 as usize;
        if data.len() < pitch * h as usize {
            return Err(D3DERR_INVALIDCALL);
        }
        let rg = Region {
            resource: self.id,
            subresource: sub,
            extent: self.extent(level),
            row_bytes: dst.fmt.row_bytes(w) as usize,
            rows: h as usize,
            slices: 1,
            block: 1,
        };
        if rec.readback(&rg, data, pitch, 0) {
            Ok(())
        } else {
            Err(D3DERR_INVALIDCALL)
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked.lock().map(|l| !l.is_empty()).unwrap_or(false)
    }

    /// Whether the app has `sub` locked or a DC out on it (another level or face does not count).
    pub fn is_sub_busy(&self, sub: u32) -> bool {
        self.locked.lock().map_or(true, |l| l.contains_key(&sub))
            || self
                .dc
                .lock()
                .map_or(true, |d| d.is_some_and(|(s, ..)| s == sub))
    }

    /// Whether the app has a DC out on any level or face of the image.
    pub fn dc_out(&self) -> bool {
        self.dc.lock().map_or(true, |d| d.is_some())
    }
}

fn resource_kind(k: ImageKind) -> resource::Kind {
    match k {
        ImageKind::Texture => resource::Kind::Texture,
        ImageKind::Cube => resource::Kind::Cube,
        ImageKind::Volume => resource::Kind::Volume,
        ImageKind::RenderTarget => resource::Kind::RenderTarget,
        ImageKind::DepthStencil => resource::Kind::DepthStencil,
        ImageKind::Offscreen => resource::Kind::Offscreen,
    }
}

/// Creates an image (and its executor texture unless the pool is CPU-only).
pub fn create_image(rec: Option<&mut Recorder>, g: &Arc<Graveyard>, d: ImageDesc) -> Hr<Image> {
    let fmt = format::info_ext(d.d3dfmt, ext9(d.d3dfmt)).ok_or(D3DERR_NOTAVAILABLE)?;
    let (w, h, depth) = (d.width.max(1), d.height.max(1), d.depth.max(1));
    if w > 16384 || h > 16384 || depth > 2048 {
        return Err(D3DERR_INVALIDCALL);
    }
    let full = full_chain(
        w,
        h,
        if d.kind == ImageKind::Volume {
            depth
        } else {
            1
        },
    );
    let levels = if d.levels == 0 {
        full
    } else {
        d.levels.min(full)
    };
    // D3DUSAGE_AUTOGENMIPMAP: a full chain the executor generates, for formats it can
    // generate mips of; others get one level and no generation (D3DOK_NOAUTOGEN formats,
    // as D3D9 runtimes do)
    let gen_mips = d.usage & usage::AUTOGENMIPMAP != 0
        && resource::check_device_format_ext(
            usage::AUTOGENMIPMAP,
            resource::rtype::TEXTURE,
            d.d3dfmt,
            ext9(d.d3dfmt),
        ) == Ok(resource::Support::Yes);
    let levels = if gen_mips {
        full
    } else if d.usage & usage::AUTOGENMIPMAP != 0 {
        1
    } else {
        levels
    };
    let faces = if d.kind == ImageKind::Cube { 6 } else { 1 };
    // every size of the CPU copy and of readbacks must fit a usize: one 16384 x 16384
    // A32B32G32R32F level is 4 GiB, which wraps the i686 DLL's usize
    let slices = if d.kind == ImageKind::Volume {
        depth
    } else {
        1
    };
    if fmt.image_bytes(w, h, slices, levels, faces) > isize::MAX as u64 {
        return Err(if d.pool == pool::DEFAULT {
            D3DERR_OUTOFVIDEOMEMORY
        } else {
            E_OUTOFMEMORY
        });
    }
    // 'NULL' render targets have no memory: an attachment-less colour slot; formats
    // without an executor format live in CPU pools only
    let gpu = !matches!(d.pool, pool::SYSTEMMEM | pool::SCRATCH)
        && d.d3dfmt != d3dfmt::NULL
        && !fmt.cpu_only;
    let rt = d.usage & usage::RENDERTARGET != 0 || d.kind == ImageKind::RenderTarget;
    let ds = fmt.depth;
    let (mut id, mut srv) = (0, 0);
    if gpu && let Some(rec) = rec {
        let mut bind = 0;
        // depth textures (D3DUSAGE_DEPTHSTENCIL) are sampled as shadow maps; multisampled
        // surfaces are never sampled (StretchRect and Present resolve them)
        if (!ds || matches!(d.kind, ImageKind::Texture | ImageKind::Cube)) && d.samples <= 1 {
            bind |= 0x8; // SHADER_RESOURCE
        }
        if rt && !ds {
            bind |= 0x20;
        }
        if ds {
            bind |= 0x40;
        }
        let mut misc = 0;
        if gen_mips {
            misc |= 0x1; // GENERATE_MIPS
        }
        if d.kind == ImageKind::Cube {
            misc |= 0x4; // TEXTURECUBE
        }
        // D3DUSAGE_DYNAMIC: rewritten by the CPU (Lock/Unlock every frame), so the executor
        // creates it without GPU-optimised contents (D3D11_CPU_ACCESS_WRITE)
        let cpu_access = if d.usage & usage::DYNAMIC != 0 {
            CPU_ACCESS_WRITE
        } else {
            0
        };
        id = if d.kind == ImageKind::Volume {
            rec.create_texture3d(
                Texture3DDesc {
                    width: w,
                    height: h,
                    depth,
                    mip_levels: levels,
                    format: fmt.host,
                    usage: 0,
                    bind_flags: bind,
                    cpu_access,
                    misc_flags: misc,
                },
                &[],
            )
        } else {
            rec.create_texture2d(
                Texture2DDesc {
                    width: w,
                    height: h,
                    mip_levels: levels,
                    array_size: faces,
                    format: fmt.host,
                    sample_count: d.samples.max(1),
                    sample_quality: 0,
                    usage: 0,
                    bind_flags: bind,
                    cpu_access,
                    misc_flags: misc,
                },
                &[],
            )
        };
        if bind & 0x8 != 0 {
            let dimension = match d.kind {
                ImageKind::Cube => 9,
                ImageKind::Volume => 8,
                _ => 4,
            };
            let desc = ViewDesc {
                resource: id,
                format: fmt.host,
                dimension,
                mip: 0,
                mip_levels: levels,
                first_slice: 0,
                slices: faces,
            };
            // d3d9-tables-o.md OF-10
            let swizzle = fmt.view_swizzle();
            srv = if swizzle == vmmate_gpucmd::cmd::swizzle::IDENTITY {
                rec.create_view(ViewKind::ShaderResource, desc)
            } else {
                rec.create_view_swizzled(desc, swizzle)
            };
        }
    }
    Ok(Image {
        kind: d.kind,
        d3dfmt: d.d3dfmt,
        fmt,
        width: w,
        height: h,
        depth,
        levels,
        faces,
        usage: d.usage,
        pool: d.pool,
        samples: d.samples.max(1),
        ms: (0, 0),
        // multisampled surfaces never lock (D3D9: their memory is not linear)
        lock_ok: d.samples <= 1
            && (d.lockable
                || resource::lockable(resource_kind(d.kind), d.pool, d.usage, d.d3dfmt, false)),
        id,
        srv,
        views: Mutex::new(HashMap::default()),
        cpu: Mutex::new(CpuStore::new(
            (0..levels * faces)
                .map(|sub| {
                    let l = sub % levels.max(1);
                    let (lw, lh) = ((w >> l).max(1), (h >> l).max(1));
                    let ld = if d.kind == ImageKind::Volume {
                        (depth >> l).max(1)
                    } else {
                        1
                    };
                    fmt.level_bytes(lw, lh) * ld as usize
                })
                .collect(),
            levels as usize,
        )),
        gpu_newer: GpuNewer::default(),
        synced: Mutex::new(vec![0; (levels * faces) as usize]),
        gpu_writes: (0..levels * faces).map(|_| AtomicU64::new(0)).collect(),
        dc_freed: (0..levels * faces)
            .map(|_| AtomicBool::new(false))
            .collect(),
        autogen: gen_mips && levels > 1,
        mips_dirty: AtomicBool::new(false),
        autogen_filter: AtomicU32::new(if d.usage & usage::AUTOGENMIPMAP != 0 {
            2
        } else {
            0
        }),
        on_device: (0..levels * faces)
            .map(|_| AtomicBool::new(false))
            .collect(),
        locked: Mutex::new(HashMap::default()),
        dc: Mutex::new(None),
        dc_unlocked: AtomicBool::new(false),
        dirty: Mutex::new(vec![(0, vec![[0, 0, 0, w, h, depth]]); faces as usize]),
        app_pitch: AtomicU32::new(0),
        chain_mapped: Mutex::new(HashMap::default()),
        graveyard: g.clone(),
    })
}

/// Creates a vertex or index buffer.
pub fn create_buffer(
    rec: Option<&mut Recorder>,
    g: &Arc<Graveyard>,
    size: u32,
    usage_: u32,
    pool_: u32,
    fvf: u32,
    index_format: u32,
) -> Hr<Buffer9> {
    if size == 0 || size > 1 << 30 {
        return Err(D3DERR_INVALIDCALL);
    }
    let in_place_ok = |r: &Recorder| {
        usage_ & usage::DYNAMIC != 0
            && pool_ == pool::DEFAULT
            && size >= DYN_MIN
            && r.supports_buffer_memory()
    };
    // the CPU copy first: a refusal (the native arena's HOST ALLOC tail) leaves nothing to undo
    let bytes = match (pool_, rec.as_deref()) {
        (pool::SYSTEMMEM | pool::SCRATCH, _) | (_, None) => true,
        (_, Some(r)) => !in_place_ok(r),
    }
    .then(|| CpuBytes::zeroed(size as usize).ok_or(E_OUTOFMEMORY))
    .transpose()?
    .unwrap_or_else(CpuBytes::empty);
    let (id, in_place) = match (pool_, rec) {
        (pool::SYSTEMMEM | pool::SCRATCH, _) | (_, None) => (0, false),
        (_, Some(rec)) => (
            rec.create_buffer(
                BufferDesc {
                    size,
                    bind_flags: if index_format != 0 { 0x2 } else { 0x1 },
                    usage: 0,
                    cpu_access: 0,
                    misc_flags: 0,
                    structure_stride: 0,
                },
                None,
            ),
            in_place_ok(&*rec),
        ),
    };
    Ok(Buffer9 {
        id,
        size,
        usage: usage_,
        pool: pool_,
        fvf,
        index_format,
        data: Mutex::new(BufferData {
            bytes,
            dirty: None,
            locks: 0,
            dynamic: in_place.then(|| DynMem::new(size as usize)),
        }),
        last_use: AtomicU64::new(0),
        graveyard: g.clone(),
    })
}

// ------------------------------------------------------------------ shaders, declarations

/// A vertex or pixel shader: its bytecode, parsed program and translated variants.
pub struct Shader9 {
    pub tokens: Vec<u32>,
    pub program: sm::Program,
    pub info: ShaderInfo,
    variants: Mutex<Vec<Variant>>,
    graveyard: Arc<Graveyard>,
}

struct Variant {
    vs: Option<(VsVariant, PackedInputs)>,
    ps: Option<PsVariant>,
    id: u32,
    dxbc: Arc<Vec<u8>>,
    info: Arc<ShaderInfo>,
}

impl Drop for Shader9 {
    fn drop(&mut self) {
        let ids: Vec<u32> = self
            .variants
            .get_mut()
            .map(|v| v.iter().map(|x| x.id).collect())
            .unwrap_or_default();
        self.graveyard.bury(ids);
    }
}

impl Shader9 {
    pub fn new(tokens: Vec<u32>, g: &Arc<Graveyard>) -> Hr<Shader9> {
        let program = sm::parse(&tokens).map_err(|_| D3DERR_INVALIDCALL)?;
        let info = program.info();
        Ok(Shader9 {
            tokens,
            program,
            info,
            variants: Mutex::new(Vec::new()),
            graveyard: g.clone(),
        })
    }

    pub fn is_vertex(&self) -> bool {
        self.info.vertex
    }

    /// The executor shader of a vertex variant (translated on first use; 0 on failure).
    fn vs_variant(
        &self,
        rec: &mut Recorder,
        v: &VsVariant,
        packed: PackedInputs,
    ) -> Option<(u32, Arc<Vec<u8>>, Arc<ShaderInfo>)> {
        let mut vars = self.variants.lock().ok()?;
        if let Some(x) = vars.iter().find(|x| {
            x.vs.as_ref()
                .is_some_and(|(xv, xp)| xv == v && *xp == packed)
        }) {
            return (x.id != 0).then(|| (x.id, x.dxbc.clone(), x.info.clone()));
        }
        let (id, dxbc, info) = match sm::translate_vs_packed(&self.program, v, packed) {
            Ok((dxbc, info)) => {
                let id = rec.create_shader(ShaderStage::Vertex, &dxbc);
                if tracing() {
                    log(&format!(
                        "d3d9: vs_{}_{} -> shader {id}: inputs {:?} outputs {:?} c{} {:?}",
                        info.major,
                        info.minor,
                        info.inputs,
                        info.varyings,
                        info.float_constants,
                        (v, packed)
                    ));
                }
                (id, dxbc, info)
            }
            Err(e) => {
                crate::stats::COUNTS.d9_vs_untranslated.bump();
                log(&format!("d3d9: vertex shader not translated: {e}"));
                (0, Vec::new(), ShaderInfo::default())
            }
        };
        let dxbc = Arc::new(dxbc);
        let info = Arc::new(info);
        vars.push(Variant {
            vs: Some((v.clone(), packed)),
            ps: None,
            id,
            dxbc: dxbc.clone(),
            info: info.clone(),
        });
        (id != 0).then_some((id, dxbc, info))
    }

    fn ps_variant(&self, rec: &mut Recorder, v: &PsVariant) -> Option<(u32, Arc<ShaderInfo>)> {
        let mut vars = self.variants.lock().ok()?;
        if let Some(x) = vars.iter().find(|x| x.ps.as_ref() == Some(v)) {
            return (x.id != 0).then(|| (x.id, x.info.clone()));
        }
        let (id, info) = match sm::translate_ps(&self.program, v) {
            Ok((dxbc, info)) => {
                let id = rec.create_shader(ShaderStage::Pixel, &dxbc);
                if tracing() {
                    log(&format!(
                        "d3d9: ps_{}_{} -> shader {id}: inputs {:?} samplers {:?} {:?}",
                        info.major, info.minor, info.varyings, info.samplers, v
                    ));
                }
                (id, info)
            }
            Err(e) => {
                crate::stats::COUNTS.d9_ps_untranslated.bump();
                log(&format!("d3d9: pixel shader not translated: {e}"));
                (0, ShaderInfo::default())
            }
        };
        let info = Arc::new(info);
        vars.push(Variant {
            vs: None,
            ps: Some(*v),
            id,
            dxbc: Arc::new(Vec::new()),
            info: info.clone(),
        });
        (id != 0).then_some((id, info))
    }
}

static DECL_SERIAL: AtomicU64 = AtomicU64::new(1);

/// Distinct element lists interned (`decl_serial`); past it a declaration gets a serial of its own.
const DECL_INTERN_MAX: usize = 4096;
/// Input layouts a device keeps (`Core::layout_cache`); when full they are destroyed and made again.
const LAYOUT_CACHE_MAX: usize = 1024;

/// The serial of a declaration with these elements: the same for equal element lists, so a
/// declaration made again (Spacewar creates and releases two per frame, 15 draws each)
/// finds the input layouts the first one made instead of making new ones every draw (which
/// leaked an executor input layout per draw: about 1 MB/s at 83 fps, games-steam.md).
pub fn decl_serial(elements: &[VertexElement]) -> u64 {
    static IDS: Mutex<Option<HashMap<Vec<VertexElement>, u64>>> = Mutex::new(None);
    let fresh = || DECL_SERIAL.fetch_add(1, Ordering::Relaxed);
    let Ok(mut ids) = IDS.lock() else {
        return fresh();
    };
    let ids = ids.get_or_insert_with(HashMap::default);
    if let Some(&s) = ids.get(elements) {
        return s;
    }
    let s = fresh();
    if ids.len() < DECL_INTERN_MAX {
        ids.insert(elements.to_vec(), s);
    }
    s
}

/// The most FVF codes `Core::fvf_decls` keeps. An application names few; a new code past the
/// bound starts the cache over, and a declaration in use stays alive through its `Arc`.
const FVF_DECLS_MAX: usize = 256;

/// A vertex declaration.
pub struct Decl9 {
    pub elements: Vec<VertexElement>,
    /// The FVF it came from (SetFVF), or the FVF equivalent (0 = none).
    pub fvf: u32,
    /// Made by SetFVF rather than CreateVertexDeclaration (K-12d tells them apart).
    pub from_fvf: bool,
    /// Equal for equal `elements` (`decl_serial`): the input layout cache's key.
    pub serial: u64,
}

impl Decl9 {
    /// FV-6: GetFVF answers `fvf` as SetFVF got it, or for a created declaration (`fvf` 0)
    /// FV-4 of its elements.
    pub fn new(elements: Vec<VertexElement>, fvf: u32) -> Decl9 {
        let fvf = if fvf != 0 {
            fvf
        } else {
            fvf::to_fvf(&elements)
        };
        Decl9 {
            serial: decl_serial(&elements),
            elements,
            fvf,
            from_fvf: false,
        }
    }
}

// ------------------------------------------------------------------ device core

/// A fixed-function vertex shader: executor id, DXBC (for input layouts), inputs.
type FfVs = (u32, Arc<Vec<u8>>, Arc<[(Semantic, u32)]>);

/// D3DVIEWPORT9.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport9 {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub min_z: f32,
    pub max_z: f32,
}

#[derive(Clone, Default)]
pub struct Stream {
    pub buffer: Option<Arc<Buffer9>>,
    pub offset: u32,
    pub stride: u32,
}

/// D3DLIGHT9 as plain values.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Light9 {
    pub ty: u32,
    pub diffuse: [f32; 4],
    pub specular: [f32; 4],
    pub ambient: [f32; 4],
    pub position: [f32; 3],
    pub direction: [f32; 3],
    pub range: f32,
    pub falloff: f32,
    pub attenuation: [f32; 3],
    pub theta: f32,
    pub phi: f32,
}

/// D3DMATERIAL9 as plain values.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Material9 {
    pub diffuse: [f32; 4],
    pub ambient: [f32; 4],
    pub specular: [f32; 4],
    pub emissive: [f32; 4],
    pub power: f32,
}

pub type Matrix = [[f32; 4]; 4];

pub const IDENTITY: Matrix = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// SetStreamSourceFreq values.
pub mod stream_freq {
    pub const INDEXEDDATA: u32 = 1 << 30;
    pub const INSTANCEDATA: u32 = 2 << 30;
    pub const COUNT: u32 = 0x3fff_ffff;
}

/// D3DTRANSFORMSTATETYPE values.
pub mod ts {
    pub const VIEW: u32 = 2;
    pub const PROJECTION: u32 = 3;
    pub const TEXTURE0: u32 = 16;
    pub const WORLD: u32 = 256;
}

/// Number of sampler slots: 16 pixel + 4 vertex (D3DVERTEXTEXTURESAMPLER0 = 257 -> 16).
pub const SAMPLERS: usize = 20;

/// Maps a D3D9 sampler index (0..16, 257..261) to a slot.
pub fn sampler_slot(s: u32) -> Option<usize> {
    match s {
        0..=15 => Some(s as usize),
        257..=260 => Some((s - 257 + 16) as usize),
        _ => None,
    }
}

/// What changed since the last draw.
#[derive(Clone, Copy, Debug, Default)]
struct Dirty {
    blend: bool,
    raster: bool,
    depth: bool,
    targets: bool,
    viewport: bool,
    scissor: bool,
    vs_consts: bool,
    ps_consts: bool,
    ff_vs: bool,
    ff_ps: bool,
    /// A texture's shadow or replicate class changed (pixel variant keys; `ff_ps` covers the
    /// dimension and missing channels).
    ps_key: bool,
    /// A texture binding or a sampler state changed (the replayed setup's views and samplers).
    textures: bool,
    samplers: bool,
}

/// The last draw's setup ([`draw_replay`]): what it was made from (held, compared by pointer) and
/// what it bound.
#[derive(Default)]
struct DrawSetup {
    valid: bool,
    pt: u32,
    decl: Option<Arc<Decl9>>,
    vs: Option<Arc<Shader9>>,
    ps: Option<Arc<Shader9>>,
    streams: [Stream; 16],
    stream_freq: [u32; 16],
    vs_id: u32,
    vs_info: Option<Arc<ShaderInfo>>,
    layout: u32,
    vbs: [VertexBuffer; 16],
    ps_id: u32,
    /// The application's pixel shader (None: the fixed-function one).
    ps_info: Option<Arc<ShaderInfo>>,
    sampled: u32,
    /// Sampled slots the pixel shader compares with (shadow maps).
    shadow: u8,
    views: [u32; 16],
    samplers: [u32; 16],
}

/// The last draw's picks ([`draw_memo`], D9N W0d): the vertex and pixel shader variants (kept
/// only while consecutive draws pick them, so the dirty bits since the last draw decide whether
/// they still hold), the input layout and each slot's sampler. The shaders and the declaration
/// are held, so a pointer compares equal only to the same object.
#[derive(Default)]
struct DrawMemo {
    vs: Option<VsMemo>,
    ps: Option<PsMemo>,
    layout: Option<((u64, u32, u64), u32)>,
    samplers: [Option<(SamplerStates, bool, u32)>; SAMPLERS],
}

struct VsMemo {
    vs: Arc<Shader9>,
    decl: Arc<Decl9>,
    ps: Option<Arc<Shader9>>,
    id: u32,
    dxbc: Arc<Vec<u8>>,
    info: Arc<ShaderInfo>,
}

struct PsMemo {
    ps: Arc<Shader9>,
    legacy_vs: bool,
    v: PsVariant,
    id: u32,
    info: Arc<ShaderInfo>,
}

fn same_shader(a: &Option<Arc<Shader9>>, b: &Option<Arc<Shader9>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

impl Dirty {
    fn all() -> Dirty {
        Dirty {
            blend: true,
            raster: true,
            depth: true,
            targets: true,
            viewport: true,
            scissor: true,
            vs_consts: true,
            ps_consts: true,
            ff_vs: true,
            ff_ps: true,
            ps_key: true,
            textures: true,
            samplers: true,
        }
    }
}

impl Core {
    /// Whether anything was marked for the next draw since the last call (the state-block
    /// tests).
    #[cfg(test)]
    pub(crate) fn take_dirty(&mut self) -> bool {
        let d = std::mem::take(&mut self.dirty);
        self.memo = DrawMemo::default();
        if let Some(s) = self.setup.as_mut() {
            s.valid = false;
        }
        d.blend
            || d.raster
            || d.depth
            || d.targets
            || d.viewport
            || d.scissor
            || d.vs_consts
            || d.ps_consts
            || d.ff_vs
            || d.ff_ps
            || d.ps_key
            || d.textures
            || d.samplers
    }
}

/// Counters for diagnostics and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoreStats {
    pub draws: u64,
    pub skipped_draws: u64,
    pub ff_vs_shaders: u32,
    pub ff_ps_shaders: u32,
    pub state_objects: u32,
}

/// The device state and caches.
pub struct Core {
    pub graveyard: Arc<Graveyard>,
    pub rs: RenderStates,
    pub tss: [StageStates; 8],
    pub ss: [SamplerStates; SAMPLERS],
    pub vs_f: Vec<[f32; 4]>,
    pub ps_f: Vec<[f32; 4]>,
    pub vs_i: [[i32; 4]; 16],
    pub ps_i: [[i32; 4]; 16],
    pub vs_b: [u32; 16],
    pub ps_b: [u32; 16],
    /// D3DTS_WORLDMATRIX(0..=255).
    pub world: Box<[Matrix; 256]>,
    pub view: Matrix,
    pub proj: Matrix,
    pub tex_matrix: [Matrix; 8],
    pub material: Material9,
    pub lights: Vec<Option<Light9>>,
    pub light_enabled: Vec<bool>,
    pub viewport: Viewport9,
    pub scissor: [i32; 4],
    pub streams: [Stream; 16],
    pub stream_freq: [u32; 16],
    pub indices: Option<Arc<Buffer9>>,
    pub decl: Option<Arc<Decl9>>,
    pub vs: Option<Arc<Shader9>>,
    pub ps: Option<Arc<Shader9>>,
    pub textures: [Option<Arc<Image>>; SAMPLERS],
    pub rts: [Option<(Arc<Image>, u32)>; 4],
    pub ds: Option<(Arc<Image>, u32)>,
    pub palettes: HashMap<u32, Palette>,
    pub palette: u32,
    pub clip_planes: [[f32; 4]; 6],
    pub stats: CoreStats,
    dirty: Dirty,
    fvf_decls: HashMap<u32, Arc<Decl9>>,
    blend_cache: HashMap<[u32; 14], u32>,
    raster_cache: HashMap<[u32; 9], u32>,
    depth_cache: HashMap<[u32; 16], u32>,
    /// Sampler states (and whether the sampler compares: a shadow-map lookup) -> sampler.
    sampler_cache: HashMap<(SamplerStates, bool), u32>,
    ff_vs_cache: HashMap<ff::FfVsKey, (u32, Arc<Vec<u8>>)>,
    ff_ps_cache: HashMap<ff::FfPsKey, u32>,
    /// Input layouts by (declaration, vertex shader, instancing steps of the streams).
    layout_cache: HashMap<(u64, u32, u64), u32>,
    zero_vb: u32,
    clear_shaders: Option<(u32, u32)>,
    /// StretchRect's blit shaders (vertex, pixel) for 2D and 2D-array (cube face) sources.
    blit_shaders: [Option<(u32, u32)>; 2],
    /// The fixed-function shaders of the last draw, reused while no state feeding their
    /// keys changed (`dirty.ff_*`): (vertex id, its DXBC, its inputs) and (pixel id, the
    /// stages it samples).
    last_ff_vs: Option<FfVs>,
    last_ff_ps: Option<(u32, u32)>,
    memo: DrawMemo,
    setup: Option<Box<DrawSetup>>,
    /// A draw bound vertex-stage textures (VMMATE_D3D9_COMPAT): the next draw rebinds the four
    /// slots (zeros where unused), so no stale view stays bound after a VS that samples.
    vs_tex_bound: bool,
    /// The vertex shader the bound pixel shader linked against last (SM3 pairs).
    temp_buffers: Vec<u32>,
    /// The last draw's (point list, point sprite): fixed-function keys depend on them.
    last_points: (bool, bool),
    /// The last draw's declaration has pretransformed positions (no depth clipping).
    pretransformed: bool,
    /// In-place streaming buffers for per-draw vertices [0] and indices [1].
    streaming: [Option<Streaming>; 2],
    /// The image a Present with a source rectangle presents (the rectangle copied out of the
    /// back buffer), kept while its size and format stay the same.
    crop: Option<Image>,
    /// 1-sample resolves of multisampled surfaces ([`Core::resolved`]): [0] what StretchRect
    /// reads, [1] the presented back buffer (also what GetFrontBufferData reads).
    resolves: [Option<Arc<Image>>; 2],
    /// The presenting swap chain is D3DSWAPEFFECT_DISCARD (its back buffer is undefined after
    /// Present) and [`super::msaa_discard`] is on: a multisampled back buffer's samples are
    /// discarded after the Present resolve, so the pass that rendered them need not store
    /// them (tile memory only).
    pub present_discard: bool,
}

/// A device's in-place streaming buffer (UP draws, generated indices): appended to with
/// no-overwrite semantics, renamed (DynMem DISCARD) when full.
struct Streaming {
    id: u32,
    mem: DynMem,
    size: u32,
    pos: u32,
}

/// The vertices a draw fetches (docs/specs/d3d9-tables.md K-14): per-vertex streams read
/// elements `first..first + count`, per-instance streams those of `instances` instances.
#[derive(Clone, Copy)]
struct Fetch {
    first: u32,
    count: u32,
    instances: u32,
}

/// The vertices an indexed draw fetches: the range its `n` indices from `start` name, moved
/// by `base` (an index past the buffer reads 0). The first one is 0 when rebasing to it
/// would take the base vertex out of an i32: refused, the upload then runs from each stream's
/// offset, at most the whole buffer.
fn index_fetch(ib: &Buffer9, start: u32, n: u32, base: i32, instances: u32) -> Fetch {
    let size = if ib.index_format == d3dfmt::INDEX32 {
        4
    } else {
        2
    };
    let (mut lo, mut hi) = (u32::MAX, 0);
    if let Ok(d) = ib.data.lock() {
        let bytes = d.contents();
        let from = (start as usize).saturating_mul(size);
        let want = from.saturating_add((n as usize).saturating_mul(size));
        let read = bytes.get(from..want.min(bytes.len())).unwrap_or(&[]);
        for c in read.chunks_exact(size) {
            let i = if size == 4 {
                u32::from_le_bytes([c[0], c[1], c[2], c[3]])
            } else {
                u32::from(u16::from_le_bytes([c[0], c[1]]))
            };
            (lo, hi) = (lo.min(i), hi.max(i));
        }
        if read.len() < want - from {
            lo = 0;
        }
    }
    if lo > hi {
        return Fetch {
            first: 0,
            count: 0,
            instances,
        };
    }
    let first = (i64::from(base) + i64::from(lo)).max(0);
    let end = (i64::from(base) + i64::from(hi) + 1).max(first);
    let first = if i64::from(base) - first >= i64::from(i32::MIN) {
        first
    } else {
        0
    };
    Fetch {
        first: first as u32,
        count: u32::try_from(end - first).unwrap_or(u32::MAX),
        instances,
    }
}

/// Initial size of a streaming buffer.
const STREAM_BYTES: u32 = 1 << 20;

impl Drop for Core {
    fn drop(&mut self) {
        // Reset replaces the core: queued work may still read the streaming memory
        for s in self.streaming.iter_mut().filter_map(Option::take) {
            self.graveyard.bury([s.id]);
            self.graveyard.bury_memory(s.mem.into_memory());
        }
        if super::lock_nowait() {
            log(&nowait::line());
        }
    }
}

impl Core {
    /// A new device's state: D3D9 defaults, `viewport` = the back buffer.
    pub fn new(g: Arc<Graveyard>, width: u32, height: u32, auto_depth: bool) -> Core {
        let mut ss = [rs::default_sampler_states(); SAMPLERS];
        for s in ss.iter_mut() {
            *s = rs::default_sampler_states();
        }
        Core {
            graveyard: g,
            rs: rs::default_render_states(auto_depth, caps9()),
            tss: std::array::from_fn(rs::default_stage_states),
            ss,
            vs_f: vec![[0.0; 4]; abi::VS_FLOAT_CONSTANTS as usize],
            ps_f: vec![[0.0; 4]; abi::PS_FLOAT_CONSTANTS as usize],
            vs_i: [[0; 4]; 16],
            ps_i: [[0; 4]; 16],
            vs_b: [0; 16],
            ps_b: [0; 16],
            // a world matrix never set: K-12b's answer for one an index names
            world: Box::new([ff::K12B_UNSET_WORLD; 256]),
            view: IDENTITY,
            proj: IDENTITY,
            tex_matrix: [IDENTITY; 8],
            material: Material9::default(),
            lights: Vec::new(),
            light_enabled: Vec::new(),
            viewport: Viewport9 {
                x: 0,
                y: 0,
                width,
                height,
                min_z: 0.0,
                max_z: 1.0,
            },
            scissor: [0, 0, width as i32, height as i32],
            streams: Default::default(),
            stream_freq: [1; 16],
            indices: None,
            decl: None,
            vs: None,
            ps: None,
            textures: Default::default(),
            rts: Default::default(),
            ds: None,
            palettes: HashMap::default(),
            palette: 0,
            clip_planes: [[0.0; 4]; 6],
            stats: CoreStats::default(),
            crop: None,
            resolves: [None, None],
            present_discard: false,
            dirty: Dirty::all(),
            fvf_decls: HashMap::default(),
            blend_cache: HashMap::default(),
            raster_cache: HashMap::default(),
            depth_cache: HashMap::default(),
            sampler_cache: HashMap::default(),
            ff_vs_cache: HashMap::default(),
            ff_ps_cache: HashMap::default(),
            layout_cache: HashMap::default(),
            zero_vb: 0,
            clear_shaders: None,
            blit_shaders: [None; 2],
            last_ff_vs: None,
            last_ff_ps: None,
            memo: DrawMemo::default(),
            setup: None,
            vs_tex_bound: false,
            temp_buffers: Vec::new(),
            last_points: (false, false),
            pretransformed: false,
            streaming: [None, None],
        }
    }

    // ---------------------------------------------------------------- state setters

    pub fn set_render_state(&mut self, state: u32, value: u32) {
        let Some(slot) = self.rs.get_mut(state as usize) else {
            return;
        };
        if *slot == value {
            return;
        }
        *slot = value;
        let s = state as usize;
        use d3drs::*;
        match s {
            ALPHABLENDENABLE
            | SRCBLEND
            | DESTBLEND
            | BLENDOP
            | SEPARATEALPHABLENDENABLE
            | SRCBLENDALPHA
            | DESTBLENDALPHA
            | BLENDOPALPHA
            | COLORWRITEENABLE
            | COLORWRITEENABLE1
            | COLORWRITEENABLE2
            | COLORWRITEENABLE3
            | BLENDFACTOR => {
                self.dirty.blend = true;
                return;
            }
            // the blend state's sample mask (multisampled passes, VMMATE_D3D9_MSAA)
            MULTISAMPLEMASK if super::msaa_on() => {
                self.dirty.blend = true;
                return;
            }
            FILLMODE
            | CULLMODE
            | DEPTHBIAS
            | SLOPESCALEDEPTHBIAS
            | SCISSORTESTENABLE
            | MULTISAMPLEANTIALIAS
            | ANTIALIASEDLINEENABLE => {
                self.dirty.raster = true;
                return;
            }
            ZENABLE | ZWRITEENABLE | ZFUNC | STENCILENABLE | STENCILFAIL | STENCILZFAIL
            | STENCILPASS | STENCILFUNC | STENCILREF | STENCILMASK | STENCILWRITEMASK
            | TWOSIDEDSTENCILMODE | CCW_STENCILFAIL | CCW_STENCILZFAIL | CCW_STENCILPASS
            | CCW_STENCILFUNC => {
                self.dirty.depth = true;
                return;
            }
            _ => {}
        }
        if matches!(
            s,
            CLIPPLANEENABLE | POINTSIZE | POINTSIZE_MIN | POINTSIZE_MAX
        ) {
            self.dirty.vs_consts = true;
        }
        if s == SRGBWRITEENABLE {
            self.dirty.targets = true;
            self.dirty.blend = true;
        }
        self.dirty.ps_consts = true;
        self.dirty.ff_vs = true;
        self.dirty.ff_ps = true;
    }

    pub fn set_stage_state(&mut self, stage: u32, ty: u32, value: u32) {
        if let Some(s) = self.tss.get_mut(stage as usize)
            && let Some(v) = s.get_mut(ty as usize)
        {
            *v = value;
            self.dirty.ff_vs = true;
            self.dirty.ff_ps = true;
            self.dirty.ps_consts = true;
        }
    }

    pub fn set_sampler_state(&mut self, sampler: u32, ty: u32, value: u32) {
        if let Some(slot) = sampler_slot(sampler)
            && let Some(v) = self.ss[slot].get_mut(ty as usize)
            && *v != value
        {
            *v = value;
            self.dirty.samplers = true;
        }
    }

    pub fn set_transform(&mut self, state: u32, m: Matrix) {
        match state {
            ts::VIEW => self.view = m,
            ts::PROJECTION => {
                self.proj = m;
                // the fixed-function pixel key's w-fog follows the projection
                self.dirty.ff_ps = true;
            }
            16..=23 => self.tex_matrix[(state - 16) as usize] = m,
            256..=511 => self.world[(state - 256) as usize] = m,
            _ => return,
        }
        self.dirty.ff_vs = true;
        // the fixed function's clip planes are converted with the transforms
        if self.rs[d3drs::CLIPPLANEENABLE] != 0 {
            self.dirty.vs_consts = true;
        }
    }

    /// SetClipPlane changed a plane (re-sent with the vertex constants).
    pub fn clip_planes_changed(&mut self) {
        self.dirty.vs_consts = true;
    }

    /// Bytes of the all-zero vertex buffer (constant inputs; streams without a buffer).
    const ZERO_VB_BYTES: u32 = 4096;

    /// The vertex CB_VMM buffer: the half-pixel fixup and the user clip planes in clip
    /// space (`world`: the fixed function's planes are in world space, converted with
    /// the inverse of world * view * projection).
    fn vs_vmm(&self, world: bool) -> [[f32; 4]; abi::vs_vmm::SIZE as usize] {
        let v = self.viewport;
        let mut c = [[0.0f32; 4]; abi::vs_vmm::SIZE as usize];
        c[abi::vs_vmm::POS_FIXUP as usize] = [
            1.0 / v.width.max(1) as f32,
            -1.0 / v.height.max(1) as f32,
            0.0,
            0.0,
        ];
        let mask = self.rs[d3drs::CLIPPLANEENABLE];
        let inv = if world && mask != 0 {
            invert(&mul(&mul(&self.world[0], &self.view), &self.proj))
        } else {
            None
        };
        for (i, p) in self.clip_planes.iter().enumerate() {
            let plane = if mask & (1 << i) == 0 {
                [0.0, 0.0, 0.0, 1.0]
            } else if let Some(m) = &inv {
                // plane' = M^-1 * plane (row-vector positions: p_clip = p_world * M)
                std::array::from_fn(|r| (0..4).map(|k| m[r][k] * p[k]).sum())
            } else {
                *p
            };
            c[abi::vs_vmm::CLIP_PLANES as usize + i] = plane;
        }
        {
            use d3drs::*;
            let f = |s: usize| f32::from_bits(self.rs[s]);
            c[abi::vs_vmm::POINT_SIZE as usize] = [
                f(POINTSIZE),
                f(POINTSIZE_MIN),
                // CP-1b: the lower of POINTSIZE_MAX and the advertised MaxPointSize
                f(POINTSIZE_MAX).min(ff::max_point_size(caps9())),
                0.0,
            ];
        }
        c
    }

    pub fn transform(&self, state: u32) -> Option<Matrix> {
        Some(match state {
            ts::VIEW => self.view,
            ts::PROJECTION => self.proj,
            16..=23 => self.tex_matrix[(state - 16) as usize],
            256..=511 => self.world[(state - 256) as usize],
            0..=511 => IDENTITY,
            _ => return None,
        })
    }

    pub fn set_material(&mut self, m: Material9) {
        self.material = m;
        self.dirty.ff_vs = true;
    }

    pub fn set_light(&mut self, i: u32, l: Light9) -> Hr<()> {
        let i = i as usize;
        if i > 4096 {
            return Err(D3DERR_INVALIDCALL);
        }
        if self.lights.len() <= i {
            self.lights.resize(i + 1, None);
            self.light_enabled.resize(i + 1, false);
        }
        self.lights[i] = Some(l);
        self.dirty.ff_vs = true;
        Ok(())
    }

    /// Forgets light `i` (a state block restoring a light that did not exist).
    pub fn remove_light(&mut self, i: u32) {
        let i = i as usize;
        if let Some(l) = self.lights.get_mut(i) {
            *l = None;
        }
        if let Some(e) = self.light_enabled.get_mut(i) {
            *e = false;
        }
        self.dirty.ff_vs = true;
    }

    pub fn light_enable(&mut self, i: u32, on: bool) -> Hr<()> {
        let i = i as usize;
        if i > 4096 {
            return Err(D3DERR_INVALIDCALL);
        }
        if self.lights.len() <= i {
            self.lights.resize(i + 1, None);
            self.light_enabled.resize(i + 1, false);
        }
        if self.lights[i].is_none() {
            // D3D9: enabling an unset light gives it the default (white directional, +z)
            self.lights[i] = Some(Light9 {
                ty: 3,
                diffuse: [1.0, 1.0, 1.0, 0.0],
                direction: [0.0, 0.0, 1.0],
                ..Default::default()
            });
        }
        self.light_enabled[i] = on;
        self.dirty.ff_vs = true;
        Ok(())
    }

    pub fn set_viewport(&mut self, v: Viewport9) {
        self.viewport = v;
        self.dirty.viewport = true;
        // the depth bias depends on the depth range (see the rasterizer state)
        self.dirty.raster = true;
        self.dirty.vs_consts = true;
        self.dirty.ff_vs = true;
    }

    pub fn set_scissor(&mut self, r: [i32; 4]) {
        self.scissor = r;
        self.dirty.scissor = true;
    }

    pub fn set_vs_f(&mut self, start: u32, data: &[[f32; 4]]) -> Hr<()> {
        put(&mut self.vs_f, start, data)?;
        self.dirty.vs_consts = true;
        Ok(())
    }
    pub fn set_ps_f(&mut self, start: u32, data: &[[f32; 4]]) -> Hr<()> {
        put(&mut self.ps_f, start, data)?;
        self.dirty.ps_consts = true;
        Ok(())
    }
    pub fn set_vs_i(&mut self, start: u32, data: &[[i32; 4]]) -> Hr<()> {
        put(&mut self.vs_i, start, data)?;
        self.dirty.vs_consts = true;
        Ok(())
    }
    pub fn set_ps_i(&mut self, start: u32, data: &[[i32; 4]]) -> Hr<()> {
        put(&mut self.ps_i, start, data)?;
        self.dirty.ps_consts = true;
        Ok(())
    }
    pub fn set_vs_b(&mut self, start: u32, data: &[u32]) -> Hr<()> {
        put(&mut self.vs_b, start, data)?;
        self.dirty.vs_consts = true;
        Ok(())
    }
    pub fn set_ps_b(&mut self, start: u32, data: &[u32]) -> Hr<()> {
        put(&mut self.ps_b, start, data)?;
        self.dirty.ps_consts = true;
        Ok(())
    }

    pub fn set_vertex_shader(&mut self, s: Option<Arc<Shader9>>) {
        self.vs = s;
        self.dirty.vs_consts = true;
        self.dirty.ff_vs = true;
        // the fixed-function pixel key's fog depends on the vertex shader's version
        self.dirty.ff_ps = true;
    }

    pub fn set_pixel_shader(&mut self, s: Option<Arc<Shader9>>) {
        self.ps = s;
        self.dirty.ps_consts = true;
        self.dirty.ff_ps = true;
    }

    pub fn set_texture(&mut self, sampler: u32, t: Option<Arc<Image>>) {
        if let Some(slot) = sampler_slot(sampler) {
            let before = (self.texture_dim(slot), self.fill_mask());
            let class = self.ps_key_class(slot);
            let same = match (&self.textures[slot], &t) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            self.textures[slot] = t;
            if !same {
                self.dirty.textures = true;
            }
            // fixed-function keys depend on the bound dimension and missing channels only
            if (self.texture_dim(slot), self.fill_mask()) != before {
                self.dirty.ff_ps = true;
                self.dirty.ff_vs = true;
            }
            if self.ps_key_class(slot) != class {
                self.dirty.ps_key = true;
            }
        }
    }

    /// SetFVF (d3d9-tables.md section Q) outside a recording: FV-6, a code makes FV-2's (or FV-3's)
    /// declaration current and GetFVF returns the code as given; FV-3a, code 0 makes a
    /// declaration with no elements current and GetFVF returns 0, as FV-3's 0x4000 and 0x4004 to
    /// 0x400E alone do with their code, so a draw fetches nothing.
    pub fn set_fvf(&mut self, fvf: u32) {
        if self.fvf_decls.len() >= FVF_DECLS_MAX && !self.fvf_decls.contains_key(&fvf) {
            self.fvf_decls.clear();
        }
        let d = self
            .fvf_decls
            .entry(fvf)
            .or_insert_with(|| {
                Arc::new(Decl9 {
                    from_fvf: true,
                    ..Decl9::new(fvf::from_fvf(fvf), fvf)
                })
            })
            .clone();
        self.decl = Some(d);
        // the fixed-function pixel key depends on the vertex inputs too
        self.dirty.ff_vs = true;
        self.dirty.ff_ps = true;
    }

    pub fn set_decl(&mut self, d: Option<Arc<Decl9>>) {
        self.decl = d;
        self.dirty.ff_vs = true;
        self.dirty.ff_ps = true;
    }

    pub fn set_render_target(&mut self, i: usize, t: Option<(Arc<Image>, u32)>) {
        if i < 4 {
            self.rts[i] = t;
            self.dirty.targets = true;
            self.dirty.blend = true;
            // render target 0's sample count decides whether the depth surface is bound
            if super::msaa_on() {
                self.dirty.depth = true;
                self.dirty.raster = true;
            }
        }
    }

    pub fn set_depth_stencil(&mut self, t: Option<(Arc<Image>, u32)>) {
        self.ds = t;
        self.dirty.targets = true;
        self.dirty.depth = true;
        self.dirty.raster = true;
        // the sample mask follows the pass's count, which the depth surface may set
        if super::msaa_on() {
            self.dirty.blend = true;
        }
    }

    /// Everything is re-sent at the next draw (after Reset, or a new recorder state).
    pub fn invalidate(&mut self) {
        self.dirty = Dirty::all();
        self.memo = DrawMemo::default();
        if let Some(s) = self.setup.as_mut() {
            s.valid = false;
        }
    }

    /// D3D9's Reset releases the device's references before it checks for held
    /// resources: textures, streams, indices, declaration, shaders and the render targets
    /// and depth stencil not in `keep_rts` / `keep_ds` (the implicit ones) are unbound,
    /// as the COM layer's bindings are (a refused Reset leaves both sides alike).
    pub fn drop_bindings(&mut self, keep_rts: [bool; 4], keep_ds: bool) {
        self.textures = Default::default();
        self.streams = Default::default();
        self.indices = None;
        self.decl = None;
        self.vs = None;
        self.ps = None;
        for (i, keep) in keep_rts.iter().enumerate() {
            if !keep {
                self.rts[i] = None;
            }
        }
        if !keep_ds {
            self.ds = None;
        }
        // the multisample resolve scratch: the swap chain's size and count may change, and
        // GetFrontBufferData must not return a frame from before the Reset
        self.resolves = [None, None];
        self.invalidate();
    }

    // ---------------------------------------------------------------- draw-time state

    fn apply_targets(&mut self, rec: &mut Recorder) -> bool {
        if !self.dirty.targets {
            return self.rts[0].is_some();
        }
        self.dirty.targets = false;
        let mut rtvs = Vec::with_capacity(4);
        let n = self
            .rts
            .iter()
            .rposition(Option::is_some)
            .map_or(0, |i| i + 1);
        let srgb = self.rs[d3drs::SRGBWRITEENABLE] != 0;
        // one sample count per pass (Metal): render target 0's, else the depth surface's; a target
        // of another count is not bound (draws into a multisampled target with a 1-sample depth
        // surface, depth test off) (Windows; d3d9-tables.md section E).
        let samples = self.pass_samples();
        for t in &self.rts[..n] {
            rtvs.push(match t {
                Some((img, _)) if img.samples != samples && img.id != 0 => Target::default(),
                Some((img, sub)) if srgb => img.srgb_target(rec, *sub),
                Some((img, sub)) => img.target(rec, *sub),
                None => Target::default(),
            });
        }
        let ds = self.pass_ds().map(|(img, sub)| img.target(rec, *sub));
        rec.set_render_targets(&rtvs, ds);
        self.rts[0].is_some()
    }

    /// The sample count of the pass the bound targets make: render target 0's, else (no
    /// render target 0, or an attachment-less 'NULL' one) the depth surface's; 1 when
    /// neither is bound.
    pub fn pass_samples(&self) -> u32 {
        self.rts[0]
            .as_ref()
            .filter(|(img, _)| img.id != 0)
            .or(self.ds.as_ref())
            .map_or(1, |(img, _)| img.samples)
    }

    /// The depth surface the pass binds: the bound one, unless its sample count is not the
    /// pass's ([`Core::pass_samples`]).
    fn pass_ds(&self) -> Option<&(Arc<Image>, u32)> {
        let samples = self.pass_samples();
        self.ds.as_ref().filter(|(img, _)| img.samples == samples)
    }

    fn x8_targets(&self) -> [bool; 4] {
        std::array::from_fn(|i| {
            self.rts[i]
                .as_ref()
                .is_some_and(|(img, _)| img.fmt.x_alpha())
        })
    }

    fn apply_fixed_states(&mut self, rec: &mut Recorder) {
        let rs = &self.rs;
        if self.dirty.blend {
            self.dirty.blend = false;
            let x8 = self.x8_targets();
            use d3drs::*;
            let key = [
                rs[ALPHABLENDENABLE],
                rs[SRCBLEND],
                rs[DESTBLEND],
                rs[BLENDOP],
                rs[SEPARATEALPHABLENDENABLE],
                rs[SRCBLENDALPHA],
                rs[DESTBLENDALPHA],
                rs[BLENDOPALPHA],
                rs[COLORWRITEENABLE],
                rs[COLORWRITEENABLE1],
                rs[COLORWRITEENABLE2],
                rs[COLORWRITEENABLE3],
                x8.iter().enumerate().map(|(i, x)| u32::from(*x) << i).sum(),
                0,
            ];
            let id = match self.blend_cache.get(&key) {
                Some(id) => *id,
                None => {
                    let id = rec.create_blend_state(rs::blend_desc(rs, x8));
                    self.blend_cache.insert(key, id);
                    self.stats.state_objects += 1;
                    id
                }
            };
            // D3DRS_MULTISAMPLEMASK: the pass's samples a draw writes (multisampled only;
            // D3D9 ignores it for D3DMULTISAMPLE_NONMASKABLE surfaces)
            let maskable = self.rts[0]
                .as_ref()
                .filter(|(img, _)| img.id != 0)
                .or(self.ds.as_ref())
                .is_some_and(|(img, _)| img.samples > 1 && img.ms.0 != 1);
            let mask = if maskable {
                rs[MULTISAMPLEMASK]
            } else {
                u32::MAX
            };
            rec.set_blend_state(id, rs::d3dcolor(rs[BLENDFACTOR]), mask);
        }
        let (depth, stencil, bits) = match self.pass_ds() {
            Some((img, _)) => (
                true,
                img.fmt.stencil,
                if img.fmt.block_bytes == 2 { 16 } else { 24 },
            ),
            None => (false, false, 24),
        };
        if self.dirty.raster {
            self.dirty.raster = false;
            use d3drs::*;
            // The executor divides the constant depth bias by the viewport's depth range.
            // An app's MinZ == MaxZ viewport is drawn with D3D9's minimum range (0.001,
            // rs::viewport_depth_range), which the app's bias must not be scaled up by.
            let mut rs = *rs;
            let v = self.viewport;
            let (lo, hi) = rs::viewport_depth_range(v.min_z, v.max_z);
            if (v.max_z - v.min_z).abs() <= f32::EPSILON && hi - lo > f32::EPSILON {
                rs[DEPTHBIAS] = (f32::from_bits(rs[DEPTHBIAS]) * (hi - lo)).to_bits();
            }
            let rs = &rs;
            let key = [
                rs[FILLMODE],
                rs[CULLMODE],
                rs[DEPTHBIAS],
                rs[SLOPESCALEDEPTHBIAS],
                u32::from(self.pretransformed),
                rs[SCISSORTESTENABLE],
                rs[MULTISAMPLEANTIALIAS],
                rs[ANTIALIASEDLINEENABLE],
                bits,
            ];
            let id = match self.raster_cache.get(&key) {
                Some(id) => *id,
                None => {
                    let mut desc = rs::rasterizer_desc(rs, bits);
                    // pretransformed (XYZRHW) vertices are not clipped against the near and far
                    // planes, others are (Windows; d3d9-tables.md section S).
                    desc.depth_clip = !self.pretransformed;
                    let id = rec.create_rasterizer_state(desc);
                    self.raster_cache.insert(key, id);
                    self.stats.state_objects += 1;
                    id
                }
            };
            rec.set_rasterizer_state(id);
        }
        if self.dirty.depth {
            self.dirty.depth = false;
            use d3drs::*;
            let key = [
                rs[ZENABLE],
                rs[ZWRITEENABLE],
                rs[ZFUNC],
                rs[STENCILENABLE],
                rs[STENCILFAIL],
                rs[STENCILZFAIL],
                rs[STENCILPASS],
                rs[STENCILFUNC],
                rs[STENCILMASK] & 0xff,
                rs[STENCILWRITEMASK] & 0xff,
                rs[TWOSIDEDSTENCILMODE],
                rs[CCW_STENCILFAIL],
                rs[CCW_STENCILZFAIL],
                rs[CCW_STENCILPASS],
                rs[CCW_STENCILFUNC],
                u32::from(depth) | u32::from(stencil) << 1,
            ];
            let id = match self.depth_cache.get(&key) {
                Some(id) => *id,
                None => {
                    let id =
                        rec.create_depth_stencil_state(rs::depth_stencil_desc(rs, depth, stencil));
                    self.depth_cache.insert(key, id);
                    self.stats.state_objects += 1;
                    id
                }
            };
            rec.set_depth_stencil_state(id, rs[STENCILREF] & 0xff);
        }
        if self.dirty.viewport {
            self.dirty.viewport = false;
            let v = self.viewport;
            let (min_depth, max_depth) = rs::viewport_depth_range(v.min_z, v.max_z);
            rec.set_viewports(&[Viewport {
                x: v.x as f32,
                y: v.y as f32,
                width: v.width as f32,
                height: v.height as f32,
                min_depth,
                max_depth,
            }]);
        }
        if self.dirty.scissor {
            self.dirty.scissor = false;
            let s = self.scissor;
            rec.set_scissors(&[Rect {
                left: s[0],
                top: s[1],
                right: s[2],
                bottom: s[3],
            }]);
        }
    }

    /// Slot `slot`'s part of [`PsVariant::shadow`] and [`PsVariant::replicate`].
    fn ps_key_class(&self, slot: usize) -> (bool, bool) {
        self.textures[slot].as_ref().map_or((false, false), |t| {
            (
                t.kind == ImageKind::Texture && shadow_format(t.d3dfmt),
                vmmate_d3d9::format::replicates(t.d3dfmt),
            )
        })
    }

    /// Samplers 0..7 bound to a 2D depth texture (shadow-map lookups, see
    /// [`PsVariant::shadow`]).
    fn shadow_samplers(&self) -> u8 {
        (0..8).fold(0, |m, i| match &self.textures[i] {
            Some(t) if t.kind == ImageKind::Texture && shadow_format(t.d3dfmt) => m | 1 << i,
            _ => m,
        })
    }

    /// Samplers 0..7 for [`PsVariant::replicate`] (d3d9-tables-o.md OF-11).
    fn replicate_samplers(&self) -> u8 {
        (0..8).fold(0, |m, i| match &self.textures[i] {
            Some(t) if vmmate_d3d9::format::replicates(t.d3dfmt) => m | 1 << i,
            _ => m,
        })
    }

    /// The depth table fog reads, as [`PsVariant`]'s `(fog_w, fog_z)`: the pixel's w under a
    /// perspective projection, with any vertex processing (docs/specs/d3d9-tables.md FG-7a);
    /// else the device z (FG-7b), from the clip z and w the fixed-function and vs_1/2 vertex
    /// shaders write to FOG0, so a z outside 0 to 1 fogs unclamped (FG-7c), or after a vs_3_0
    /// shader the pixel's z.
    pub(crate) fn fog_depth(&self, fog: Fog, legacy_vs: bool) -> (bool, bool) {
        let w = ff::fog_w(fog, &self.proj);
        let table = matches!(fog, Fog::Linear | Fog::Exp | Fog::Exp2);
        (w, table && legacy_vs && !w)
    }

    /// Missing channels the bound textures read as 1.0 (two bits per pixel sampler
    /// 0..15, see `vmmate_d3d9::format::one_filled`; the fixed function uses 0..7).
    fn fill_mask(&self) -> u32 {
        (0..16).fold(0, |m, i| match &self.textures[i] {
            Some(t) => m | u32::from(vmmate_d3d9::format::one_filled(t.d3dfmt)) << (2 * i),
            None => m,
        })
    }

    fn sampler(&mut self, rec: &mut Recorder, slot: usize, shadow: bool) -> u32 {
        let ss = self.ss[slot];
        let memo = draw_memo();
        if memo
            && let Some((s, sh, id)) = self.memo.samplers[slot]
            && sh == shadow
            && s == ss
        {
            return id;
        }
        if let Some(id) = self.sampler_cache.get(&(ss, shadow)).copied() {
            if memo {
                self.memo.samplers[slot] = Some((ss, shadow, id));
            }
            return id;
        }
        let mut desc = rs::sampler_desc(&ss);
        if shadow {
            desc.filter |= 0x80; // D3D11_FILTER_COMPARISON_*
            desc.comparison = 4; // LESS_EQUAL
        }
        let id = rec.create_sampler(desc);
        self.sampler_cache.insert((ss, shadow), id);
        self.stats.state_objects += 1;
        if memo {
            self.memo.samplers[slot] = Some((ss, shadow, id));
        }
        id
    }

    fn texture_dim(&self, slot: usize) -> SamplerDim {
        match &self.textures[slot] {
            None => SamplerDim::None,
            Some(t) => match t.kind {
                ImageKind::Cube => SamplerDim::Cube,
                ImageKind::Volume => SamplerDim::Volume,
                _ => SamplerDim::Tex2D,
            },
        }
    }

    /// FG-6d: vertex fog beside a vs_3_0 shader without a fog output (software vertex
    /// processing pairs it with any pixel stage) reads f = 0, the zero the shader writes to an
    /// added FOG0 among its `extra` outputs.
    pub(crate) fn fg6d_fog_output(&self, ps_sm3: bool, vs: &ShaderInfo, extra: &mut Vec<Semantic>) {
        let fog0 = Semantic::new(abi::usage::FOG, 0);
        if vs.major >= 3
            && self.fog(ps_sm3) == Fog::Vertex
            && !vs.varyings.contains(&fog0)
            && !extra.contains(&fog0)
        {
            extra.push(fog0);
        }
    }

    /// The fog of a draw (docs/specs/d3d9-tables.md section M): none with FOGENABLE off (FG-2)
    /// or after a ps_3_0 shader (FG-8); else FOGTABLEMODE's pixel fog (FG-7), which wins over
    /// vertex fog (FG-5), or vertex fog (FG-6).
    pub(crate) fn fog(&self, ps_sm3: bool) -> Fog {
        if self.rs[d3drs::FOGENABLE] == 0 || ps_sm3 {
            return Fog::None;
        }
        ff::table_mode(&self.rs).unwrap_or(Fog::Vertex)
    }

    pub(crate) fn ps_vmm(&self) -> [[f32; 4]; abi::ps_vmm::SIZE as usize] {
        use d3drs::*;
        let mut c = [[0.0f32; 4]; abi::ps_vmm::SIZE as usize];
        c[abi::ps_vmm::ALPHA_REF as usize][0] = (self.rs[ALPHAREF] & 0xff) as f32 / 255.0;
        // FG-4: FOGCOLOR's alpha is ignored (the fog reads red, green and blue only)
        c[abi::ps_vmm::FOG_COLOR as usize] = ff::d3d::color(self.rs[FOGCOLOR]);
        c[abi::ps_vmm::FOG_PARAMS as usize] = ff::fog_params(&self.rs);
        c
    }

    /// The vertex constants of a draw (`vs_info`: the application's shader; None: fixed function).
    fn upload_vs_consts(&self, rec: &mut Recorder, vs_info: Option<&ShaderInfo>) {
        let vmm = self.vs_vmm(vs_info.is_none());
        rec.set_constant_bytes(ShaderStage::Vertex, abi::CB_VMM, as_bytes(&vmm));
        if let Some(info) = vs_info {
            let n = info.float_constants.min(abi::VS_FLOAT_CONSTANTS) as usize;
            rec.set_constant_bytes_with(ShaderStage::Vertex, abi::CB_FLOAT, |v| {
                put_float_constants(v, &self.vs_f[..n], &info.defs)
            });
            if info.int_bool {
                rec.set_constant_bytes(
                    ShaderStage::Vertex,
                    abi::CB_INTBOOL,
                    &int_bool_bytes(&self.vs_i, &self.vs_b),
                );
            }
        }
    }

    /// The pixel constants of a draw with the application's pixel shader `info`.
    fn upload_ps_consts(&self, rec: &mut Recorder, info: &ShaderInfo) {
        let n = info.float_constants.min(abi::PS_FLOAT_CONSTANTS) as usize;
        rec.set_constant_bytes_with(ShaderStage::Pixel, abi::CB_FLOAT, |v| {
            put_float_constants(v, &self.ps_f[..n], &info.defs)
        });
        if info.int_bool {
            rec.set_constant_bytes(
                ShaderStage::Pixel,
                abi::CB_INTBOOL,
                &int_bool_bytes(&self.ps_i, &self.ps_b),
            );
        }
        let mut m = self.ps_vmm();
        // what ff::ps_constants reads, without building the fixed function's other inputs
        ff::ps_stage_constants(&self.rs, &self.tss, &mut m);
        rec.set_constant_bytes(ShaderStage::Pixel, abi::CB_VMM, as_bytes(&m));
    }

    /// Whether the last draw's setup holds for a draw of `pt` with `decl` ([`draw_replay`]):
    /// nothing it was made from changed (`targets`: the targets were rebound for this draw).
    /// Textures, sampler states and stream buffers or offsets may differ: the replay rebinds
    /// those, the variants and the input layout stay (the streams' strides, frequencies and which
    /// are bound are the same, and none is in system memory).
    fn replayable(&self, pt: u32, decl: &Arc<Decl9>, targets: bool) -> bool {
        let Some(s) = self.setup.as_deref() else {
            return false;
        };
        let d = &self.dirty;
        s.valid
            && s.pt == pt
            && !targets
            && !(d.ff_vs || d.ff_ps || d.ps_key)
            && (s.ps_info.is_some() || !d.ps_consts)
            && s.decl.as_ref().is_some_and(|x| Arc::ptr_eq(x, decl))
            && same_shader(&s.vs, &self.vs)
            && same_shader(&s.ps, &self.ps)
            && s.stream_freq == self.stream_freq
            && s.streams.iter().zip(&self.streams).all(|(a, b)| {
                a.stride == b.stride
                    && a.buffer.is_some() == b.buffer.is_some()
                    && b.buffer.as_ref().is_none_or(|x| x.id != 0)
            })
    }

    /// Binds the last draw's setup again, in the order [`Core::prepare`] binds it, with the
    /// constants that changed.
    fn replay(&mut self, rec: &mut Recorder) {
        let Some(mut s) = self.setup.take() else {
            return;
        };
        let same_streams = s.streams.iter().zip(&self.streams).all(|(a, b)| {
            a.offset == b.offset
                && match (&a.buffer, &b.buffer) {
                    (Some(x), Some(y)) => Arc::ptr_eq(x, y),
                    _ => true,
                }
        });
        if !same_streams {
            // as the full path binds them with no rebase: the buffer's id at the stream's offset
            // (a stride-0 stream's placeholder stride and the zero buffer's slots stay)
            for (i, st) in self.streams.iter().enumerate() {
                if let Some(b) = &st.buffer
                    && i != fvf::ZERO_SLOT as usize
                {
                    s.vbs[i].buffer = b.id;
                    s.vbs[i].offset = st.offset;
                }
            }
            s.streams = self.streams.clone();
        }
        rec.set_shader(ShaderStage::Vertex, s.vs_id);
        rec.set_input_layout(s.layout);
        rec.set_vertex_buffers(0, &s.vbs);
        if self.dirty.vs_consts {
            self.upload_vs_consts(rec, s.vs_info.as_deref());
        }
        rec.set_shader(ShaderStage::Pixel, s.ps_id);
        if self.dirty.ps_consts
            && let Some(info) = &s.ps_info
        {
            self.upload_ps_consts(rec, info);
        }
        if self.dirty.textures || self.dirty.samplers {
            for i in (0..16).filter(|i| s.sampled & (1 << i) != 0) {
                (s.views[i], s.samplers[i]) =
                    self.texture_binding(rec, i, s.shadow & (1 << i) != 0);
            }
        } else {
            for i in (0..16).filter(|i| s.sampled & (1 << i) != 0 && s.views[*i] != 0) {
                if let Some(t) = &self.textures[i]
                    && t.autogen
                    && t.mips_dirty.swap(false, Ordering::Relaxed)
                {
                    rec.generate_mips(t.srv);
                }
            }
        }
        rec.set_shader_resources(ShaderStage::Pixel, 0, &s.views);
        rec.set_samplers(ShaderStage::Pixel, 0, &s.samplers);
        self.setup = Some(s);
        self.draw_done();
    }

    /// Pixel slot `i`'s (view, sampler) for a draw (`shadow`: the shader compares with it).
    fn texture_binding(&mut self, rec: &mut Recorder, i: usize, shadow: bool) -> (u32, u32) {
        let mut view = 0;
        if let Some(t) = &self.textures[i] {
            // a depth texture still bound as the depth buffer is not sampled (a
            // feedback loop: undefined in D3D9, a hazard on Metal): the slot reads
            // zeros, and the executor drops a draw that compares with it
            if self.ds.as_ref().is_some_and(|(d, _)| Arc::ptr_eq(d, t)) {
                log("d3d9: a depth texture sampled while it is the depth buffer: unbound");
                return (0, self.sampler(rec, i, false));
            }
            view = if self.ss[i][d3dsamp::SRGBTEXTURE] != 0 {
                t.srgb_srv(rec)
            } else {
                t.srv
            };
            if t.autogen && t.mips_dirty.swap(false, Ordering::Relaxed) {
                rec.generate_mips(t.srv);
            }
        }
        (view, self.sampler(rec, i, shadow))
    }

    /// A draw's state went out: the marks clear, and the targets are written by it.
    fn draw_done(&mut self) {
        self.dirty.vs_consts = false;
        self.dirty.ps_consts = false;
        self.dirty.ff_vs = false;
        self.dirty.ff_ps = false;
        self.dirty.ps_key = false;
        self.dirty.textures = false;
        self.dirty.samplers = false;
        for (img, sub) in self.rts.iter().flatten() {
            img.gpu_wrote(*sub);
            img.touched(*sub);
        }
        self.depth_written();
    }

    /// Prepares state for a draw of D3DPRIMITIVETYPE `pt` that fetches `fetch`, with `up` as
    /// stream 0's (bytes, stride) for a pointer draw: the vertex index the draw starts from
    /// is lowered by the returned amount (K-14 rebases its uploads); None = skip it.
    fn prepare(
        &mut self,
        rec: &mut Recorder,
        pt: u32,
        up: Option<(&[u8], u32)>,
        fetch: Fetch,
    ) -> Option<u32> {
        let up_stride = up.map(|(_, stride)| stride);
        self.graveyard.drain(rec);
        let targets = self.dirty.targets;
        if !self.apply_targets(rec) {
            return None;
        }
        let decl = self.decl.clone()?;
        let topology = fvf::topology(pt)?;
        rec.set_topology(topology);
        // point lists write PSIZE and may be sprites: other shader variants
        let points = pt == 1;
        let sprite = points && self.rs[d3drs::POINTSPRITEENABLE] != 0;
        if (points, sprite) != self.last_points {
            self.last_points = (points, sprite);
            self.dirty.ff_vs = true;
            self.dirty.ff_ps = true;
        }
        let pretransformed = decl
            .elements
            .iter()
            .any(|e| e.usage == abi::usage::POSITIONT);
        if pretransformed != self.pretransformed {
            self.pretransformed = pretransformed;
            self.dirty.raster = true;
        }
        self.apply_fixed_states(rec);
        let replay = draw_replay() && up.is_none();
        if replay && self.replayable(pt, &decl, targets) {
            self.replay(rec);
            return Some(0);
        }
        if let Some(s) = self.setup.as_mut() {
            s.valid = false;
        }
        let alpha_test = if self.rs[d3drs::ALPHATESTENABLE] != 0 {
            self.rs[d3drs::ALPHAFUNC].clamp(1, 8) as u8
        } else {
            0
        };
        let tex_dims: [SamplerDim; 8] = std::array::from_fn(|i| self.texture_dim(i));
        // ---- vertex shader
        let app_vs = self.vs.clone().filter(|_| !pretransformed);
        let ps_sm3 = self.ps.as_ref().is_some_and(|p| p.info.major >= 3);
        let memo = draw_memo();
        let memo_vs = if memo { self.memo.vs.take() } else { None }.filter(|m| {
            !self.dirty.ff_vs
                && app_vs.as_ref().is_some_and(|vs| Arc::ptr_eq(&m.vs, vs))
                && Arc::ptr_eq(&m.decl, &decl)
                && same_shader(&m.ps, &self.ps)
        });
        let picked = memo_vs.map(|m| {
            let x = (m.id, m.dxbc.clone(), m.info.clone());
            self.memo.vs = Some(m);
            x
        });
        let (vs_id, vs_dxbc, ff_inputs, vs_info) = match (&app_vs, picked) {
            (Some(_), Some((id, dxbc, info))) => (id, dxbc, None, Some(info)),
            (Some(vs), None) => {
                let mut variant = VsVariant {
                    clip_planes: ff::clip_plane_count(self.rs[d3drs::CLIPPLANEENABLE]),
                    ..VsVariant::default()
                };
                // integer elements (UBYTE4 bone indices, SHORT2/4 compressed data: Source's
                // models): the layout fetches integers, the shader converts them; with the
                // caps the packed UDEC3/DEC3N words too
                let mut packed = PackedInputs::default();
                for (sem, reg) in &vs.info.inputs {
                    let ty = decl
                        .elements
                        .iter()
                        .find(|e| e.semantic() == *sem)
                        .map(|e| e.ty);
                    if *reg < 16 {
                        match ty.and_then(fvf::int_kind) {
                            Some(true) => variant.sint_inputs |= 1 << reg,
                            Some(false) => variant.uint_inputs |= 1 << reg,
                            None => {}
                        }
                        match ty.and_then(fvf::packed_kind).filter(|_| caps9()) {
                            Some(true) => packed.dec3n |= 1 << reg,
                            Some(false) => packed.udec3 |= 1 << reg,
                            None => {}
                        }
                    }
                }
                if vs.info.major >= 3
                    && let Some(ps) = &self.ps
                {
                    variant.extra_outputs = ps
                        .info
                        .varyings
                        .iter()
                        .filter(|s| !vs.info.varyings.contains(s))
                        .copied()
                        .collect();
                }
                self.fg6d_fog_output(ps_sm3, &vs.info, &mut variant.extra_outputs);
                let Some((id, dxbc, info)) = vs.vs_variant(rec, &variant, packed) else {
                    self.stats.skipped_draws += 1;
                    return None;
                };
                if memo {
                    self.memo.vs = Some(VsMemo {
                        vs: vs.clone(),
                        decl: decl.clone(),
                        ps: self.ps.clone(),
                        id,
                        dxbc: dxbc.clone(),
                        info: info.clone(),
                    });
                }
                (id, dxbc, None, Some(info))
            }
            (None, _) if !self.dirty.ff_vs && self.last_ff_vs.is_some() => {
                let (id, dxbc, inputs) = self.last_ff_vs.clone().unwrap_or_default();
                (id, dxbc, Some(inputs), None)
            }
            (None, _) => {
                let (key, consts) = {
                    let inputs = FfOwned::new(self, &decl, tex_dims);
                    let v = inputs.view();
                    let consts = Some(ff::vs_constants(&v));
                    let mut key = ff::vs_key(&v);
                    key.points = points;
                    key.psize_input = points && v.vertex.psize;
                    (key, consts)
                };
                let (id, dxbc) = match self.ff_vs_cache.get(&key) {
                    Some(x) => x.clone(),
                    None => {
                        let dxbc = Arc::new(ff::vs(&key));
                        let id = rec.create_shader(ShaderStage::Vertex, &dxbc);
                        if tracing() {
                            log(&format!("d3d9: fixed-function vertex shader {id}: {key:?}"));
                        }
                        self.ff_vs_cache.insert(key, (id, dxbc.clone()));
                        self.stats.ff_vs_shaders += 1;
                        (id, dxbc)
                    }
                };
                if let Some(c) = consts {
                    rec.set_constant_bytes(ShaderStage::Vertex, abi::CB_FF, as_bytes(&c));
                }
                let inputs: Arc<[(Semantic, u32)]> = key
                    .inputs()
                    .into_iter()
                    .enumerate()
                    .map(|(i, s)| (s, i as u32))
                    .collect();
                self.last_ff_vs = Some((id, dxbc.clone(), inputs.clone()));
                (id, dxbc, Some(inputs), None)
            }
        };
        let vs_inputs: &[(Semantic, u32)] = match (&vs_info, &ff_inputs) {
            (Some(info), _) => &info.inputs,
            (None, Some(inputs)) => inputs,
            (None, None) => &[],
        };
        // the fixed-function shaders read float inputs: an integer element one of their inputs
        // takes is not converted there yet (elements the generated shader does not read draw),
        // except the blend indices, which the shader reads as integers (K-12)
        if app_vs.is_none()
            && let Some(e) = decl.elements.iter().find(|e| {
                fvf::int_kind(e.ty).is_some()
                    && e.usage != abi::usage::BLENDINDICES
                    && vs_inputs.iter().any(|(sem, _)| *sem == e.semantic())
            })
        {
            log(&format!(
                "d3d9: vertex element type {} not supported (fixed function)",
                e.ty
            ));
            self.stats.skipped_draws += 1;
            return None;
        }
        rec.set_shader(ShaderStage::Vertex, vs_id);
        // ---- input layout + vertex buffers
        let steps = self.instance_steps();
        // streams the declaration uses without a buffer read zeros (the zero buffer, as
        // per-instance data); the draw is not dropped (Windows; d3d9-tables.md section S).
        let unbound = decl.elements.iter().fold(0u32, |m, e| {
            let i = usize::from(e.stream);
            if i < 16 && self.streams[i].buffer.is_none() && !(i == 0 && up_stride.is_some()) {
                m | 1 << i
            } else {
                m
            }
        });
        // streams with stride 0 (D3D9: every vertex reads the same element; Metal has no
        // stride 0, the executor's "vertex stride not a nonzero multiple of 4", CS:S
        // 2026-10-20): per-instance data that no instance advances past element 0, bound
        // with a placeholder stride
        let constant = decl.elements.iter().fold(0u32, |m, e| {
            let i = usize::from(e.stream);
            let s = self.streams.get(i);
            if i < 16
                && unbound & (1 << i) == 0
                && s.is_some_and(|s| s.buffer.is_some() && s.stride == 0)
                && !(i == 0 && up_stride.is_some())
            {
                m | 1 << i
            } else {
                m
            }
        });
        let steps_key = steps
            .iter()
            .chain([&unbound, &constant])
            .fold(0xcbf2_9ce4_8422_2325u64, |h, s| {
                (h ^ u64::from(*s)).wrapping_mul(0x100_0000_01b3)
            });
        let key = (decl.serial, vs_id, steps_key);
        let memo_layout = self
            .memo
            .layout
            .filter(|(k, _)| memo && *k == key)
            .map(|(_, id)| id);
        let layout = match memo_layout.or_else(|| self.layout_cache.get(&key).copied()) {
            Some(id) => id,
            None => {
                if let Some(e) = decl.elements.iter().find(|e| {
                    fvf::refused_packed(e, caps9(), app_vs.is_none())
                        && vs_inputs.iter().any(|(sem, _)| *sem == e.semantic())
                }) {
                    log(&format!("d3d9: vertex element type {} not supported", e.ty));
                    self.stats.skipped_draws += 1;
                    return None;
                }
                let (elems, _) = match fvf::input_layout(&decl.elements, vs_inputs) {
                    Ok(x) => x,
                    Err(ty) => {
                        log(&format!("d3d9: vertex element type {ty} not supported"));
                        self.stats.skipped_draws += 1;
                        return None;
                    }
                };
                let wire: Vec<InputElement<'_>> = elems
                    .iter()
                    .map(|e| InputElement {
                        semantic: e.semantic.as_bytes(),
                        semantic_index: e.semantic_index,
                        format: e.format,
                        input_slot: e.slot,
                        aligned_byte_offset: e.offset,
                        per_instance: e.slot == fvf::ZERO_SLOT
                            || (unbound | constant) & (1 << e.slot) != 0
                            || steps.get(e.slot as usize).is_some_and(|s| *s > 0),
                        // every instance reads element 0 of the zero buffer (or of a
                        // stride-0 stream)
                        instance_step_rate: if e.slot == fvf::ZERO_SLOT
                            || (unbound | constant) & (1 << e.slot) != 0
                        {
                            u32::MAX
                        } else {
                            steps.get(e.slot as usize).copied().unwrap_or(0)
                        },
                    })
                    .collect();
                if self.layout_cache.len() >= LAYOUT_CACHE_MAX {
                    // bounded whatever the app does (distinct declarations past
                    // DECL_INTERN_MAX, shaders made per frame): start over; the executor
                    // destroys them at the next drain (bindings keep the bound one alive)
                    self.graveyard
                        .bury(self.layout_cache.drain().map(|(_, id)| id));
                }
                let id = rec.create_input_layout(&wire, &vs_dxbc);
                self.layout_cache.insert(key, id);
                id
            }
        };
        rec.set_input_layout(layout);
        if memo {
            self.memo.layout = Some((key, layout));
        }
        let mut vbs = [VertexBuffer::default(); 16];
        let strides: [u32; 16] = std::array::from_fn(|i| {
            // a stride-0 stream (`constant`) reads only its element 0: the stride is a
            // placeholder covering the stream's elements (Metal: a nonzero multiple of 4)
            if constant & (1 << i) != 0 {
                decl.elements
                    .iter()
                    .filter(|e| usize::from(e.stream) == i)
                    .map(|e| u32::from(e.offset) + fvf::type_size(e.ty))
                    .max()
                    .unwrap_or(4)
                    .next_multiple_of(4)
                    .max(4)
            } else {
                self.streams[i].stride
            }
        });
        // a system-memory (or scratch) buffer has no executor copy: the bytes the draw reads
        // go up with it, as a pointer draw's do (docs/specs/d3d9-tables.md K-14), from its
        // first fetched vertex (per-vertex reads start at vertex 0 then, the other streams'
        // offsets move by as many vertices), in one reservation with the pointer draw's
        // bytes, so that no upload moves the streaming buffer under another
        let sysmem = |s: &Stream| s.buffer.as_ref().is_some_and(|b| b.id == 0);
        let mut ranges = [(0usize, 0usize); 16];
        let mut shift = 0;
        let any_sysmem = self.streams.iter().any(sysmem);
        if any_sysmem {
            let per_vertex = |i: usize| steps[i] == 0 && constant & (1 << i) == 0;
            if self.streams.iter().enumerate().all(|(i, s)| {
                !per_vertex(i)
                    || sysmem(s)
                    || u64::from(s.offset) + u64::from(fetch.first) * u64::from(s.stride)
                        <= u64::from(u32::MAX)
            }) {
                shift = fetch.first;
            }
            // refused (another stream's moved offset would pass u32): no rebase, so each
            // system-memory stream uploads from its offset to the draw's last fetched vertex, at
            // most the whole buffer
            let end = u64::from(fetch.first) + u64::from(fetch.count);
            for (i, r) in ranges.iter_mut().enumerate() {
                let s = &self.streams[i];
                let Some(b) = s.buffer.as_ref().filter(|_| sysmem(s)) else {
                    continue;
                };
                let (o, stride) = (u64::from(s.offset), u64::from(s.stride));
                let (lo, hi) = if constant & (1 << i) != 0 {
                    (o, o + u64::from(strides[i]))
                } else if steps[i] != 0 {
                    let n = fetch.instances.div_ceil(steps[i]);
                    (o, o.saturating_add(u64::from(n).saturating_mul(stride)))
                } else {
                    let first = u64::from(shift).saturating_mul(stride);
                    (
                        o.saturating_add(first),
                        o.saturating_add(end.saturating_mul(stride)),
                    )
                };
                let Ok(d) = b.data.lock() else { continue };
                let len = d.contents().len() as u64;
                let hi = hi.min(len);
                *r = (lo.min(hi) as usize, hi as usize);
            }
        }
        let total = if any_sysmem {
            ranges
                .iter()
                .map(|(lo, hi)| (hi - lo).next_multiple_of(16))
                .sum::<usize>()
        } else {
            0
        } + up.map_or(0, |(bytes, _)| bytes.len().next_multiple_of(16));
        let ring = if total > 0 && rec.supports_buffer_memory() {
            u32::try_from(total)
                .ok()
                .and_then(|t| self.stream_reserve(rec, t, false))
        } else {
            None
        };
        let mut off = 0u32;
        let mut put = |core: &mut Self, rec: &mut Recorder, bytes: &[u8]| match ring {
            Some((id, at, p)) => {
                // SAFETY: the parts' 16-aligned lengths sum to `total`, the bytes `p` holds;
                // `bytes` is the app's buffer or pointer data, not the streaming buffer.
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(off as usize), bytes.len())
                };
                let x = (id, at + off);
                off += (bytes.len() as u32).next_multiple_of(16);
                x
            }
            None => core.draw_buffer(rec, bytes, false),
        };
        if let Some((bytes, stride)) = up {
            let (buffer, offset) = put(self, rec, bytes);
            vbs[0] = VertexBuffer {
                buffer,
                stride,
                offset,
            };
        }
        for i in 0..16 {
            let s = &self.streams[i];
            let Some(b) = s.buffer.as_ref() else {
                continue;
            };
            let (buffer, offset) = if b.id != 0 {
                let by = if steps[i] == 0 && constant & (1 << i) == 0 {
                    shift
                } else {
                    0
                };
                // checked above for a nonzero shift
                (
                    b.id,
                    (u64::from(s.offset) + u64::from(by) * u64::from(s.stride)) as u32,
                )
            } else {
                let (lo, hi) = ranges[i];
                if lo == hi {
                    continue;
                }
                let b = b.clone();
                let Ok(d) = b.data.lock() else { continue };
                put(self, rec, &d.contents()[lo..hi])
            };
            vbs[i] = VertexBuffer {
                buffer,
                stride: strides[i],
                offset,
            };
        }
        if self.zero_vb == 0 {
            self.zero_vb = rec.create_buffer(
                BufferDesc {
                    size: Self::ZERO_VB_BYTES,
                    bind_flags: 1,
                    ..Default::default()
                },
                Some(&[0u8; Self::ZERO_VB_BYTES as usize]),
            );
        }
        for i in (0..16).filter(|i| unbound & (1 << i) != 0) {
            vbs[i] = VertexBuffer {
                buffer: self.zero_vb,
                stride: 16,
                offset: 0,
            };
        }
        vbs[fvf::ZERO_SLOT as usize] = VertexBuffer {
            buffer: self.zero_vb,
            stride: 16,
            offset: 0,
        };
        rec.set_vertex_buffers(0, &vbs);
        // ---- vertex constants
        if self.dirty.vs_consts {
            self.upload_vs_consts(rec, vs_info.as_deref());
        }
        // ---- pixel shader
        // a vs_1/2 or fixed-function vertex shader (writes FOG0.y, see `fog_z`)
        let legacy_vs = vs_info.as_ref().is_none_or(|i| i.major < 3);
        let fog = self.fog(ps_sm3);
        // samplers the translated pixel shader compares with (shadow maps it samples as 2D)
        let mut shadow = 0u8;
        let memo_ps = if memo { self.memo.ps.take() } else { None }.filter(|m| {
            self.ps.as_ref().is_some_and(|ps| Arc::ptr_eq(&m.ps, ps))
                && m.legacy_vs == legacy_vs
                && m.v.fog == fog
        });
        let (ps_textures, ps_id, ps_info): (u32, u32, Option<Arc<ShaderInfo>>) =
            match self.ps.clone() {
                Some(ps) => {
                    let (id, info, v) = match memo_ps {
                        // nothing feeding the variant key changed since the last draw picked it
                        Some(m) if !self.dirty.ff_ps && !self.dirty.ps_key => (m.id, m.info, m.v),
                        stale => {
                            // ps_1_0..1_3 project by the stages' TEXTURETRANSFORMFLAGS (TT-11, TT-12c)
                            let version = Some(ps.program.version());
                            let projected = (0..8).fold(0u8, |m, s| {
                                // (not cube maps: a negative w would flip the direction)
                                if vmmate_d3d9::ff::ps_divides(
                                    version,
                                    self.tss[s][d3dtss::TEXTURETRANSFORMFLAGS],
                                ) && self.texture_dim(s) != SamplerDim::Cube
                                {
                                    m | 1 << s
                                } else {
                                    m
                                }
                            });
                            let (fog_w, fog_z) = self.fog_depth(fog, legacy_vs);
                            let v = PsVariant {
                                fog_w,
                                fog_z,
                                projected,
                                alpha_test,
                                fog,
                                sampler_dims: tex_dims,
                                flat: self.rs[d3drs::SHADEMODE] == 1,
                                point_sprite: sprite,
                                shadow: self.shadow_samplers(),
                                fill: self.fill_mask(),
                                replicate: self.replicate_samplers(),
                            };
                            match stale.filter(|m| m.v == v) {
                                Some(m) => (m.id, m.info, v),
                                None => {
                                    let Some((id, info)) = ps.ps_variant(rec, &v) else {
                                        self.stats.skipped_draws += 1;
                                        return None;
                                    };
                                    (id, info, v)
                                }
                            }
                        }
                    };
                    shadow = (0..8).fold(0u8, |m, i| {
                        if info.samplers[i] == SamplerDim::Tex2D {
                            m | (v.shadow & 1 << i)
                        } else {
                            m
                        }
                    });
                    rec.set_shader(ShaderStage::Pixel, id);
                    if self.dirty.ps_consts {
                        self.upload_ps_consts(rec, &info);
                    }
                    let sampled = (0..16).fold(0u32, |m, i| {
                        if info.samplers[i] != SamplerDim::None {
                            m | 1 << i
                        } else {
                            m
                        }
                    });
                    let keep = info.clone();
                    if memo {
                        self.memo.ps = Some(PsMemo {
                            ps,
                            legacy_vs,
                            v,
                            id,
                            info,
                        });
                    }
                    (sampled, id, Some(keep))
                }
                None if !self.dirty.ff_ps && !self.dirty.ps_consts && self.last_ff_ps.is_some() => {
                    let (id, sampled) = self.last_ff_ps.unwrap_or_default();
                    rec.set_shader(ShaderStage::Pixel, id);
                    (sampled, id, None)
                }
                None => {
                    let (key, consts) = {
                        let inputs = FfOwned::new(self, &decl, tex_dims);
                        let v = inputs.view();
                        let consts = Some(()).map(|_| {
                            let mut m = self.ps_vmm();
                            ff::ps_constants(&v, &mut m);
                            m
                        });
                        let mut key = ff::ps_key(&v, alpha_test, fog);
                        key.point_sprite = sprite;
                        key.fill = self.fill_mask() as u16;
                        key.fog_z = self.fog_depth(fog, legacy_vs).1;
                        (key, consts)
                    };
                    let id = match self.ff_ps_cache.get(&key) {
                        Some(id) => *id,
                        None => {
                            let dxbc = ff::ps(&key);
                            let id = rec.create_shader(ShaderStage::Pixel, &dxbc);
                            if tracing() {
                                log(&format!("d3d9: fixed-function pixel shader {id}: {key:?}"));
                            }
                            self.ff_ps_cache.insert(key, id);
                            self.stats.ff_ps_shaders += 1;
                            id
                        }
                    };
                    rec.set_shader(ShaderStage::Pixel, id);
                    if let Some(m) = consts {
                        rec.set_constant_bytes(ShaderStage::Pixel, abi::CB_VMM, as_bytes(&m));
                    }
                    let sampled = key.textures();
                    let sampled = (0..8).fold(0u32, |m, i| {
                        if sampled[i] != SamplerDim::None {
                            m | 1 << i
                        } else {
                            m
                        }
                    });
                    self.last_ff_ps = Some((id, sampled));
                    (sampled, id, None)
                }
            };
        // ---- textures and samplers (pixel stage; vertex samplers phase 2)
        let mut views = [0u32; 16];
        let mut samplers = [0u32; 16];
        for i in (0..16).filter(|i| ps_textures & (1 << i) != 0) {
            (views[i], samplers[i]) = self.texture_binding(rec, i, shadow & (1 << i) != 0);
        }
        rec.set_shader_resources(ShaderStage::Pixel, 0, &views);
        rec.set_samplers(ShaderStage::Pixel, 0, &samplers);
        // vertex textures (VMMATE_D3D9_COMPAT): D3DVERTEXTEXTURESAMPLER0..3 (slots 16..19)
        // are t0..t3 / s0..s3 of the vertex stage (abi.rs)
        let used: Vec<usize> = vs_info
            .as_ref()
            .filter(|_| compat9())
            .map(|info| {
                (0..4)
                    .filter(|i| info.samplers[*i] != SamplerDim::None)
                    .collect()
            })
            .unwrap_or_default();
        if !used.is_empty() || self.vs_tex_bound {
            let mut views = [0u32; 4];
            let mut samplers = [0u32; 4];
            for &i in &used {
                let slot = 16 + i;
                if let Some(t) = &self.textures[slot]
                    && !self.ds.as_ref().is_some_and(|(d, _)| Arc::ptr_eq(d, t))
                {
                    views[i] = if self.ss[slot][d3dsamp::SRGBTEXTURE] != 0 {
                        t.srgb_srv(rec)
                    } else {
                        t.srv
                    };
                    if t.autogen && t.mips_dirty.swap(false, Ordering::Relaxed) {
                        rec.generate_mips(t.srv);
                    }
                }
                samplers[i] = self.sampler(rec, slot, false);
            }
            rec.set_shader_resources(ShaderStage::Vertex, 0, &views);
            rec.set_samplers(ShaderStage::Vertex, 0, &samplers);
            self.vs_tex_bound = !used.is_empty();
        }
        if replay && !any_sysmem && !self.vs_tex_bound {
            let s = self.setup.get_or_insert_with(Box::default);
            s.valid = true;
            s.pt = pt;
            s.decl = Some(decl.clone());
            s.vs = self.vs.clone();
            s.ps = self.ps.clone();
            s.streams = self.streams.clone();
            s.stream_freq = self.stream_freq;
            s.vs_id = vs_id;
            s.vs_info = vs_info.clone();
            s.layout = layout;
            s.vbs = vbs;
            s.ps_id = ps_id;
            s.ps_info = ps_info;
            s.sampled = ps_textures;
            s.shadow = shadow;
            s.views = views;
            s.samplers = samplers;
        }
        self.draw_done();
        Some(shift)
    }

    /// The bound depth buffer was written on the GPU: a lockable one (D16_LOCKABLE,
    /// D32F_LOCKABLE) reads it back at its next lock (d3d9-tables-o.md OD-3). Other depth
    /// formats cannot be locked.
    fn depth_written(&self) {
        if let Some((img, sub)) = &self.ds
            && matches!(img.d3dfmt, d3dfmt::D16_LOCKABLE | d3dfmt::D32F_LOCKABLE)
        {
            img.gpu_wrote(*sub);
        }
    }

    /// D3D9 instancing (SetStreamSourceFreq): stream 0 marked INDEXEDDATA with the
    /// instance count, the per-instance streams INSTANCEDATA with their step. Only indexed
    /// draws instance; otherwise every stream is per vertex.
    fn instancing(&self) -> Option<u32> {
        let f = self.stream_freq[0];
        (f & stream_freq::INDEXEDDATA != 0).then_some((f & stream_freq::COUNT).max(1))
    }

    /// Per-stream instance step rates (0: per-vertex data).
    fn instance_steps(&self) -> [u32; 16] {
        if self.instancing().is_none() {
            return [0; 16];
        }
        std::array::from_fn(|i| {
            let f = self.stream_freq[i];
            if f & stream_freq::INSTANCEDATA != 0 {
                (f & stream_freq::COUNT).max(1)
            } else {
                0
            }
        })
    }

    /// Per-draw data (DrawPrimitiveUP vertices and indices, generated fan indices) as
    /// (buffer, byte offset): appended to the device's in-place streaming buffer for the
    /// kind (nothing created per draw, no copy at the executor; protocol 1.4), else a
    /// buffer for this draw only.
    fn temp_buffer(&mut self, rec: &mut Recorder, data: &[u8], index: bool) -> (u32, u32) {
        if rec.supports_buffer_memory()
            && let Some(x) = self.stream_append(rec, data, index)
        {
            return x;
        }
        self.draw_buffer(rec, data, index)
    }

    /// A buffer holding `data` for this draw only, as (buffer, byte offset).
    fn draw_buffer(&mut self, rec: &mut Recorder, data: &[u8], index: bool) -> (u32, u32) {
        let id = rec.create_buffer(
            BufferDesc {
                // the callers bound per-draw data to u32 (com.rs up_bytes)
                size: u32::try_from(data.len()).unwrap_or(u32::MAX),
                bind_flags: if index { 2 } else { 1 },
                ..Default::default()
            },
            Some(data),
        );
        self.temp_buffers.push(id);
        (id, 0)
    }

    fn stream_append(
        &mut self,
        rec: &mut Recorder,
        data: &[u8],
        index: bool,
    ) -> Option<(u32, u32)> {
        let (id, at, p) = self.stream_reserve(rec, u32::try_from(data.len()).ok()?, index)?;
        // SAFETY: `p` holds the `data.len()` reserved bytes; `data` is the caller's.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len()) };
        Some((id, at))
    }

    /// Reserves `len` bytes of the streaming buffer for the kind as (buffer, byte offset,
    /// where to write them). A later reservation may move the buffer to another region, so a
    /// draw reserves everything it uploads there at once.
    fn stream_reserve(
        &mut self,
        rec: &mut Recorder,
        len: u32,
        index: bool,
    ) -> Option<(u32, u32, *mut u8)> {
        let slot = usize::from(index);
        if self.streaming[slot].as_ref().is_some_and(|s| s.size < len) {
            // too small for this draw: replaced by a bigger one
            if let Some(old) = self.streaming[slot].take() {
                self.graveyard.bury([old.id]);
                self.graveyard.bury_memory(old.mem.into_memory());
            }
        }
        if self.streaming[slot].is_none() {
            let size = len.next_power_of_two().max(STREAM_BYTES);
            let id = rec.create_buffer(
                BufferDesc {
                    size,
                    bind_flags: if index { 2 } else { 1 },
                    ..Default::default()
                },
                None,
            );
            self.streaming[slot] = Some(Streaming {
                id,
                mem: DynMem::new(size as usize),
                size,
                pos: 0,
            });
        }
        let s = self.streaming[slot].as_mut()?;
        let at = s.pos.next_multiple_of(16);
        let (discard, at) = if at.checked_add(len).is_none_or(|end| end > s.size) {
            (true, 0)
        } else {
            (false, at)
        };
        let p = s.mem.map(rec, discard)?;
        s.mem.publish(rec, s.id);
        s.pos = at + len;
        // SAFETY: at + len <= size <= the region's length.
        Some((s.id, at, unsafe { p.add(at as usize) }))
    }

    fn end_draw(&mut self, rec: &mut Recorder) {
        for id in self.temp_buffers.drain(..) {
            rec.destroy(id);
        }
        // VMMATE_D3D9_LOCK_NOWAIT: the bound vertex and index buffers are read until this
        // draw's fence (a plain Lock of them waits for it, not for everything recorded)
        if super::lock_nowait() {
            let f = rec.work_fence();
            let bound = self.streams.iter().filter_map(|s| s.buffer.as_ref());
            for b in bound.chain(self.indices.as_ref()) {
                b.last_use.fetch_max(f, Ordering::Relaxed);
            }
        }
    }

    /// DrawPrimitive.
    pub fn draw(&mut self, rec: &mut Recorder, pt: u32, start: u32, count: u32) -> Hr<()> {
        // no vertex declaration (or FVF): an invalid call (Windows; d3d9-tables.md section S).
        if self.decl.is_none() {
            return Err(D3DERR_INVALIDCALL);
        }
        let n = fvf::vertex_count(pt, count);
        if n == 0 {
            return Ok(());
        }
        let fetch = Fetch {
            first: start,
            count: n,
            instances: 1,
        };
        let Some(shift) = self.prepare(rec, pt, None, fetch) else {
            return Ok(());
        };
        let start = start - shift;
        self.stats.draws += 1;
        if pt == 6 {
            let mut idx = Vec::new();
            fvf::fan_to_list(|i| start.wrapping_add(i), count, &mut idx);
            let bytes: Vec<u8> = idx.iter().flat_map(|i| i.to_le_bytes()).collect();
            let (ib, at) = self.temp_buffer(rec, &bytes, true);
            rec.set_index_buffer(ib, format::dxgi::R32_UINT, at);
            rec.draw_indexed(idx.len() as u32, 1, 0, 0, 0);
            self.rebind_indices(rec);
        } else {
            rec.draw(n, 1, start, 0);
        }
        self.end_draw(rec);
        Ok(())
    }

    fn rebind_indices(&self, rec: &mut Recorder) {
        match &self.indices {
            Some(b) => rec.set_index_buffer(b.id, index_dxgi(b.index_format), 0),
            None => rec.set_index_buffer(0, 0, 0),
        }
    }

    /// DrawIndexedPrimitive.
    pub fn draw_indexed(
        &mut self,
        rec: &mut Recorder,
        pt: u32,
        base_vertex: i32,
        start_index: u32,
        count: u32,
    ) -> Hr<()> {
        // no vertex declaration (or FVF): an invalid call (Windows; d3d9-tables.md section S).
        if self.decl.is_none() {
            return Err(D3DERR_INVALIDCALL);
        }
        let Some(ib) = self.indices.clone() else {
            return Err(D3DERR_INVALIDCALL);
        };
        let count = if ib.id == 0 {
            k14a_primitives_in_buffer(&ib, pt, start_index, count)
        } else {
            count
        };
        let n = fvf::vertex_count(pt, count);
        if n == 0 {
            return Ok(());
        }
        let instances = if pt == 6 {
            1
        } else {
            self.instancing().unwrap_or(1)
        };
        let fetch = if self
            .streams
            .iter()
            .any(|s| s.buffer.as_ref().is_some_and(|b| b.id == 0))
        {
            index_fetch(&ib, start_index, n, base_vertex, instances)
        } else {
            Fetch {
                first: 0,
                count: 0,
                instances,
            }
        };
        let Some(shift) = self.prepare(rec, pt, None, fetch) else {
            return Ok(());
        };
        // in range: index_fetch keeps the rebased base vertex an i32
        let base_vertex = base_vertex.wrapping_sub_unsigned(shift);
        self.stats.draws += 1;
        if pt == 6 {
            let wide = ib.index_format == d3dfmt::INDEX32;
            let data = ib.data.lock().map_err(|_| D3DERR_INVALIDCALL)?;
            let get = |i: u32| -> u32 {
                // app-supplied start and count: an index past the buffer reads 0
                let k = start_index.wrapping_add(i) as usize;
                let at = |size: usize| {
                    k.checked_mul(size)
                        .and_then(|a| Some(a..a.checked_add(size)?))
                };
                if wide {
                    at(4)
                        .and_then(|r| data.contents().get(r))
                        .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                } else {
                    at(2)
                        .and_then(|r| data.contents().get(r))
                        .map_or(0, |b| u32::from(u16::from_le_bytes([b[0], b[1]])))
                }
            };
            let mut idx = Vec::new();
            fvf::fan_to_list(get, count, &mut idx);
            drop(data);
            let bytes: Vec<u8> = idx.iter().flat_map(|i| i.to_le_bytes()).collect();
            let (tb, at) = self.temp_buffer(rec, &bytes, true);
            rec.set_index_buffer(tb, format::dxgi::R32_UINT, at);
            rec.draw_indexed(idx.len() as u32, 1, 0, base_vertex, 0);
            self.rebind_indices(rec);
        } else if ib.id == 0 {
            // K-14a [OWN]: a system-memory index buffer has no executor
            // copy, so the indices the draw reads go up with it, from the buffer's contents now
            let size = if ib.index_format == d3dfmt::INDEX32 {
                4
            } else {
                2
            };
            let data = ib.data.lock().map_err(|_| D3DERR_INVALIDCALL)?;
            let bytes = data.contents();
            let from = (start_index as usize).saturating_mul(size);
            let want = (n as usize).saturating_mul(size);
            // in the buffer: k14a_primitives_in_buffer kept only those primitives
            let read = from
                .checked_add(want)
                .and_then(|end| bytes.get(from..end))
                .unwrap_or_default();
            let (tb, at) = self.temp_buffer(rec, read, true);
            let drawn = (read.len() / size) as u32;
            drop(data);
            rec.set_index_buffer(tb, index_dxgi(ib.index_format), at);
            rec.draw_indexed(drawn, instances, 0, base_vertex, 0);
            self.rebind_indices(rec);
        } else {
            rec.set_index_buffer(ib.id, index_dxgi(ib.index_format), 0);
            rec.draw_indexed(n, instances, start_index, base_vertex, 0);
        }
        self.end_draw(rec);
        Ok(())
    }

    /// DrawPrimitiveUP: the vertices come from app memory. D3D9 leaves stream 0 unset.
    pub fn draw_up(
        &mut self,
        rec: &mut Recorder,
        pt: u32,
        count: u32,
        data: &[u8],
        stride: u32,
    ) -> Hr<()> {
        // no vertex declaration (or FVF): an invalid call (Windows; d3d9-tables.md section S).
        if self.decl.is_none() {
            return Err(D3DERR_INVALIDCALL);
        }
        let n = fvf::vertex_count(pt, count);
        if n == 0 || stride == 0 {
            return Ok(());
        }
        let need = (n as usize).saturating_mul(stride as usize);
        let data = data.get(..need).ok_or(D3DERR_INVALIDCALL)?;
        // stream 0 is the pointer data, which prepare uploads and binds
        self.streams[0] = Stream {
            buffer: None,
            offset: 0,
            stride,
        };
        let fetch = Fetch {
            first: 0,
            count: n,
            instances: 1,
        };
        if self.prepare(rec, pt, Some((data, stride)), fetch).is_none() {
            self.end_draw(rec);
            return Ok(());
        }
        self.stats.draws += 1;
        if pt == 6 {
            let mut idx = Vec::new();
            fvf::fan_to_list(|i| i, count, &mut idx);
            let bytes: Vec<u8> = idx.iter().flat_map(|i| i.to_le_bytes()).collect();
            let (ib, at) = self.temp_buffer(rec, &bytes, true);
            rec.set_index_buffer(ib, format::dxgi::R32_UINT, at);
            rec.draw_indexed(idx.len() as u32, 1, 0, 0, 0);
            self.rebind_indices(rec);
        } else {
            rec.draw(n, 1, 0, 0);
        }
        self.streams[0] = Stream::default();
        rec.set_vertex_buffers(0, &[VertexBuffer::default()]);
        self.end_draw(rec);
        Ok(())
    }

    /// DrawIndexedPrimitiveUP. D3D9 leaves stream 0 and the indices unset.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors IDirect3DDevice9::DrawIndexedPrimitiveUP's parameter list"
    )]
    pub fn draw_indexed_up(
        &mut self,
        rec: &mut Recorder,
        pt: u32,
        min_index: u32,
        num_vertices: u32,
        count: u32,
        indices: &[u8],
        index_format: u32,
        vertices: &[u8],
        stride: u32,
    ) -> Hr<()> {
        // no vertex declaration (or FVF): an invalid call (Windows; d3d9-tables.md section S).
        if self.decl.is_none() {
            return Err(D3DERR_INVALIDCALL);
        }
        let n = fvf::vertex_count(pt, count);
        if n == 0 || stride == 0 {
            return Ok(());
        }
        let isz = if index_format == d3dfmt::INDEX32 {
            4
        } else {
            2
        };
        let ibytes = (n as usize)
            .checked_mul(isz)
            .and_then(|l| indices.get(..l))
            .ok_or(D3DERR_INVALIDCALL)?;
        let vlen = (min_index as usize + num_vertices as usize).saturating_mul(stride as usize);
        let vbytes = vertices.get(..vlen).ok_or(D3DERR_INVALIDCALL)?;
        self.streams[0] = Stream::default();
        self.indices = None;
        let fetch = Fetch {
            first: 0,
            count: min_index.saturating_add(num_vertices),
            instances: 1,
        };
        if self
            .prepare(rec, pt, Some((vbytes, stride)), fetch)
            .is_none()
        {
            self.end_draw(rec);
            return Ok(());
        }
        self.stats.draws += 1;
        if pt == 6 {
            let get = |i: u32| -> u32 {
                let k = i as usize;
                if isz == 4 {
                    u32::from_le_bytes([
                        ibytes[k * 4],
                        ibytes[k * 4 + 1],
                        ibytes[k * 4 + 2],
                        ibytes[k * 4 + 3],
                    ])
                } else {
                    u32::from(u16::from_le_bytes([ibytes[k * 2], ibytes[k * 2 + 1]]))
                }
            };
            let mut idx = Vec::new();
            fvf::fan_to_list(get, count, &mut idx);
            let bytes: Vec<u8> = idx.iter().flat_map(|i| i.to_le_bytes()).collect();
            let (ib, at) = self.temp_buffer(rec, &bytes, true);
            rec.set_index_buffer(ib, format::dxgi::R32_UINT, at);
            rec.draw_indexed(idx.len() as u32, 1, 0, 0, 0);
        } else {
            let (ib, at) = self.temp_buffer(rec, ibytes, true);
            rec.set_index_buffer(ib, index_dxgi(index_format), at);
            rec.draw_indexed(n, 1, 0, 0, 0);
        }
        rec.set_vertex_buffers(0, &[VertexBuffer::default()]);
        rec.set_index_buffer(0, 0, 0);
        self.end_draw(rec);
        Ok(())
    }

    /// Clear: whole targets fold into the pass's load actions; partial clears (rects,
    /// a smaller viewport, scissor) draw a quad with the clear shaders.
    pub fn clear(
        &mut self,
        rec: &mut Recorder,
        rects: &[[i32; 4]],
        flags: u32,
        color: u32,
        z: f32,
        stencil: u32,
    ) -> Hr<()> {
        self.graveyard.drain(rec);
        let Some((rt, rt_sub)) = self.rts[0].clone() else {
            log("d3d9: Clear without a render target");
            return Err(D3DERR_INVALIDCALL);
        };
        if flags & (clear::ZBUFFER | clear::STENCIL) != 0 && self.ds.is_none() {
            log(&format!(
                "d3d9: Clear flags {flags:#x} without a depth-stencil surface"
            ));
            return Err(D3DERR_INVALIDCALL);
        }
        // D3DCLEAR_STENCIL on a depth buffer without stencil bits (d3d9-tables-o.md OD-2a)
        if flags & clear::STENCIL != 0 && self.ds.as_ref().is_some_and(|(ds, _)| !ds.fmt.stencil) {
            log(&format!(
                "d3d9: Clear flags {flags:#x} on a depth buffer without stencil"
            ));
            return Err(D3DERR_INVALIDCALL);
        }
        self.apply_targets(rec);
        let level = rt.level_of(rt_sub);
        let (w, h, _) = rt.level_size(level);
        let v = self.viewport;
        let full_vp = v.x == 0 && v.y == 0 && v.width >= w && v.height >= h;
        let scissor = self.rs[d3drs::SCISSORTESTENABLE] != 0
            && !(self.scissor[0] <= 0
                && self.scissor[1] <= 0
                && self.scissor[2] >= w as i32
                && self.scissor[3] >= h as i32);
        // the depth buffer is cleared over the viewport: all of it when the viewport
        // covers it, else the viewport's part inside the target (d3d9-tables-o.md OD-2)
        let ds_partial = self.pass_ds().is_some_and(|(ds, sub)| {
            let (dw, dh, _) = ds.level_size(ds.level_of(*sub));
            !(v.x == 0 && v.y == 0 && v.width >= dw && v.height >= dh)
        });
        if rects.is_empty() && full_vp && !scissor {
            let depth_flags = flags & (clear::ZBUFFER | clear::STENCIL);
            if ds_partial && depth_flags != 0 {
                let area = [0, 0, w as i32, h as i32];
                self.clear_quads(rec, &[area], depth_flags, color, z, stencil, (w, h));
            }
            let flags = if ds_partial {
                flags & clear::TARGET
            } else {
                flags
            };
            if flags & clear::TARGET != 0 {
                let mut c = rs::d3dcolor(color);
                for (img, sub) in self.rts.iter().flatten() {
                    let view = img.target_view(rec, *sub);
                    if img.fmt.x_alpha() {
                        c[3] = 1.0;
                    }
                    rec.clear_render_target(view, c);
                    img.gpu_wrote(*sub);
                }
            }
            if flags & (clear::ZBUFFER | clear::STENCIL) != 0 {
                self.depth_written();
            }
            if let Some((ds, sub)) = self.pass_ds() {
                let f = (flags & clear::ZBUFFER != 0) as u32
                    | (((flags & clear::STENCIL != 0) && ds.fmt.stencil) as u32) << 1;
                if f != 0 {
                    let view = ds.target_view(rec, *sub);
                    rec.clear_depth_stencil(view, f, z.clamp(0.0, 1.0), stencil as u8);
                }
            }
            return Ok(());
        }
        // partial: one quad per rect (or the viewport), scissored
        let vp = [
            v.x as i32,
            v.y as i32,
            (v.x + v.width) as i32,
            (v.y + v.height) as i32,
        ];
        let mut areas: Vec<[i32; 4]> = if rects.is_empty() {
            vec![vp]
        } else {
            rects.iter().map(|r| intersect(*r, vp)).collect()
        };
        if scissor {
            for a in &mut areas {
                *a = intersect(*a, self.scissor);
            }
        }
        areas.retain(|a| a[2] > a[0] && a[3] > a[1]);
        if areas.is_empty() {
            return Ok(());
        }
        self.clear_quads(rec, &areas, flags, color, z, stencil, (w, h));
        let _ = rt;
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "IDirect3DDevice9::Clear's parameters plus the recorder and target size"
    )]
    fn clear_quads(
        &mut self,
        rec: &mut Recorder,
        areas: &[[i32; 4]],
        flags: u32,
        color: u32,
        z: f32,
        stencil: u32,
        (w, h): (u32, u32),
    ) {
        let (vs, ps) = match self.clear_shaders {
            Some(s) => s,
            None => {
                let vs = rec.create_shader(ShaderStage::Vertex, &clear_vs());
                let ps = rec.create_shader(ShaderStage::Pixel, &clear_ps());
                self.clear_shaders = Some((vs, ps));
                (vs, ps)
            }
        };
        let x8 = self.x8_targets();
        let mut b = rs::default_render_states(false, false);
        b[d3drs::COLORWRITEENABLE] = if flags & clear::TARGET != 0 { 0xf } else { 0 };
        for i in [
            d3drs::COLORWRITEENABLE1,
            d3drs::COLORWRITEENABLE2,
            d3drs::COLORWRITEENABLE3,
        ] {
            b[i] = b[d3drs::COLORWRITEENABLE];
        }
        let blend = rec.create_blend_state(rs::blend_desc(&b, x8));
        let mut d = rs::default_render_states(true, false);
        d[d3drs::ZFUNC] = 8;
        d[d3drs::ZWRITEENABLE] = u32::from(flags & clear::ZBUFFER != 0);
        d[d3drs::ZENABLE] = u32::from(flags & clear::ZBUFFER != 0);
        d[d3drs::STENCILENABLE] = u32::from(flags & clear::STENCIL != 0);
        d[d3drs::STENCILPASS] = 3;
        d[d3drs::STENCILFUNC] = 8;
        let has_stencil = self.pass_ds().is_some_and(|(i, _)| i.fmt.stencil);
        let depth = rec.create_depth_stencil_state(rs::depth_stencil_desc(
            &d,
            self.pass_ds().is_some(),
            has_stencil,
        ));
        let mut r = rs::default_render_states(false, false);
        r[d3drs::CULLMODE] = 1;
        r[d3drs::SCISSORTESTENABLE] = 1;
        let raster = rec.create_rasterizer_state(rs::rasterizer_desc(&r, 24));
        rec.set_blend_state(blend, [1.0; 4], u32::MAX);
        rec.set_depth_stencil_state(depth, stencil & 0xff);
        rec.set_rasterizer_state(raster);
        rec.set_shader(ShaderStage::Vertex, vs);
        rec.set_shader(ShaderStage::Pixel, ps);
        rec.set_input_layout(0);
        rec.set_topology(4);
        rec.set_viewports(&[Viewport {
            x: 0.0,
            y: 0.0,
            width: w as f32,
            height: h as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }]);
        let mut c = rs::d3dcolor(color);
        if x8[0] {
            c[3] = 1.0;
        }
        rec.set_constant_bytes(ShaderStage::Pixel, 0, as_bytes(&[c]));
        rec.set_constant_bytes(
            ShaderStage::Vertex,
            0,
            as_bytes(&[[z.clamp(0.0, 1.0), 0.0, 0.0, 0.0]]),
        );
        for a in areas {
            rec.set_scissors(&[Rect {
                left: a[0],
                top: a[1],
                right: a[2],
                bottom: a[3],
            }]);
            rec.draw(3, 1, 0, 0);
        }
        for id in [blend, depth, raster] {
            rec.destroy(id);
        }
        for (img, sub) in self.rts.iter().flatten() {
            img.gpu_wrote(*sub);
        }
        self.depth_written();
        // the app's state is re-sent at the next draw
        self.dirty = Dirty::all();
        self.dirty.targets = false;
    }

    /// ColorFill: `rect` (or the whole surface) of `img`'s subresource `sub` set to
    /// `color` (whole: the target's clear; a rectangle: a scissored clear quad). The
    /// app's targets and state are re-sent at the next draw.
    pub fn color_fill(
        &mut self,
        rec: &mut Recorder,
        img: &Arc<Image>,
        sub: u32,
        rect: Option<[i32; 4]>,
        color: u32,
    ) -> Hr<()> {
        self.graveyard.drain(rec);
        let view = img.target_view(rec, sub);
        if view == 0 || img.fmt.depth {
            return Err(D3DERR_INVALIDCALL);
        }
        let (w, h, _) = img.level_size(img.level_of(sub));
        let mut c = rs::d3dcolor(color);
        if img.fmt.x_alpha() {
            c[3] = 1.0;
        }
        let area = rect.map(|r| intersect(r, [0, 0, w as i32, h as i32]));
        match area {
            None => rec.clear_render_target(view, c),
            Some(a) if a[2] <= a[0] || a[3] <= a[1] => return Ok(()),
            Some(a) if a == [0, 0, w as i32, h as i32] => rec.clear_render_target(view, c),
            Some(a) => {
                // the clear quad draws into `img` alone, without the depth buffer
                let (rts, ds) = (std::mem::take(&mut self.rts), self.ds.take());
                self.rts[0] = Some((img.clone(), sub));
                self.dirty.targets = true;
                self.apply_targets(rec);
                self.clear_quads(rec, &[a], clear::TARGET, color, 0.0, 0, (w, h));
                self.rts = rts;
                self.ds = ds;
                self.dirty.targets = true;
            }
        }
        img.gpu_wrote(sub);
        img.touched(sub);
        Ok(())
    }

    /// A 1-sample copy of multisampled `img` (level 0) in scratch `slot` ([`Core::resolves`],
    /// kept while size and format stay): the executor's ResolveSubresource, done by the pass
    /// that rendered `img` when it directly follows it. None: nothing to resolve.
    pub fn resolved(&mut self, rec: &mut Recorder, img: &Image, slot: usize) -> Option<Arc<Image>> {
        if img.samples <= 1 || img.id == 0 || slot >= self.resolves.len() {
            return None;
        }
        self.graveyard.drain(rec);
        let fits = |s: &Arc<Image>| {
            (s.width, s.height, s.d3dfmt) == (img.width, img.height, img.d3dfmt) && s.id != 0
        };
        if !self.resolves[slot].as_ref().is_some_and(fits) {
            let (kind, usage) = if img.fmt.depth {
                (ImageKind::DepthStencil, usage::DEPTHSTENCIL)
            } else {
                (ImageKind::RenderTarget, usage::RENDERTARGET)
            };
            self.resolves[slot] = create_image(
                Some(rec),
                &self.graveyard,
                ImageDesc {
                    kind,
                    d3dfmt: img.d3dfmt,
                    width: img.width,
                    height: img.height,
                    depth: 1,
                    levels: 1,
                    usage,
                    pool: pool::DEFAULT,
                    samples: 1,
                    lockable: false,
                },
            )
            .ok()
            .map(Arc::new);
        }
        let s = self.resolves[slot].clone().filter(fits)?;
        rec.resolve_subresource(s.id, 0, img.id, 0, img.fmt.host);
        s.gpu_wrote(0);
        s.touched(0);
        Some(s)
    }

    /// The last presented resolve of a multisampled back buffer (GetFrontBufferData), or a
    /// new one when `bb` was not presented at its current size and format.
    pub fn front_resolved(&mut self, rec: &mut Recorder, bb: &Image) -> Option<Arc<Image>> {
        match &self.resolves[1] {
            Some(s) if (s.width, s.height, s.d3dfmt) == (bb.width, bb.height, bb.d3dfmt) => {
                Some(s.clone())
            }
            _ => self.resolved(rec, bb, 1),
        }
    }

    /// RESZ (`D3DRS_POINTSIZE = vmmate_d3d9::msaa::RESZ_CODE`, docs/specs/d3d9-tables.md MS-12,
    /// AMD's "Advanced DX9 Capabilities for ATI Radeon Cards"): the bound depth buffer goes into
    /// level 0 of the depth texture at sampler 0, resolved when it is multisampled, copied when
    /// not. Nothing happens without both, for a texture format that cannot receive it, or when
    /// their sizes or executor formats differ (MS-14, the lane's choice: the executor neither
    /// scales nor converts depth).
    pub fn resz(&mut self, rec: &mut Recorder) {
        let (Some((ds, ds_sub)), Some(tex)) = (&self.ds, &self.textures[0]) else {
            return;
        };
        let (w, h, _) = ds.level_size(ds.level_of(*ds_sub));
        if !vmmate_d3d9::msaa::resz_target(tex.d3dfmt)
            || tex.kind != ImageKind::Texture
            || tex.id == 0
            || ds.id == 0
            || tex.id == ds.id
            || (tex.width, tex.height) != (w, h)
            || tex.fmt.host != ds.fmt.host
        {
            return;
        }
        self.graveyard.drain(rec);
        if ds.samples > 1 {
            rec.resolve_subresource(tex.id, 0, ds.id, *ds_sub, ds.fmt.host);
        } else {
            rec.copy_subresource_region(tex.id, 0, [0, 0, 0], ds.id, *ds_sub, None);
        }
        tex.gpu_wrote(0);
        tex.touched(0);
    }

    /// StretchRect between rectangles of different sizes or formats: a draw sampling
    /// `src` (point or linear, clamped) into `dst`'s rectangle. Same-size, same-format
    /// copies stay GPU copies (the COM layer). The app's state is re-sent at the next draw.
    pub fn stretch_rect(
        &mut self,
        rec: &mut Recorder,
        (src, src_sub, sr): (&Image, u32, [u32; 4]),
        (dst, dst_sub, dr): (&Image, u32, [u32; 4]),
        linear: bool,
    ) -> Hr<()> {
        self.graveyard.drain(rec);
        if src.fmt.depth || dst.fmt.depth {
            // D3D9: depth-stencil surfaces only copy whole, unscaled (the copy path)
            return Err(D3DERR_INVALIDCALL);
        }
        let srv = src.sub_srv(rec, src_sub);
        let rtv = dst.target_view(rec, dst_sub);
        if srv == 0 || rtv == 0 {
            return Err(D3DERR_INVALIDCALL);
        }
        let array = src.faces > 1;
        let (vs, ps) = match self.blit_shaders[usize::from(array)] {
            Some(s) => s,
            None => {
                let vs = rec.create_shader(ShaderStage::Vertex, &blit_vs());
                let ps = rec.create_shader(ShaderStage::Pixel, &blit_ps(array));
                self.blit_shaders[usize::from(array)] = Some((vs, ps));
                (vs, ps)
            }
        };
        let mut ss = rs::default_sampler_states();
        let f = if linear { 2 } else { 1 };
        ss[d3dsamp::MAGFILTER] = f;
        ss[d3dsamp::MINFILTER] = f;
        ss[d3dsamp::MIPFILTER] = 0;
        for a in [d3dsamp::ADDRESSU, d3dsamp::ADDRESSV, d3dsamp::ADDRESSW] {
            ss[a] = 3; // CLAMP
        }
        let sampler = match self.sampler_cache.get(&(ss, false)) {
            Some(id) => *id,
            None => {
                let id = rec.create_sampler(rs::sampler_desc(&ss));
                self.sampler_cache.insert((ss, false), id);
                id
            }
        };
        let target = dst.target(rec, dst_sub);
        rec.set_render_targets(&[target], None);
        let b = rs::default_render_states(false, false);
        let blend = rec.create_blend_state(rs::blend_desc(&b, [false; 4]));
        let depth = rec.create_depth_stencil_state(rs::depth_stencil_desc(&b, false, false));
        let mut r = rs::default_render_states(false, false);
        r[d3drs::CULLMODE] = 1;
        r[d3drs::SCISSORTESTENABLE] = 1;
        let raster = rec.create_rasterizer_state(rs::rasterizer_desc(&r, 24));
        rec.set_blend_state(blend, [1.0; 4], u32::MAX);
        rec.set_depth_stencil_state(depth, 0);
        rec.set_rasterizer_state(raster);
        rec.set_shader(ShaderStage::Vertex, vs);
        rec.set_shader(ShaderStage::Pixel, ps);
        rec.set_input_layout(0);
        rec.set_topology(4);
        rec.set_viewports(&[Viewport {
            x: dr[0] as f32,
            y: dr[1] as f32,
            width: (dr[2] - dr[0]) as f32,
            height: (dr[3] - dr[1]) as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }]);
        rec.set_scissors(&[Rect {
            left: dr[0] as i32,
            top: dr[1] as i32,
            right: dr[2] as i32,
            bottom: dr[3] as i32,
        }]);
        let (sw, sh, _) = src.level_size(src.level_of(src_sub));
        let uv = [
            sr[0] as f32 / sw as f32,
            sr[1] as f32 / sh as f32,
            sr[2] as f32 / sw as f32,
            sr[3] as f32 / sh as f32,
        ];
        rec.set_constant_bytes(ShaderStage::Vertex, 0, as_bytes(&[uv]));
        rec.set_shader_resources(ShaderStage::Pixel, 0, &[srv]);
        rec.set_samplers(ShaderStage::Pixel, 0, &[sampler]);
        rec.draw(3, 1, 0, 0);
        for id in [blend, depth, raster] {
            rec.destroy(id);
        }
        dst.gpu_wrote(dst_sub);
        dst.touched(dst_sub);
        // the app's targets, textures, samplers and state are re-sent at the next draw
        self.dirty = Dirty::all();
        self.last_ff_ps = None;
        Ok(())
    }

    /// Present the back buffer `bb` into `hwnd`; `src` (left, top, right, bottom) presents
    /// only that rectangle of it, scaled to the window as the whole buffer would be (D3D8/9
    /// `Present(pSourceRect)`: Game Maker draws into the top-left of a screen-sized back
    /// buffer and presents the room's rectangle). `stretch`: the image covers the window's
    /// client whatever its size (no dest rect; docs/designs/display-modes.md). A
    /// multisampled `bb` is presented through its resolve; with [`Core::present_discard`]
    /// its samples are then discarded.
    pub fn present(
        &mut self,
        rec: &mut Recorder,
        bb: &Image,
        hwnd: u64,
        sync: u32,
        src: Option<[i32; 4]>,
        stretch: bool,
    ) {
        self.graveyard.drain(rec);
        self.graveyard.frame_end();
        let resolved = self.resolved(rec, bb, 1);
        if resolved.is_some() && self.present_discard {
            rec.discard(bb.id);
        }
        let bb = resolved.as_deref().unwrap_or(bb);
        let id = match src.and_then(|r| crop_rect(r, bb.width, bb.height)) {
            Some([l, t, r, b]) if bb.samples <= 1 => {
                let (w, h) = (r - l, b - t);
                if self
                    .crop
                    .as_ref()
                    .is_none_or(|c| c.width != w || c.height != h || c.d3dfmt != bb.d3dfmt)
                {
                    self.crop = create_image(
                        Some(rec),
                        &self.graveyard,
                        ImageDesc {
                            kind: ImageKind::RenderTarget,
                            d3dfmt: bb.d3dfmt,
                            width: w,
                            height: h,
                            depth: 1,
                            levels: 1,
                            usage: 1, // D3DUSAGE_RENDERTARGET
                            pool: 0,
                            samples: 1,
                            lockable: false,
                        },
                    )
                    .ok();
                }
                match &self.crop {
                    Some(c) => {
                        let bx = Box3 {
                            left: l,
                            top: t,
                            front: 0,
                            right: r,
                            bottom: b,
                            back: 1,
                        };
                        rec.copy_subresource_region(c.id, 0, [0, 0, 0], bb.id, 0, Some(bx));
                        c.id
                    }
                    None => bb.id,
                }
            }
            _ => bb.id,
        };
        use vmmate_gpucmd::cmd::present_flags as pf;
        let scale = if stretch {
            pf::SCALE_STRETCH
        } else {
            pf::SCALE_NONE
        };
        rec.present(id, hwnd, sync, pf::with_scaling(0, scale));
    }
}

/// Owned inputs of the fixed-function generator (borrowed views for `ff::*`).
struct FfOwned<'a> {
    core: &'a Core,
    vertex: ff::VertexInputs,
    textures: [SamplerDim; 8],
    transforms: ff::Transforms,
    material: ff::Material,
    lights: [Option<ff::Light>; 8],
}

impl<'a> FfOwned<'a> {
    fn new(core: &'a Core, decl: &Decl9, textures: [SamplerDim; 8]) -> FfOwned<'a> {
        let m = core.material;
        let mut lights: [Option<ff::Light>; 8] = Default::default();
        let mut n = 0;
        for (i, l) in core.lights.iter().enumerate() {
            if n == 8 {
                break;
            }
            if core.light_enabled.get(i).copied().unwrap_or(false)
                && let Some(l) = l
            {
                lights[n] = Some(ff_light(l));
                n += 1;
            }
        }
        FfOwned {
            core,
            vertex: ff_vertex_inputs(decl),
            textures,
            transforms: ff_transforms(core),
            material: ff_material(&m),
            lights,
        }
    }

    fn view(&self) -> ff::FfInputs<'_> {
        let v = self.core.viewport;
        ff::FfInputs {
            rs: &self.core.rs,
            tss: &self.core.tss,
            vertex: self.vertex,
            textures: self.textures,
            transforms: &self.transforms,
            material: &self.material,
            lights: &self.lights,
            viewport: [v.x as f32, v.y as f32, v.width as f32, v.height as f32],
            more_worlds: &self.core.world[4..],
            max_point_size: ff::max_point_size(caps9()),
        }
    }
}

/// K-14a [OWN]: of `count` primitives of D3DPRIMITIVETYPE `pt` from index
/// `start` of a system-memory index buffer, the ones whose indices the buffer holds; those
/// that would read past its end are not drawn, and nothing past it is read.
fn k14a_primitives_in_buffer(ib: &Buffer9, pt: u32, start: u32, count: u32) -> u32 {
    let size = if ib.index_format == d3dfmt::INDEX32 {
        4
    } else {
        2
    };
    let held = ib.data.lock().map_or(0, |d| d.contents().len() / size);
    let avail = u32::try_from(held.saturating_sub(start as usize)).unwrap_or(u32::MAX);
    let fit = match pt {
        1 => avail,
        2 => avail / 2,
        3 => avail.saturating_sub(1),
        4 => avail / 3,
        5 | 6 => avail.saturating_sub(2),
        _ => 0,
    };
    count.min(fit)
}

fn index_dxgi(f: u32) -> u32 {
    if f == d3dfmt::INDEX32 {
        format::dxgi::R32_UINT
    } else {
        format::dxgi::R16_UINT
    }
}

fn put<T: Copy>(dst: &mut [T], start: u32, src: &[T]) -> Hr<()> {
    let s = start as usize;
    let end = s.checked_add(src.len()).ok_or(D3DERR_INVALIDCALL)?;
    dst.get_mut(s..end)
        .ok_or(D3DERR_INVALIDCALL)?
        .copy_from_slice(src);
    Ok(())
}

fn mul(a: &Matrix, b: &Matrix) -> Matrix {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..4).map(|k| a[i][k] * b[k][j]).sum()))
}

/// The inverse of a 4x4 matrix (None when singular).
fn invert(m: &Matrix) -> Option<Matrix> {
    let mut a = *m;
    let mut inv = IDENTITY;
    for col in 0..4 {
        let pivot = (col..4).max_by(|&x, &y| a[x][col].abs().total_cmp(&a[y][col].abs()))?;
        if a[pivot][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        inv.swap(col, pivot);
        let d = a[col][col];
        for k in 0..4 {
            a[col][k] /= d;
            inv[col][k] /= d;
        }
        for row in 0..4 {
            if row != col {
                let f = a[row][col];
                for k in 0..4 {
                    a[row][k] -= f * a[col][k];
                    inv[row][k] -= f * inv[col][k];
                }
            }
        }
    }
    Some(inv)
}

fn intersect(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ]
}

/// Raw bytes of float4 registers.
/// A shader's CB_FLOAT bytes appended to `out`: the app's registers `f` (the shader's used
/// range) with the shader's own `def` registers in place of the app's, written once, with no
/// intermediate copy (G06).
fn put_float_constants(out: &mut Vec<u8>, f: &[[f32; 4]], defs: &[(u32, [f32; 4])]) {
    out.extend_from_slice(as_bytes(f));
    for (r, val) in defs {
        let Some(at) = (*r as usize).checked_mul(16) else {
            continue;
        };
        if let Some(dst) = at.checked_add(16).and_then(|end| out.get_mut(at..end)) {
            dst.copy_from_slice(as_bytes(std::slice::from_ref(val)));
        }
    }
}

pub fn as_bytes(v: &[[f32; 4]]) -> &[u8] {
    // SAFETY: [f32; 4] is plain data without padding; the slice covers exactly its bytes.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), std::mem::size_of_val(v)) }
}

/// The CB_INTBOOL buffer: 16 int4 registers then 16 bool registers (`.x`).
fn int_bool_bytes(i: &[[i32; 4]; 16], b: &[u32; 16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(abi::INTBOOL_REGISTERS as usize * 16);
    for r in i {
        for c in r {
            out.extend_from_slice(&c.to_le_bytes());
        }
    }
    for v in b {
        out.extend_from_slice(&u32::from(*v != 0).to_le_bytes());
        out.extend_from_slice(&[0u8; 12]);
    }
    out
}

/// The partial-clear vertex shader: a full-screen triangle from SV_VertexID at depth
/// cb0[0].x.
pub fn clear_vs() -> Vec<u8> {
    use vmmate_dxbc::ShaderKind;
    use vmmate_dxbc::asm::*;
    use vmmate_dxbc::opcodes::reg;
    let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
    // id 0 -> (-1, 1), 1 -> (3, 1), 2 -> (-1, -3)
    let vid = Opnd::sel1(reg::INPUT, &[0], "x");
    a.ins(
        "dcl_constant_buffer",
        &[Opnd::src(reg::CONSTANT_BUFFER, &[0, 1], "xyzw")],
    )
    .full(
        "dcl_input_sgv",
        0,
        &[],
        &[Opnd::dst(reg::INPUT, &[0], "x")],
        &[6],
    )
    .full(
        "dcl_output_siv",
        0,
        &[],
        &[Opnd::dst(reg::OUTPUT, &[0], "xyzw")],
        &[1],
    )
    .full("dcl_temps", 0, &[], &[], &[2]);
    a.ins("ieq", &[r(0, "xy"), vid.clone(), Opnd::imm([1, 2, 0, 0])])
        .ins(
            "movc",
            &[
                r(1, "x"),
                rs(0, "x"),
                Opnd::immf([3.0; 4]),
                Opnd::immf([-1.0; 4]),
            ],
        )
        .ins(
            "movc",
            &[
                r(1, "y"),
                rs(0, "y"),
                Opnd::immf([-3.0; 4]),
                Opnd::immf([1.0; 4]),
            ],
        )
        .ins("mov", &[o(0, "xy"), rs(1, "xy")])
        .ins("mov", &[o(0, "z"), cb(0, 0, "xxxx")])
        .ins("mov", &[o(0, "w"), Opnd::immf([1.0; 4])])
        .ins("ret", &[]);
    shader(
        &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 0x1)],
        &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        &a,
    )
}

/// The partial-clear pixel shader: SV_Target0 = cb0[0].
pub fn clear_ps() -> Vec<u8> {
    use vmmate_dxbc::ShaderKind;
    use vmmate_dxbc::asm::*;
    use vmmate_dxbc::opcodes::reg;
    let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
    a.ins(
        "dcl_constant_buffer",
        &[Opnd::src(reg::CONSTANT_BUFFER, &[0, 1], "xyzw")],
    )
    .ins("dcl_output", &[Opnd::dst(reg::OUTPUT, &[0], "xyzw")])
    .ins("mov", &[o(0, "xyzw"), cb(0, 0, "xyzw")])
    .ins("ret", &[]);
    shader(
        &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)],
        &a,
    )
}

/// StretchRect's vertex shader: a triangle covering the viewport from SV_VertexID, with
/// texture coordinates spanning cb0[0] = (u0, v0, u1, v1) over the viewport.
pub fn blit_vs() -> Vec<u8> {
    use vmmate_dxbc::ShaderKind;
    use vmmate_dxbc::asm::*;
    use vmmate_dxbc::opcodes::reg;
    let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
    let vid = Opnd::sel1(reg::INPUT, &[0], "x");
    a.ins(
        "dcl_constant_buffer",
        &[Opnd::src(reg::CONSTANT_BUFFER, &[0, 1], "xyzw")],
    )
    .full(
        "dcl_input_sgv",
        0,
        &[],
        &[Opnd::dst(reg::INPUT, &[0], "x")],
        &[6],
    )
    .full(
        "dcl_output_siv",
        0,
        &[],
        &[Opnd::dst(reg::OUTPUT, &[0], "xyzw")],
        &[1],
    )
    .ins("dcl_output", &[Opnd::dst(reg::OUTPUT, &[1], "xy")])
    .full("dcl_temps", 0, &[], &[], &[3]);
    // id 0 -> (-1, 1) uv (0, 0); 1 -> (3, 1) uv (2, 0); 2 -> (-1, -3) uv (0, 2), in
    // units of the source rectangle
    a.ins("ieq", &[r(0, "xy"), vid.clone(), Opnd::imm([1, 2, 0, 0])])
        .ins(
            "movc",
            &[
                r(1, "x"),
                rs(0, "x"),
                Opnd::immf([2.0; 4]),
                Opnd::immf([0.0; 4]),
            ],
        )
        .ins(
            "movc",
            &[
                r(1, "y"),
                rs(0, "y"),
                Opnd::immf([2.0; 4]),
                Opnd::immf([0.0; 4]),
            ],
        )
        // position = (k.x * 2 - 1, 1 - k.y * 2)
        .ins(
            "mad",
            &[
                o(0, "xy"),
                rs(1, "xyxx"),
                Opnd::immf([2.0, -2.0, 0.0, 0.0]),
                Opnd::immf([-1.0, 1.0, 0.0, 0.0]),
            ],
        )
        .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
        // uv = uv0 + k * (uv1 - uv0)
        .ins(
            "add",
            &[r(2, "xy"), cb(0, 0, "zwzz"), cb(0, 0, "xyxx").negate()],
        )
        .ins(
            "mad",
            &[o(1, "xy"), rs(1, "xyxx"), rs(2, "xyxx"), cb(0, 0, "xyxx")],
        )
        .ins("ret", &[]);
    shader(
        &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 0x1)],
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("TEXCOORD", 0, 0, 1, 0x3),
        ],
        &a,
    )
}

/// StretchRect's pixel shader: SV_Target0 = t0.Sample(s0, uv) (t0 a 2D texture, or a 2D
/// array whose slice 0 is the source cube face).
pub fn blit_ps(array: bool) -> Vec<u8> {
    use vmmate_dxbc::ShaderKind;
    use vmmate_dxbc::asm::*;
    use vmmate_dxbc::opcodes::reg;
    let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
    a.full(
        "dcl_resource",
        if array { 7 } else { 3 },
        &[],
        &[Opnd::bare(reg::RESOURCE, &[0])],
        &[0x5555],
    )
    .full(
        "dcl_sampler",
        0,
        &[],
        &[Opnd::bare(reg::SAMPLER, &[0])],
        &[],
    )
    .insc(
        "dcl_input_ps",
        2, // linear
        &[Opnd::dst(reg::INPUT, &[1], "xy")],
    )
    .ins("dcl_output", &[Opnd::dst(reg::OUTPUT, &[0], "xyzw")])
    .full("dcl_temps", 0, &[], &[], &[1]);
    a.ins("mov", &[r(0, "xy"), v(1, "xyxx")])
        .ins("mov", &[r(0, "zw"), Opnd::immf([0.0; 4])])
        .ins(
            "sample",
            &[
                o(0, "xyzw"),
                rs(0, "xyzw"),
                t(0, "xyzw"),
                Opnd::src(reg::SAMPLER, &[0], "x"),
            ],
        )
        .ins("ret", &[]);
    shader(
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("TEXCOORD", 0, 0, 1, 0x3),
        ],
        &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)],
        &a,
    )
}

// ---- adapters to the fixed-function generator's input types (crate vmmate-d3d9::ff)

fn ff_light(l: &Light9) -> ff::Light {
    ff::Light {
        ty: l.ty,
        diffuse: l.diffuse,
        specular: l.specular,
        ambient: l.ambient,
        position: l.position,
        direction: l.direction,
        range: l.range,
        falloff: l.falloff,
        attenuation0: l.attenuation[0],
        attenuation1: l.attenuation[1],
        attenuation2: l.attenuation[2],
        theta: l.theta,
        phi: l.phi,
    }
}

fn ff_material(m: &Material9) -> ff::Material {
    ff::Material {
        diffuse: m.diffuse,
        ambient: m.ambient,
        specular: m.specular,
        emissive: m.emissive,
        power: m.power,
    }
}

fn ff_transforms(c: &Core) -> ff::Transforms {
    ff::Transforms {
        world: c.world[0],
        view: c.view,
        projection: c.proj,
        texture: c.tex_matrix,
        blend: caps9().then(|| [c.world[1], c.world[2], c.world[3]]),
    }
}

pub(crate) fn ff_vertex_inputs(d: &Decl9) -> ff::VertexInputs {
    let decl = &d.elements;
    let mut v = ff::VertexInputs::from_decl(
        &decl
            .iter()
            .map(|e| (Semantic::new(e.usage, e.usage_index), fvf_components(e.ty)))
            .collect::<Vec<_>>(),
    );
    if let Some(e) = decl
        .iter()
        .find(|e| e.usage == abi::usage::BLENDINDICES && e.usage_index == 0)
    {
        v.blend_indices = ff::BlendIndices::of(e.ty, d.from_fvf);
    }
    v
}

/// Components a D3DDECLTYPE delivers.
fn fvf_components(ty: u8) -> u8 {
    use fvf::decltype::*;
    match ty {
        FLOAT1 => 1,
        FLOAT2 | SHORT2 | SHORT2N | USHORT2N | FLOAT16_2 => 2,
        FLOAT3 | UDEC3 | DEC3N => 3,
        _ => 4,
    }
}

#[allow(
    dead_code,
    reason = "keeps the stage and sampler state counts referenced in every build"
)]
fn unused(_: StageStates) -> usize {
    d3dtss::COUNT + d3dsamp::COUNT
}

/// A Present source rectangle clipped to the back buffer, or None when it is the whole buffer
/// or empty (then the whole buffer is presented).
pub fn crop_rect(r: [i32; 4], width: u32, height: u32) -> Option<[u32; 4]> {
    let c = |v: i32, max: u32| v.clamp(0, max as i32) as u32;
    let (l, t, rr, b) = (
        c(r[0], width),
        c(r[1], height),
        c(r[2], width),
        c(r[3], height),
    );
    (l < rr && t < b && [l, t, rr, b] != [0, 0, width, height]).then_some([l, t, rr, b])
}

#[cfg(test)]
#[path = "compat_core_tests.rs"]
mod compat_core_tests;
#[cfg(test)]
#[path = "cp1b_core_tests.rs"]
mod cp1b_core_tests;
#[cfg(test)]
#[path = "d9n_tests.rs"]
mod d9n_tests;
#[cfg(all(test, windows))]
#[path = "msaa_core_tests.rs"]
mod msaa_core_tests;

#[cfg(all(test, windows))]
#[path = "lock_nowait_tests.rs"]
mod lock_nowait_tests;

#[cfg(all(test, windows))]
#[path = "om5_tests.rs"]
mod om5_tests;

#[cfg(test)]
mod untranslated_tests {
    use super::*;

    /// OBS1: a shader variant that does not translate counts once on the stats line (its
    /// variant is cached as failed, so a second draw neither logs nor counts it again).
    #[test]
    fn untranslated_variants_are_counted_once() {
        let mut r = Recorder::new_host().expect("recorder");
        let g = Arc::new(Graveyard::default());
        let c = &crate::stats::COUNTS;
        // ps_2_0 / vs_2_0 with no instructions, each asked for as the other stage
        let ps = Shader9::new(vec![0xffff_0200, 0x0000_ffff], &g).expect("ps_2_0");
        let vs = Shader9::new(vec![0xfffe_0200, 0x0000_ffff], &g).expect("vs_2_0");
        let (v0, p0) = (c.d9_vs_untranslated.get(), c.d9_ps_untranslated.get());
        for _ in 0..2 {
            assert!(
                ps.vs_variant(&mut r, &VsVariant::default(), PackedInputs::default())
                    .is_none()
            );
            assert!(vs.ps_variant(&mut r, &PsVariant::default()).is_none());
        }
        // other tests of this binary may count their own at the same time
        assert!(c.d9_vs_untranslated.get() > v0);
        assert!(c.d9_ps_untranslated.get() > p0);
        assert_eq!(
            ps.variants.lock().unwrap().len(),
            1,
            "one failed variant, cached"
        );
    }
}

#[cfg(test)]
mod crop_tests {
    use super::crop_rect;

    #[test]
    fn present_source_rects() {
        assert_eq!(
            crop_rect([0, 0, 640, 480], 1710, 1107),
            Some([0, 0, 640, 480])
        );
        assert_eq!(crop_rect([0, 0, 1710, 1107], 1710, 1107), None);
        assert_eq!(
            crop_rect([-5, 0, 4000, 480], 1710, 1107),
            Some([0, 0, 1710, 480])
        );
        assert_eq!(crop_rect([10, 10, 10, 20], 100, 100), None);
    }
}
