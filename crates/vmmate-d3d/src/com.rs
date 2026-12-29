//! The COM side of VMMate's Direct3D 11 / DXGI (Windows only).
//!
//! Milestone 1: the object model apps need to start up and present (factory, adapter,
//! output, device at feature level 11_0, immediate context, textures, buffers, views,
//! shaders and states, swap chains). Resources keep a CPU shadow; clears, copies, updates
//! and maps are real on it, and Present converts the back buffer to BGRA and hands it to
//! winemagic.drv, which writes it into the window's frame (shared memory).
//!
//! M2: every object and the immediate context also record into the device's GPU command
//! ring ([`crate::recorder`]) for the Metal executor: creation, updates, state, clears,
//! draws, Present, and Destroy on final release.
//!
//! M2 step 7a (protocol 1.1): 1D/3D textures, CopyResource / CopySubresourceRegion /
//! ResolveSubresource / GenerateMips, 3D UpdateSubresource, Map(READ) of staging
//! resources as a real GPU readback (with an executor attached), the *Get* state queries
//! (AddRef'd references from the context's holds), GS/HS/DS/CS bindings kept for Get*,
//! and Set/GetPrivateData(+Interface) on every object.
//!
//! D3D11.1 (what Qt's RHI requires): the immediate context is an
//! ID3D11DeviceContext1 (ranged `*SetConstantBuffers1` recorded as offset/size
//! SetConstantBuffer, the `*1` copy/update variants, discard hints), and
//! CheckFeatureSupport(D3D11_OPTIONS) reports constant buffer offsetting and partial
//! constant buffer updates.
//!
//! Protocol 1.3: compute shaders, unordered access views (buffers: typed, raw,
//! structured; textures: 1D/2D, arrays, 3D), CS* bindings, Dispatch(Indirect),
//! OMSetRenderTargetsAndUnorderedAccessViews (pixel-shader UAVs), ClearUnorderedAccess-
//! View*, CopyStructureCount, typed-UAV format support (FORMAT_SUPPORT2), all recorded
//! for the executor (no CPU shadow: Map(READ) of a staging copy reads the GPU result).
//!
//! COM vtables come from windows-rs metadata; every method is implemented in
//! `generated.rs` (scripts/gen-d3d-impls.py) with safe defaults, forwarding the methods
//! implemented here to the hooks below.

#![allow(
    clippy::missing_safety_doc,
    clippy::too_many_arguments,
    reason = "COM method implementations: their contract is the D3D11/DXGI interface's, and their parameter lists mirror it"
)]

#[rustfmt::skip]
#[path = "generated.rs"]
mod generated;

use crate::bstats::CountedLock as _;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D10::{
    ID3D10BlendState1, ID3D10Buffer, ID3D10DepthStencilState, ID3D10DepthStencilView,
    ID3D10Device1, ID3D10GeometryShader, ID3D10InputLayout, ID3D10Multithread, ID3D10PixelShader,
    ID3D10Predicate, ID3D10Query, ID3D10RasterizerState, ID3D10RenderTargetView,
    ID3D10SamplerState, ID3D10ShaderResourceView1, ID3D10Texture1D, ID3D10Texture2D,
    ID3D10Texture3D, ID3D10VertexShader,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_MANUAL_RESET, CreateWaitableTimerExW, GetCurrentProcess, SetEvent,
    SetWaitableTimer, TIMER_ALL_ACCESS,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows_core::*;

use vmmate_gpucmd::cmd::{self as gc, ShaderStage};
use vmmate_gpucmd::presentwait::Cause;
use vmmate_gpucmd::ring::ring_bytes;

use crate::recorder::{
    Async, FenceTicket, HEAP_SIZE, Kick, Mapping, RING_CAPACITY, RING_CAPACITY_KICK_ASYNC,
    Recorder, Region, RingReserve, SavedState, Target, Upload, Volume,
};
use crate::vblank::{self, FramePacer, Pace, VBlankClock};

/// Log, once per method, that an app called something vmmate-d3d does not implement
/// yet. The run log becomes the exact to-do list for the next milestone.
pub(crate) fn nyi(method: &'static str) {
    use std::collections::HashSet;
    use std::sync::OnceLock;
    static SEEN: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let first = SEEN
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .map(|mut s| s.insert(method))
        .unwrap_or(false);
    if first {
        log_line(&format!("not yet implemented {method}"));
    }
}

/// Log (once per method and error code) a hand-written method that fails: apps give up
/// on a device after a failed call without saying which (ANGLE: "No available
/// renderers"). Success costs one branch.
pub(crate) fn traced<T>(method: &'static str, r: Result<T>) -> Result<T> {
    // Success codes travel as errors too (GetData's S_FALSE: not done yet).
    if let Err(e) = &r
        && e.code().is_err()
    {
        failed(method, e.code());
    }
    r
}

pub(crate) fn traced_hr(method: &'static str, hr: HRESULT) -> HRESULT {
    if hr.is_err() {
        failed(method, hr);
    }
    hr
}

fn failed(method: &'static str, hr: HRESULT) {
    use std::collections::HashSet;
    use std::sync::OnceLock;
    static SEEN: OnceLock<Mutex<HashSet<(&'static str, i32)>>> = OnceLock::new();
    let first = SEEN
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .map(|mut s| s.insert((method, hr.0)))
        .unwrap_or(false);
    if first {
        log_line(&format!("{method} failed: {:#010x}", hr.0 as u32));
    }
}

/// How many rejected texture descriptions a process logs (`log_rejected`).
const REJECTED_LOG_MAX: usize = 16;

/// The description of a texture creation refused with E_INVALIDARG, for the first
/// REJECTED_LOG_MAX refusals of the process: `traced` names only the method and the HRESULT,
/// which does not tell an app's probe from a description VMMate wrongly refuses
/// (2026-10-20: FFXIV's DX11 client stays black after one refused CreateTexture2D).
fn log_rejected(method: &str, t: &crate::resdesc::Tex) {
    static SEEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < REJECTED_LOG_MAX {
        log_line(&format!("{method} refused (E_INVALIDARG): {t:?}"));
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: Some collects every [`log_line`] this thread writes.
    pub(crate) static LOG_CAPTURE: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// One diagnostic line to stderr and, with `VMMATE_D3D_LOG=<file>` set, appended to that
/// file with the process id: processes started without a console (Chromium's GPU process,
/// GUI apps) have no stderr that reaches the run log. stderr takes vmmate-gpucmd's
/// `diag::line` (Wine's `__wine_dbg_write`, one write, errors ignored: never the panicking
/// `eprintln!`, as this also runs in the panic hook); the file takes one append of the whole
/// line, errors ignored.
pub(crate) fn log_line(msg: &str) {
    #[cfg(test)]
    LOG_CAPTURE.with_borrow_mut(|c| {
        if let Some(c) = c {
            c.push(msg.to_owned());
        }
    });
    vmmate_gpucmd::diag::line("vmmate-d3d: ", format_args!("{msg}"));
    if let Some(path) = std::env::var_os("VMMATE_D3D_LOG")
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        use std::io::Write;
        let _ = f.write_all(format!("{:5} {msg}\n", std::process::id()).as_bytes());
    }
}

/// With `VMMATE_D3D_DUMP=<dir>` set, keep every distinct shader an app creates as
/// `<dir>/<kind>-<fnv64>.dxbc` (kind vs, ps, gs, cs, hs or ds): the real-world corpus the DXBC parser, decoder and
/// Metal translator are tested on.
fn dump_shader(kind: &str, bytes: &[u8]) {
    let Some(dir) = std::env::var_os("VMMATE_D3D_DUMP") else {
        return;
    };
    let hash = crate::recorder::dump_hash(bytes);
    let path = std::path::Path::new(&dir).join(format!("{kind}-{hash:016x}.dxbc"));
    if !path.exists() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(path, bytes);
    }
}

// ---------------------------------------------------------------- formats

fn format_info(f: DXGI_FORMAT) -> (u32, u32) {
    crate::format::format_info(f.0 as u32)
}

fn row_pitch(f: DXGI_FORMAT, width: u32) -> u32 {
    crate::format::row_pitch(f.0 as u32, width)
}

fn row_count(f: DXGI_FORMAT, height: u32) -> u32 {
    crate::format::row_count(f.0 as u32, height)
}

/// Byte offset of texel column `x` (a multiple of the block width) in a row of `f`.
fn x_offset(f: DXGI_FORMAT, x: u32) -> usize {
    let (bytes, block) = format_info(f);
    (x / block.max(1)) as usize * bytes as usize
}

fn f32_to_f16(v: f32) -> u16 {
    let b = v.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xff) as i32 - 127 + 15;
    let man = b & 0x7f_ffff;
    if exp <= 0 {
        sign
    } else if exp >= 31 {
        sign | 0x7c00
    } else {
        sign | ((exp as u16) << 10) | (man >> 13) as u16
    }
}

fn f16_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = i32::from((h >> 10) & 0x1f);
    let man = f32::from(h & 0x3ff);
    sign * match exp {
        0 => man * (1.0 / 16_777_216.0), // subnormal: man * 2^-24
        31 => {
            if man == 0.0 {
                f32::INFINITY
            } else {
                0.0 // NaN shows as black
            }
        }
        e => (1.0 + man / 1024.0) * f32::powi(2.0, e - 15),
    }
}

/// Linear 0..1 to an 8-bit sRGB code (clamped; NaN is 0).
fn linear_to_srgb8(v: f32) -> u8 {
    let v = if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) };
    let s = if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0 + 0.5) as u8
}

/// R16G16B16A16_FLOAT rows (`pitch` bytes apart, scRGB linear) as RGBA8 sRGB rows of
/// `w` pixels (alpha linear). The GDI fallback of an FP16 swap chain only.
///
/// # Safety
/// `src` points to `h` rows of `pitch` bytes, each holding at least `w` 8-byte texels.
unsafe fn fp16_to_srgb8(src: *const u8, pitch: usize, w: usize, h: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        // SAFETY: row y of the caller's mapping (see the function's contract).
        let row = unsafe { std::slice::from_raw_parts(src.add(y * pitch), w * 8) };
        for px in row.as_chunks::<8>().0 {
            let c = |i: usize| f16_to_f32(u16::from_le_bytes([px[i], px[i + 1]]));
            out.push(linear_to_srgb8(c(0)));
            out.push(linear_to_srgb8(c(2)));
            out.push(linear_to_srgb8(c(4)));
            out.push((c(6).clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
        }
    }
    out
}

/// One texel of `color` (RGBA floats) in format `f`; empty if unsupported.
fn pack(f: DXGI_FORMAT, c: [f32; 4]) -> Vec<u8> {
    let u8c = |x: f32| (x.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    match f.0 {
        27..=32 => vec![u8c(c[0]), u8c(c[1]), u8c(c[2]), u8c(c[3])], // R8G8B8A8
        87 | 90 | 91 => vec![u8c(c[2]), u8c(c[1]), u8c(c[0]), u8c(c[3])], // B8G8R8A8
        88 | 92 | 93 => vec![u8c(c[2]), u8c(c[1]), u8c(c[0]), 255],  // B8G8R8X8
        24 | 25 => {
            let q = |x: f32, m: f32| (x.clamp(0.0, 1.0) * m + 0.5) as u32;
            let v = q(c[0], 1023.0)
                | (q(c[1], 1023.0) << 10)
                | (q(c[2], 1023.0) << 20)
                | (q(c[3], 3.0) << 30);
            v.to_le_bytes().to_vec()
        }
        10 => c
            .iter()
            .flat_map(|x| f32_to_f16(*x).to_le_bytes())
            .collect(),
        2 => c.iter().flat_map(|x| x.to_le_bytes()).collect(),
        61 | 65 => vec![u8c(if f.0 == 65 { c[3] } else { c[0] })],
        41 => c[0].to_le_bytes().to_vec(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------- present

type PresentFn = unsafe extern "C" fn(HWND, *const u8, u32, u32) -> i32;

/// Whether the display driver is winemac.drv (a visible desktop, `display: "desktop"`)
/// rather than winemagic (headless frames): Presents then draw into the window with GDI.
/// `VMMATE_D3D_GDI_PRESENT=1` forces it (A/B). Decided once per process.
fn desktop_display() -> bool {
    static DESKTOP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DESKTOP.get_or_init(|| {
        if std::env::var("VMMATE_D3D_GDI_PRESENT").is_ok_and(|v| v == "1") {
            return true;
        }
        // SAFETY: a user32 call without arguments (loads the display driver) and a module
        // lookup.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow();
            GetModuleHandleW(w!("winemac.drv")).is_ok()
        }
    })
}

/// winemagic.drv's present entry (headless display); None when another driver runs.
fn winemagic_present() -> Option<PresentFn> {
    // SAFETY: plain module/proc lookups; the signature is fixed by winemagic.drv.spec.
    unsafe {
        let m = GetModuleHandleW(w!("winemagic.drv")).ok()?;
        let p = GetProcAddress(m, s!("magic_present_bgra"))?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            PresentFn,
        >(p))
    }
}

// ---------------------------------------------------------------- devices not counted

/// A device pointer that holds no reference: what the data behind a resource keeps, so a
/// resource the app released but a view still uses does not count on the device (D3D11's
/// app-visible counts). The COM objects over the data, and the views, hold the device.
pub struct WeakDev(std::mem::ManuallyDrop<ID3D11Device>);

impl WeakDev {
    fn new(d: &ID3D11Device) -> WeakDev {
        // SAFETY: the same interface pointer without a reference of its own, never
        // released (ManuallyDrop); used only while an object holding the device lives.
        WeakDev(std::mem::ManuallyDrop::new(unsafe {
            ID3D11Device::from_raw(d.as_raw())
        }))
    }
}

impl std::ops::Deref for WeakDev {
    type Target = ID3D11Device;
    fn deref(&self) -> &ID3D11Device {
        &self.0
    }
}

// ---------------------------------------------------------------- GPU command ring

/// The device's recorder, shared by the device, the immediate context and every object
/// (which emits `Destroy` from its `Drop`). Never lock it while releasing a COM object:
/// the release may re-enter through `Drop`.
pub(crate) type Gpu = Arc<Mutex<Recorder>>;

/// One of this DLL's COM objects handed to another thread (a queue job).
pub(crate) struct SendCom<T>(pub(crate) T);
// SAFETY: used only for our own D3D11 objects, which are free-threaded (state behind locks,
// multithread-protected context). The `T: Interface` bound only keeps non-COM types out; it
// does not tell our objects from an app's (an app can implement any COM interface, and its
// objects may be apartment-bound), so each caller must wrap only objects this DLL created.
unsafe impl<T: Interface> Send for SendCom<T> {}

thread_local! {
    /// The component mapping the next CreateShaderResourceView on this thread takes
    /// ([`with_srv_swizzle`]).
    static SRV_SWIZZLE: std::cell::Cell<[u8; 4]> =
        const { std::cell::Cell::new(vmmate_gpucmd::cmd::swizzle::IDENTITY) };
}

/// Runs `f` (one CreateShaderResourceView of our device on this thread) with the view's
/// components read through `swizzle` (D3D12 `Shader4ComponentMapping` as protocol 1.11
/// selectors; buffer views ignore it). D3D11 itself has no such mapping.
pub(crate) fn with_srv_swizzle<R>(swizzle: [u8; 4], f: impl FnOnce() -> R) -> R {
    SRV_SWIZZLE.with(|c| c.set(swizzle));
    let r = f();
    SRV_SWIZZLE.with(|c| c.set(vmmate_gpucmd::cmd::swizzle::IDENTITY));
    r
}

/// Runs `f` on the recorder (no-op if the lock is poisoned). A wait `f` left for the end of its
/// lock scope (F3, `Recorder::wait_completed_after`) runs once the lock is released.
pub(crate) fn rec<R>(gpu: &Gpu, f: impl FnOnce(&mut Recorder) -> R) -> Option<R> {
    rec_counted(gpu, crate::bstats::Lock::Recorder, f)
}

/// [`rec`] for a D3D9 device's recorder: a contended lock counts under `lock_waits_d9`.
pub(crate) fn rec_d9<R>(gpu: &Gpu, f: impl FnOnce(&mut Recorder) -> R) -> Option<R> {
    rec_counted(gpu, crate::bstats::Lock::D9, f)
}

fn rec_counted<R>(
    gpu: &Gpu,
    which: crate::bstats::Lock,
    f: impl FnOnce(&mut Recorder) -> R,
) -> Option<R> {
    let (out, t) = rec_ticket_counted(gpu, which, f)?;
    if let Some(t) = t {
        wait_ticket(gpu, &t);
    }
    Some(out)
}

/// [`rec`] that hands the deferred wait (F3) back instead of waiting: for a caller that holds
/// another lock around this one and waits after releasing that too (D3D12's replay lock).
#[must_use = "the deferred wait must run before the caller returns to the app"]
pub(crate) fn rec_ticket<R>(
    gpu: &Gpu,
    f: impl FnOnce(&mut Recorder) -> R,
) -> Option<(R, Option<FenceTicket>)> {
    rec_ticket_counted(gpu, crate::bstats::Lock::Recorder, f)
}

fn rec_ticket_counted<R>(
    gpu: &Gpu,
    which: crate::bstats::Lock,
    f: impl FnOnce(&mut Recorder) -> R,
) -> Option<(R, Option<FenceTicket>)> {
    let d = diag();
    if which == crate::bstats::Lock::Recorder && d & DIAG_BSTATS != 0 {
        crate::bstats::add(crate::bstats::col::LOCK_TAKES_D11, 1);
    }
    let out = {
        let mut r =
            crate::unlocked_wait::lock_counted(gpu, crate::unlocked_wait::Which::Recorder, which)
                .ok()?;
        r.begin_unlocked();
        let out = f(&mut r);
        r.publish_draw_need();
        (out, r.end_unlocked())
    };
    if d & (DIAG_BSTATS | DIAG_UNLOCKED_WAIT) == DIAG_BSTATS | DIAG_UNLOCKED_WAIT
        && crate::unlocked_wait::due(std::time::Duration::from_secs(10))
    {
        log_line(&crate::unlocked_wait::line());
    }
    Some(out)
}

const DIAG_BSTATS: u8 = 1;
const DIAG_UNLOCKED_WAIT: u8 = 2;
const DIAG_READ: u8 = 0x80;

/// With `recorder::lean_calls`: `bstats::on` and `unlocked_wait::on`, read once (0: not yet).
static DIAG: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `bstats::on()` (`DIAG_BSTATS`) and `unlocked_wait::on()` (`DIAG_UNLOCKED_WAIT`) for a
/// recorder scope: one cached byte with `recorder::lean_calls`, else both read per call (in
/// tests always: counting is per thread there).
fn diag() -> u8 {
    let live =
        || u8::from(crate::bstats::on()) | u8::from(crate::unlocked_wait::on()) << 1 | DIAG_READ;
    if cfg!(test) || !crate::recorder::lean_calls() {
        return live();
    }
    match DIAG.load(Ordering::Relaxed) {
        0 => {
            let d = live();
            DIAG.store(d, Ordering::Relaxed);
            d
        }
        d => d,
    }
}

/// `VMMATE_RING_SPACE_WAIT=1`: the reserve a D3D11 face keeps beside `gpu`
/// ([`Recorder::ring_reserve`]; None with the switch off, and then no lock is taken for it).
fn ring_reserve_of(gpu: &Gpu) -> Option<Arc<RingReserve>> {
    if !ring_space_wait_switch() {
        return None;
    }
    rec(gpu, |r| r.ring_reserve()).flatten()
}

/// Before `gpu`'s lock, for a call that pushes about `need` bytes: waits for ring room with no
/// lock held ([`crate::recorder::reserve_ring`]). Nothing without a reserve (switch off). `res`
/// is `gpu`'s own: the borrow of `gpu` keeps the ring its cursors live in alive.
fn ring_room(gpu: &Gpu, res: Option<&RingReserve>, need: usize) {
    if let Some(res) = res {
        crate::recorder::reserve_ring(res, need as u64, |n| {
            rec(gpu, |r| r.reserve_target(n)).flatten()
        });
    }
}

/// [`rec`] for a create (or update) that pushes about `ring` bytes and stages `heap` bytes in the
/// upload heap: with a reserve (`VMMATE_RING_SPACE_WAIT=1`) it waits for ring room and then for
/// heap room with the recorder unlocked ([`crate::recorder::with_heap_room`], which checks the
/// heap in the same lock scope as `f`, so a heap with room costs no extra lock); without one it
/// is `rec`.
fn rec_staged<R>(
    gpu: &Gpu,
    res: Option<&RingReserve>,
    ring: usize,
    heap: u64,
    f: impl FnOnce(&mut Recorder) -> R,
) -> Option<R> {
    if res.is_none() {
        return rec(gpu, f);
    }
    ring_room(gpu, res, ring);
    crate::recorder::with_heap_room(heap, f, |g| rec(gpu, |r| g(r)), |t| wait_ticket(gpu, t))
}

/// Waits for `t` with no lock held (F3). `gpu` is the recorder that issued it: the borrow keeps
/// it alive for the wait.
pub(crate) fn wait_ticket(gpu: &Gpu, t: &FenceTicket) -> bool {
    let _issuer = gpu;
    // SAFETY: `gpu`, borrowed for this call, keeps the recorder that issued `t` alive.
    unsafe { t.wait() }
}

thread_local! {
    /// F3: the memory of this thread's last readback with the lock released, kept for the
    /// next one (at most [`RB_KEEP`] bytes).
    static RB_MEM: std::cell::RefCell<Option<Mapping>> = const { std::cell::RefCell::new(None) };
}

/// Readback memory kept per thread between Maps (F3).
const RB_KEEP: usize = 16 << 20;

/// Producer memory of at least `len` bytes for a readback (F3): this thread's kept mapping
/// when it is large enough, else a fresh one.
fn rb_memory(len: usize) -> Option<Mapping> {
    let len = len.checked_next_multiple_of(gc::BUFFER_MEMORY_ALIGN as usize)?;
    if let Some(m) = RB_MEM.with(|c| c.borrow_mut().take_if(|m| m.len() >= len)) {
        // zeros, as a fresh mapping and main's heap readback give, if the executor skips the copy
        // SAFETY: the kept mapping is this thread's alone and holds at least `len` bytes; the
        // GPU finished with it (kept only after its readback's fence completed).
        unsafe { std::ptr::write_bytes(m.as_ptr(), 0, len) };
        return Some(m);
    }
    virtual_alloc(len)
}

/// Keeps `mem` (whose readback completed) for this thread's next readback.
fn rb_keep(mem: Mapping) {
    if mem.len() <= RB_KEEP {
        RB_MEM.with(|c| {
            let mut c = c.borrow_mut();
            if c.as_ref().is_none_or(|k| k.len() < mem.len()) {
                *c = Some(mem);
            }
        });
    }
}

unsafe fn virtual_free(p: *mut u8, _len: usize) {
    // SAFETY: `p` came from VirtualAlloc(MEM_RESERVE | MEM_COMMIT) in `virtual_alloc`.
    let _ = unsafe { VirtualFree(p.cast(), 0, MEM_RELEASE) };
}

/// Committed, zeroed, page-aligned memory (shared with the unix side: same address space).
pub(crate) fn virtual_alloc(len: usize) -> Option<Mapping> {
    virtual_alloc_with(len, virtual_free)
}

/// [`virtual_alloc`] released by `free` (which must release it with virtual_free).
fn virtual_alloc_with(len: usize, free: unsafe fn(*mut u8, usize)) -> Option<Mapping> {
    // SAFETY: plain allocation call; the result is checked.
    let p = unsafe { VirtualAlloc(None, len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    if p.is_null() {
        return None;
    }
    // SAFETY: VirtualAlloc returned `len` zeroed read/write bytes, released by `free`
    // (virtual_free, per this function's contract).
    Some(unsafe { Mapping::from_raw(p.cast(), len, free) })
}

/// KA1: one live device per process holds the 16 MiB ring ([`RING_CAPACITY_KICK_ASYNC`]);
/// the others, and every 32-bit process, keep 4 MiB (12 MiB more
/// per device, resident once the ring wraps). Set while that ring lives.
static LARGE_RING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

unsafe fn virtual_free_large(p: *mut u8, len: usize) {
    // SAFETY: forwarded: `p` came from virtual_alloc_with (VirtualAlloc).
    unsafe { virtual_free(p, len) };
    LARGE_RING.store(false, std::sync::atomic::Ordering::Release);
}

/// The 16 MiB ring if this process may take it now (64-bit, no other live device holds it),
/// else None (the caller allocates the 4 MiB one).
fn large_ring() -> Option<Mapping> {
    use std::sync::atomic::Ordering;
    if !cfg!(target_pointer_width = "64")
        || LARGE_RING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        return None;
    }
    let m = virtual_alloc_with(ring_bytes(RING_CAPACITY_KICK_ASYNC), virtual_free_large);
    if m.is_none() {
        LARGE_RING.store(false, Ordering::Release);
    }
    m
}

/// winemagic.drv's GPU executor entry points (absent until the Metal executor lands):
/// `magic_gpu_attach(ring, ring_len, heap, heap_len) -> handle` (0 = unavailable),
/// `magic_gpu_kick(handle)` (synchronous: consumes everything committed) and
/// `magic_gpu_detach(handle)` (drains, waits for the GPU, forgets the mappings).
type GpuAttachFn = unsafe extern "C" fn(*mut u8, u64, *mut u8, u64) -> u64;
type GpuHandleFn = unsafe extern "C" fn(u64);
/// `magic_gpu_wait(handle, fence, timeout_ms) -> completed fence` (blocks until the fence
/// completed on the GPU or the timeout; `u64::MAX` once the executor is gone). Its
/// presence also says the executor reports fences when the GPU finishes them (older
/// winemagic builds only did so at the next kick).
type GpuWaitFn = unsafe extern "C" fn(u64, u64, u32) -> u64;
/// `magic_gpu_kick_async(handle, present_hwnd)`: wakes the executor's own thread and
/// returns at once (`present_hwnd`: the window of a Present in what was committed, 0 if
/// none; winemagic looks up its placement on the calling thread). Its presence says the
/// executor runs asynchronously; `magic_gpu_kick` then stays the synchronous kick.
type GpuKickAsyncFn = unsafe extern "C" fn(u64, u64);

/// Blocking fence waits on this device's executor.
#[derive(Clone, Copy)]
pub(crate) struct FenceWait {
    wait: GpuWaitFn,
    handle: u64,
}

impl FenceWait {
    /// The last completed fence once `value` completed or `timeout_ms` passed
    /// ([`vmmate_gpucmd::ring::WAIT_REMOVED`] once the consumer removed the device and the
    /// fence did not complete; `u64::MAX` once the executor is gone).
    pub(crate) fn wait(&self, value: u64, timeout_ms: u32) -> u64 {
        // SAFETY: winemagic.drv export with this signature; a stale handle (executor
        // detached) is answered with u64::MAX.
        unsafe { (self.wait)(self.handle, value, timeout_ms) }
    }

    /// Tests: a wait answered by `wait` (handle 0).
    #[cfg(test)]
    pub(crate) fn test(wait: GpuWaitFn) -> FenceWait {
        FenceWait { wait, handle: 0 }
    }
}

pub(crate) fn winemagic_proc(name: PCSTR) -> Option<unsafe extern "system" fn() -> isize> {
    // SAFETY: plain module/proc lookups.
    unsafe { GetProcAddress(winemagic_module()?, name) }
}

/// For tests that need winemagic.drv's GPU executor and display (readbacks of GPU work,
/// fullscreen and modes, shared handles, the Wine DXGI route): true when the executor
/// answers (its `magic_gpu_attach` export), else a line naming the skipped test and false, so
/// the test returns. Detected at run time: the Mac's engine has it and runs them; a plain
/// Wine (linux-pregate.sh) skips them.
#[cfg(test)]
pub(crate) fn executor_or_skip(test: &str) -> bool {
    if winemagic_proc(s!("magic_gpu_attach")).is_some() {
        return true;
    }
    eprintln!("{test}: skipped: no GPU executor (winemagic.drv's magic_gpu_attach is absent)");
    false
}

/// For tests whose assertions read no GPU result: recordings (what the device records for the
/// executor, `Recorder::test_draws` or the commands on the ring), or answers the device gives
/// from its own tables once an executor is there (shared-handle refusals). With winemagic's
/// executor the test runs on it. Without one (plain Wine, linux-pregate.sh) the
/// devices this thread creates while the guard lives get the stand-in executor: the in-process
/// drain marked `executor = true`, whose consumer reports the current protocol minor
/// (`vmmate_gpucmd::VERSION_MINOR`), so the routes only an executor takes are recorded.
/// Nothing runs on a GPU (a readback reads nothing real), so tests that check GPU results
/// keep [`executor_or_skip`]. Opt-in per test; a line names the test. Not for Direct3D 9:
/// `d3d9::com::vmmate_enabled` decides once per process from the first device's executor,
/// so its probe runs [`without_stand_in`].
#[cfg(test)]
pub(crate) fn executor_or_stand_in(test: &str) -> StandIn {
    if winemagic_proc(s!("magic_gpu_attach")).is_some() {
        return StandIn(false);
    }
    eprintln!("{test}: stand-in executor (no GPU: the test reads no GPU result)");
    STAND_IN.set(true);
    StandIn(true)
}

/// Tests: `f` with this thread's stand-in off, for a probe that decides once per process
/// (`d3d9::com::vmmate_enabled`, which Direct3DCreate9, D3D8 and DirectDraw all ask).
#[cfg(test)]
pub(crate) fn without_stand_in<T>(f: impl FnOnce() -> T) -> T {
    let was = STAND_IN.replace(false);
    let r = f();
    STAND_IN.set(was);
    r
}

/// [`executor_or_stand_in`]'s guard: the stand-in ends with it.
#[cfg(test)]
pub(crate) struct StandIn(bool);

#[cfg(test)]
impl Drop for StandIn {
    fn drop(&mut self) {
        if self.0 {
            STAND_IN.set(false);
        }
    }
}

/// The executor-dependent default switches, in one list: each picks a route only where there
/// is an executor (without one the CPU route runs whatever it says), so a test that reaches
/// its decision unpinned passes on plain Wine and fails on the engine once the default
/// changes (GI1's flip, 2026-11-12). Each entry is the switch and whether the calling thread
/// pinned it; its decision point calls [`executor_switch`] before it looks at the executor.
/// Every new switch that only an executor's route reads goes in this list, with a per-thread
/// pin for tests and the [`executor_switch`] call at its decision point. A switch read once per
/// process has no per-thread pin: it is listed with [`once_per_process`] and calls no
/// [`executor_switch`] (tests choose its route per recorder instead).
#[cfg(test)]
const EXECUTOR_SWITCHES: &[(&str, Pinned)] = &[
    ("VMMATE_D3D11_GPU_INDIRECT", crate::indirect::pinned),
    (
        "VMMATE_D3D11_INDIRECT_RESCUE",
        crate::indirect::rescue_pinned,
    ),
    // read once per process (OnceLock, `ring_space_wait_switch`), no per-thread test pin: only an
    // asynchronous executor's recorder takes its route (`new_gpu`); the recorder tests set it per
    // recorder (`Recorder::set_ring_space_wait`, `set_ring_reserve`)
    ("VMMATE_RING_SPACE_WAIT", once_per_process),
];

/// [`EXECUTOR_SWITCHES`]' pin of a switch read once per process: no thread can pin it, and its
/// decision point reports nothing.
#[cfg(test)]
fn once_per_process() -> bool {
    true
}

/// Whether the calling thread pinned a switch.
#[cfg(test)]
type Pinned = fn() -> bool;

/// Tests: this thread reached the route decision of switch `name` (in [`EXECUTOR_SWITCHES`]).
/// Unpinned, one line per thread and switch names the test (libtest names its thread after
/// it); linux-pregate.sh's d3d_wine stage fails on that line.
#[cfg(test)]
fn executor_switch(name: &str) {
    thread_local! {
        static SEEN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    let i = EXECUTOR_SWITCHES
        .iter()
        .position(|(n, _)| *n == name)
        .expect("a switch in EXECUTOR_SWITCHES");
    if EXECUTOR_SWITCHES[i].1() || SEEN.get() & (1 << i) != 0 {
        return;
    }
    SEEN.set(SEEN.get() | (1 << i));
    eprintln!(
        "{}: unpinned executor switch {name} (pin it: the route it picks depends on the executor)",
        std::thread::current().name().unwrap_or("<unnamed>")
    );
}

/// winemagic.drv, loaded first if this process has not used the display yet: an app may
/// create its Direct3D device (or probe Direct3DCreate9) before any window or DC exists,
/// and user32 loads the display driver only on first use. Asking for the desktop
/// window is that first use; loading the module by name is the fallback.
fn winemagic_module() -> Option<HMODULE> {
    // SAFETY: plain module lookups and a user32 call without arguments.
    unsafe {
        if let Ok(m) = GetModuleHandleW(w!("winemagic.drv")) {
            return Some(m);
        }
        let _ = windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow();
        if let Ok(m) = GetModuleHandleW(w!("winemagic.drv")) {
            return Some(m);
        }
        windows::Win32::System::LibraryLoader::LoadLibraryW(w!("winemagic.drv")).ok()
    }
}

/// winemagic.drv's `magic_gpu_window_layer(hwnd, enable)`: Presents of a desktop (winemac)
/// window go into a Metal layer of its client area; None on engines
/// without it.
type WindowLayerFn = unsafe extern "C" fn(HWND, i32) -> i32;

fn winemagic_window_layer() -> Option<WindowLayerFn> {
    static F: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let p = *F.get_or_init(|| {
        if std::env::var("VMMATE_D3D_DESKTOP_GDI").is_ok_and(|v| v == "1") {
            return None; // A/B: the readback path
        }
        let m = winemagic_module()?;
        // SAFETY: a plain export lookup.
        unsafe { GetProcAddress(m, s!("magic_gpu_window_layer")) }.map(|f| f as usize)
    });
    let p = p?;
    // SAFETY: the export's signature is fixed by winemagic.drv.spec (cdecl: ptr long -> long).
    Some(unsafe { std::mem::transmute::<usize, WindowLayerFn>(p) })
}

/// Detaches the executor when the kick hook is dropped (before the mappings are freed).
struct Detach(u64, GpuHandleFn);

impl Drop for Detach {
    fn drop(&mut self) {
        // SAFETY: handle from magic_gpu_attach, detached exactly once.
        unsafe { (self.1)(self.0) }
        crate::stats::detached();
    }
}

/// `VMMATE_D3D_ASYNC=0`: the executor stays synchronous.
fn async_off() -> bool {
    std::env::var("VMMATE_D3D_ASYNC").is_ok_and(|v| v == "0")
}

/// Whether [`executor_async`] can succeed for a device attached now: not switched off, and
/// winemagic has the asynchronous kick and the blocking fence wait (checked before the ring is
/// sized).
fn async_executor_available() -> bool {
    !async_off()
        && winemagic_proc(s!("magic_gpu_kick_async")).is_some()
        && winemagic_proc(s!("magic_gpu_wait")).is_some()
}

/// The asynchronous executor hooks for a recorder: winemagic's `magic_gpu_kick_async`
/// (when this winemagic has it and `VMMATE_D3D_ASYNC` is not `0`) and the blocking fence
/// wait.
fn executor_async(handle: u64, wait: FenceWait) -> Option<Async> {
    if async_off() {
        return None;
    }
    // SAFETY: signature fixed by the winemagic.drv spec (GpuKickAsyncFn).
    let kick = unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, GpuKickAsyncFn>(winemagic_proc(
            s!("magic_gpu_kick_async"),
        )?)
    };
    Some(Async {
        // SAFETY: the handle stays attached while the recorder (and so these hooks)
        // lives: the synchronous kick hook, which detaches on drop, is dropped with it.
        kick: Box::new(move |hwnd| {
            ftrace::ev(ftrace::Ev::Kick, u64::from(hwnd != 0));
            // SAFETY: as above.
            unsafe { kick(handle, hwnd) }
        }),
        wait: Box::new(move |value, ms| wait.wait(value, ms)),
    })
}

/// Attaches the ring to winemagic's executor; `None` if winemagic has none. Also returns
/// the blocking fence wait when this winemagic has it.
fn executor_kick(r: &Recorder) -> Option<(Kick, Option<FenceWait>)> {
    // SAFETY: signatures fixed by the winemagic.drv spec (see the type aliases).
    let (attach, kick, detach) = unsafe {
        (
            std::mem::transmute::<unsafe extern "system" fn() -> isize, GpuAttachFn>(
                winemagic_proc(s!("magic_gpu_attach"))?,
            ),
            std::mem::transmute::<unsafe extern "system" fn() -> isize, GpuHandleFn>(
                winemagic_proc(s!("magic_gpu_kick"))?,
            ),
            std::mem::transmute::<unsafe extern "system" fn() -> isize, GpuHandleFn>(
                winemagic_proc(s!("magic_gpu_detach"))?,
            ),
        )
    };
    let (ring, ring_len) = r.ring_memory();
    let (heap, heap_len) = r.heap_memory();
    // SAFETY: both mappings stay valid until the hook (and with it `Detach`) is dropped.
    // Nothing else touches them during the call (vmm_gpu_attach's contract): `r` is the
    // recorder `new_gpu` has just made and still holds as a local, shared with no thread
    // (Direct3D 11 and 9 devices both come through new_gpu).
    let handle = unsafe { attach(ring, ring_len as u64, heap, heap_len as u64) };
    if handle == 0 {
        return None;
    }
    let guard = Detach(handle, detach);
    // the stats line (OBS1): its writer runs while an executor is attached
    crate::stats::attached(|f| spawn_pinned("vmmate-stats", f));
    let fence_wait = winemagic_proc(s!("magic_gpu_wait")).map(|p| FenceWait {
        // SAFETY: signature fixed by the winemagic.drv spec (GpuWaitFn).
        wait: unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, GpuWaitFn>(p) },
        handle,
    });
    let kick: Kick = Box::new(move || {
        // Use the whole guard: with edition-2021+ disjoint captures, `guard.0` alone would
        // capture only the u64 and drop the guard (detaching the executor) right here.
        let guard = &guard;
        // SAFETY: live handle (guard not yet dropped).
        unsafe { kick(guard.0) }
    });
    Some((kick, fence_wait))
}

/// `VMMATE_GPU_KICK_ASYNC=1` (KA1, default off; docs/designs/gpu-kick-async.md): with an
/// asynchronous executor, a 16 MiB ring for one device ([`large_ring`]), and a full ring wakes
/// the executor and waits only for space
/// ([`Recorder::set_kick_async`]). The unix side reads the same switch (vmmate-display).
fn kick_async_switch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_GPU_KICK_ASYNC"))
}

/// `VMMATE_RING_SPACE_WAIT=1` (default off; docs/designs/gpu-kick-async.md): with an
/// asynchronous executor a full ring waits for space ([`Recorder::set_ring_space_wait`]) on the
/// 4 MiB ring too, with or without KA1. The unix side reads the same switch (vmmate-display).
fn ring_space_wait_switch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_RING_SPACE_WAIT"))
}

/// `VMMATE_D3D11_REQUIRE_EXECUTOR` (default on, `=0` rescues the drain device and
/// `S_FALSE` probes): D3D11/10/12 devices without a GPU executor and capability-only
/// null-`ppDevice` probes (`D3D12CreateDevice`, native i386 `D3D11CreateDevice`) are refused
/// with `DXGI_ERROR_UNSUPPORTED`, instead of an in-process drain that discards draws and
/// dispatches (while CPU-backed operations can still work without a GPU). Tests opt in per
/// thread (`REQUIRE_EXECUTOR`).
fn require_executor() -> bool {
    #[cfg(test)]
    {
        REQUIRE_EXECUTOR.get()
    }
    #[cfg(not(test))]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| crate::allon::on("VMMATE_D3D11_REQUIRE_EXECUTOR"))
    }
}

/// Whether a new device without an executor is refused: D3D_DRIVER_TYPE_NULL keeps its
/// device, which renders nothing on Windows either.
fn refuses_without_executor(require: bool, executor: bool, driver: D3D_DRIVER_TYPE) -> bool {
    require && !executor && driver != D3D_DRIVER_TYPE_NULL
}

/// Capability-only null-`ppDevice` probe (`S_FALSE` on Windows) under
/// `VMMATE_D3D11_REQUIRE_EXECUTOR`: when off, returns `S_FALSE` without allocating; otherwise
/// checks `new_gpu()` once and drops the temporary recorder on return (no `Device`, no cache).
/// `require_async` rejects a synchronous executor (non-null native i386 adapter).
fn probe_executor_capability(what: &str, require_async: bool) -> HRESULT {
    if !require_executor() {
        return S_FALSE;
    }
    let Some((gpu, executor, _)) = new_gpu() else {
        return E_OUTOFMEMORY;
    };
    if executor && (!require_async || rec(&gpu, |r| r.is_async()).unwrap_or(false)) {
        return S_FALSE;
    }
    let reason = if !executor {
        "no GPU executor attached"
    } else {
        "GPU executor is synchronous (native adapter requires async)"
    };
    log_line(&format!(
        "{what} probe refused (DXGI_ERROR_UNSUPPORTED): {reason}; \
         VMMATE_D3D11_REQUIRE_EXECUTOR=0 restores S_FALSE without one"
    ));
    DXGI_ERROR_UNSUPPORTED
}

/// A recorder for a new device, with its executor attached (or the in-process drain
/// while there is none). Returns whether a real executor is attached, and its blocking
/// fence wait (None: fences are reported at submission, see [`Device::fence_wait`]).
pub(crate) fn new_gpu() -> Option<(Gpu, bool, Option<FenceWait>)> {
    let kick_async = kick_async_switch();
    #[cfg(test)]
    let (attach, stand_in) = (!NO_EXECUTOR.get(), STAND_IN.get());
    #[cfg(not(test))]
    let (attach, stand_in) = (true, false);
    let large = (kick_async && attach && async_executor_available())
        .then(large_ring)
        .flatten();
    let ring = match large {
        Some(m) => m,
        None => virtual_alloc(ring_bytes(RING_CAPACITY))?,
    };
    let heap = virtual_alloc(HEAP_SIZE)?;
    let mut r = Recorder::new(ring, heap).ok()?;
    r.set_a8_r8(crate::format::a8_as_r8());
    let (kick, executor, wait) = match attach.then(|| executor_kick(&r)).flatten() {
        Some((k, w)) => (k, true, w),
        None => (r.drain_kick()?, stand_in, None),
    };
    r.set_kick(kick);
    if executor && crate::hdr::enabled() {
        crate::hdr::note_executor_minor(r.consumer_minor());
    }
    if let Some(a) = wait.and_then(|w| executor_async(w.handle, w)) {
        r.set_async(a);
        r.set_kick_async(kick_async);
        r.set_ring_space_wait(ring_space_wait_switch());
        if ring_space_wait_switch()
            && let Some(w) = wait
        {
            r.set_ring_reserve(Arc::new(move |value, ms| w.wait(value, ms)));
        }
        log_line(if kick_async {
            "executor: asynchronous (own thread, frames in flight bounded by the frame latency; \
             VMMATE_GPU_KICK_ASYNC: a full ring waits for space, not for the drain)"
        } else {
            "executor: asynchronous (own thread, frames in flight bounded by the frame latency)"
        });
        if crate::unlocked_wait::on()
            && let Some(w) = wait
        {
            r.set_unlocked_wait(Some(Arc::new(move |value, ms| w.wait(value, ms))));
            log_line("executor: fence waits leave the device locks (VMMATE_D3D_UNLOCKED_WAIT=1)");
        }
        if crate::app_latency::on()
            && let Some(w) = wait
        {
            r.set_app_wait(Some(Arc::new(move |value, ms| w.wait(value, ms))));
            log_line(
                "executor: D3D12 Presents wait for the frame latency on the app's thread \
                 (VMMATE_D3D12_APP_LATENCY=0 turns it off)",
            );
        }
    }
    static RING_WAIT: std::sync::Once = std::sync::Once::new();
    RING_WAIT.call_once(|| {
        log_line(&format!(
            "ring-wait: v1 mode={} kick_async={}",
            if ring_space_wait_switch() && r.is_async() {
                "space"
            } else {
                "drain"
            },
            u8::from(kick_async)
        ))
    });
    Some((Arc::new(Mutex::new(r)), executor, wait))
}

/// `IDXGIDevice3::EnqueueSetEvent`'s waiter: events to set (and ID3D11Fence values to signal,
/// ID3D11DeviceContext4::Signal) once a fence completes, done by one thread per device that
/// blocks in `magic_gpu_wait` (started on first use; no polling). Event handles are
/// duplicates owned here.
#[derive(Default)]
struct EventWaiter {
    queue: Mutex<EventQueue>,
    cv: Condvar,
}

#[derive(Default)]
struct EventQueue {
    /// (fence, what completes with it), fences ascending.
    items: VecDeque<(u64, Done)>,
    started: bool,
    stop: bool,
}

/// Names thread `h` with kernelbase's SetThreadDescription, looked up at run time (older
/// systems and Wine versions without it: unnamed).
fn set_thread_name(h: HANDLE, name: &str) {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    type SetDesc = unsafe extern "system" fn(HANDLE, PCWSTR) -> HRESULT;
    static FUNC: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let f = FUNC.get_or_init(|| {
        // SAFETY: plain lookups of a loaded system module's export.
        unsafe {
            let m = GetModuleHandleW(windows::core::w!("kernelbase.dll")).ok()?;
            GetProcAddress(m, windows::core::s!("SetThreadDescription")).map(|p| p as usize)
        }
    });
    if let Some(f) = *f {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: SetThreadDescription's signature; a NUL-terminated name; a live handle.
        let _ = unsafe { std::mem::transmute::<usize, SetDesc>(f)(h, PCWSTR(wide.as_ptr())) };
    }
}

/// Starts a detached thread that keeps this DLL loaded while it runs: the module is
/// referenced before the thread starts and released as it exits (FreeLibraryAndExitThread),
/// so an app's FreeLibrary of d3d11.dll while the thread is still blocked cannot unload the
/// code it runs. False when no thread could be started.
pub(crate) fn spawn_pinned(name: &str, f: Box<dyn FnOnce() + Send>) -> bool {
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::{
        FreeLibraryAndExitThread, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GetModuleHandleExW,
    };
    use windows::Win32::System::Threading::{CreateThread, THREAD_CREATION_FLAGS};
    type Job = (Box<dyn FnOnce() + Send>, usize);
    unsafe extern "system" fn trampoline(p: *mut c_void) -> u32 {
        // SAFETY: the box `spawn_pinned` handed over, taken once.
        let (f, module) = *unsafe { Box::from_raw(p.cast::<Job>()) };
        // a panic must not unwind out of a thread procedure
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        // SAFETY: the reference taken in `spawn_pinned`; nothing of this module runs after it.
        unsafe { FreeLibraryAndExitThread(HMODULE(module as *mut c_void), 0) }
    }
    let mut module = HMODULE::default();
    // SAFETY: an address inside this module (this function); out pointer.
    let pinned = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            PCWSTR(spawn_pinned as *const () as *const u16),
            &mut module,
        )
    };
    if pinned.is_err() {
        return false;
    }
    let job: *mut Job = Box::into_raw(Box::new((f, module.0 as usize)));
    // SAFETY: the trampoline takes ownership of `job` when the thread starts.
    match unsafe {
        CreateThread(
            None,
            64 * 1024,
            Some(trampoline),
            Some(job as *const c_void),
            THREAD_CREATION_FLAGS(0),
            None,
        )
    } {
        Ok(h) => {
            // named, for thread dumps (SetThreadDescription where the system has it); then
            // our handle of the new thread goes
            set_thread_name(h, name);
            // SAFETY: our handle of the new thread.
            let _ = unsafe { CloseHandle(h) };
            true
        }
        Err(_) => {
            // SAFETY: not handed over; the module reference taken above.
            unsafe {
                drop(Box::from_raw(job));
                let _ = FreeLibrary(module);
            }
            false
        }
    }
}

/// Longest single wait in the waiter thread (it rechecks `stop` in between).
const EVENT_WAIT_MS: u32 = 250;

/// What completes with a GPU fence value in the [`EventWaiter`].
enum Done {
    /// An event handle we own (a duplicate): set and closed.
    Event(usize),
    /// An ID3D11Fence reaches this value (ID3D11DeviceContext4::Signal).
    Fence(Arc<d3d12::FenceInner>, u64),
}

impl Done {
    fn run(self) {
        match self {
            Done::Event(h) => set_and_close(h),
            Done::Fence(f, v) => f.complete(v),
        }
    }

    /// The device was removed before the value completed: whoever waits is released, and a fence
    /// reads `u64::MAX`, never the value its GPU work did not reach.
    fn removed(self) {
        match self {
            Done::Event(h) => set_and_close(h),
            Done::Fence(f, _) => f.poison(),
        }
    }
}

impl EventWaiter {
    /// Sets `event` (a handle we own) once fence `value` completed.
    fn push(self: &Arc<Self>, wait: FenceWait, value: u64, event: HANDLE) {
        self.push_done(wait, value, Done::Event(event.0 as usize));
    }

    /// Runs `d` once fence `value` completed (values ascend in submission order, so the queue
    /// stays sorted).
    fn push_done(self: &Arc<Self>, wait: FenceWait, value: u64, d: Done) {
        let Ok(mut q) = self.queue.lock() else {
            d.run();
            return;
        };
        q.items.push_back((value, d));
        if !q.started {
            q.started = true;
            let me = self.clone();
            // keeps the DLL loaded while it waits (vmmate-d3d-events)
            if !spawn_pinned("vmmate-d3d-events", Box::new(move || me.run(wait))) {
                // No thread: report at submission, as before.
                q.started = false;
                for (_, d) in q.items.drain(..) {
                    d.run();
                }
                return;
            }
        }
        drop(q);
        self.cv.notify_one();
    }

    fn run(&self, wait: FenceWait) {
        loop {
            let (next, stop) = {
                let Ok(mut q) = self.queue.lock() else { return };
                while q.items.is_empty() && !q.stop {
                    q = match self.cv.wait(q) {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                }
                match q.items.front() {
                    Some(&(v, _)) => (v, q.stop),
                    None => return, // stopped, nothing left
                }
            };
            // Stopping (the device is gone): its work completes anyway; set everything.
            // WAIT_REMOVED is past every fence value too: a removed device releases its
            // events here, and its fences read as removed (`Done::removed`).
            let done = if stop {
                u64::MAX
            } else {
                wait.wait(next, EVENT_WAIT_MS)
            };
            let ready: Vec<Done> = {
                let Ok(mut q) = self.queue.lock() else { return };
                let n = q.items.iter().take_while(|(v, _)| *v <= done).count();
                q.items.drain(..n).map(|(_, d)| d).collect()
            };
            for d in ready {
                if done == vmmate_gpucmd::ring::WAIT_REMOVED {
                    d.removed();
                } else {
                    d.run();
                }
            }
        }
    }

    fn stop(&self) {
        if let Ok(mut q) = self.queue.lock() {
            q.stop = true;
        }
        self.cv.notify_all();
    }
}

/// Sets and closes an event handle we own (a duplicate).
fn set_and_close(h: usize) {
    let h = HANDLE(h as *mut c_void);
    // SAFETY: a handle we duplicated and own; closed exactly once.
    unsafe {
        let _ = SetEvent(h);
        let _ = CloseHandle(h);
    }
}

/// Emits `Destroy` for GPU objects when their last COM reference goes.
macro_rules! gpu_object {
    ($($t:ident),* $(,)?) => {$(
        impl Drop for $t {
            fn drop(&mut self) {
                rec(&self.gpu, |r| r.destroy(self.id));
            }
        }
    )*};
}

impl Drop for Texture2DData {
    fn drop(&mut self) {
        shared::drop_holder(self);
        rec(&self.gpu, |r| {
            if self.shared.as_ref().is_some_and(|s| !s.keyed()) {
                r.unmark_plain_shared();
            }
            r.destroy(self.id);
            if self.chroma != 0 {
                r.destroy(self.chroma);
            }
        });
    }
}

/// Slots of the references the immediate context holds on bound objects (D3D11 keeps
/// bound objects alive, so their `Destroy` follows their unbinding).
/// They also answer the *Get* state queries (save/restore by overlays), for all six
/// stages; GS/HS/DS bindings are held for that only (not recorded); CS ones are recorded.
mod hold {
    use vmmate_gpucmd::cmd::limits;
    const STAGES: usize = 6;
    pub const VB: usize = 0;
    pub const IB: usize = 16;
    pub const LAYOUT: usize = 17;
    /// + stage
    pub const SHADER: usize = 18;
    pub const BLEND: usize = SHADER + STAGES;
    pub const DEPTH: usize = BLEND + 1;
    pub const RAST: usize = DEPTH + 1;
    pub const RTV: usize = RAST + 1;
    pub const DSV: usize = RTV + limits::RENDER_TARGETS as usize;
    /// + stage * 14 + slot
    pub const CB: usize = DSV + 1;
    /// + stage * 16 + slot
    pub const SAMPLER: usize = CB + STAGES * limits::CONSTANT_BUFFERS as usize;
    /// + stage * 128 + slot
    pub const SRV: usize = SAMPLER + STAGES * limits::SAMPLERS as usize;
    /// Pixel-stage UAVs (OMSetRenderTargetsAndUnorderedAccessViews), + slot.
    pub const PS_UAV: usize = SRV + STAGES * limits::SHADER_RESOURCES as usize;
    /// Compute-stage UAVs, + slot.
    pub const CS_UAV: usize = PS_UAV + limits::UAVS as usize;
    /// Stream-output targets (kept for SOGetTargets; stream output is not executed), + slot.
    pub const SO: usize = CS_UAV + limits::UAVS as usize;
    pub const COUNT: usize = SO + 4;
}

/// Index of the per-stage hold tables (the wire stage number, 0..6).
fn stage_slot(s: ShaderStage) -> usize {
    s as usize
}

// ---------------------------------------------------------------- private data

enum PrivateValue {
    Bytes(Vec<u8>),
    /// SetPrivateDataInterface; a null interface is an entry too (reads back as null).
    Iface(Option<IUnknown>),
}

/// One object's Set/GetPrivateData(+Interface) store (D3D11/DXGI semantics, as Wine's:
/// null data removes the entry; an interface entry holds a reference and reads back as
/// an AddRef'd pointer). Linear search: objects carry a handful of entries at most
/// (typically a debug name).
#[derive(Default)]
pub struct Private(Mutex<Vec<(GUID, PrivateValue)>>);

impl Private {
    /// Replaces (or with `None` removes) the entry; the old one is released after the
    /// lock (releasing an interface may re-enter).
    /// Whether an entry was there.
    fn replace(&self, guid: GUID, v: Option<PrivateValue>) -> bool {
        let old = self.0.lock().ok().and_then(|mut m| {
            let old = m
                .iter()
                .position(|(g, _)| *g == guid)
                .map(|i| m.swap_remove(i));
            m.extend(v.map(|v| (guid, v)));
            old
        });
        old.is_some()
    }
    /// Null data (or size 0) removes the entry: S_FALSE when there was none.
    fn set(&self, guid: *const GUID, size: u32, data: *const c_void) -> Result<()> {
        // SAFETY: GUID pointer from the caller (checked for null).
        let guid = *unsafe { guid.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        if data.is_null() || size == 0 {
            return if self.replace(guid, None) {
                Ok(())
            } else {
                Err(S_FALSE.into())
            };
        }
        // SAFETY: the app passes `size` readable bytes at `data`.
        let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, size as usize) };
        self.replace(guid, Some(PrivateValue::Bytes(bytes.to_vec())));
        Ok(())
    }
    fn set_interface(&self, guid: *const GUID, unk: Ref<IUnknown>) -> Result<()> {
        // SAFETY: as `set`.
        let guid = *unsafe { guid.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        self.replace(guid, Some(PrivateValue::Iface(unk.as_ref().cloned())));
        Ok(())
    }
    fn get(&self, guid: *const GUID, size: *mut u32, data: *mut c_void) -> Result<()> {
        // SAFETY: as `set`.
        let guid = *unsafe { guid.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        if size.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let m = self.0.lock().map_err(|_| Error::from(E_FAIL))?;
        let Some((_, v)) = m.iter().find(|(g, _)| *g == guid) else {
            // SAFETY: checked non-null.
            unsafe { *size = 0 };
            return Err(DXGI_ERROR_NOT_FOUND.into());
        };
        let need = match v {
            PrivateValue::Bytes(b) => b.len(),
            PrivateValue::Iface(_) => std::mem::size_of::<*mut c_void>(),
        } as u32;
        // SAFETY: `size` checked non-null; `data`, when non-null, holds `*size` writable
        // bytes (API contract), and we write at most `need <= *size` of them.
        unsafe {
            if data.is_null() {
                *size = need;
                return Ok(());
            }
            if *size < need {
                *size = need;
                return Err(DXGI_ERROR_MORE_DATA.into());
            }
            *size = need;
            match v {
                PrivateValue::Bytes(b) => {
                    std::ptr::copy_nonoverlapping(b.as_ptr(), data as *mut u8, b.len())
                }
                PrivateValue::Iface(u) => (data as *mut *mut c_void)
                    .write_unaligned(u.clone().map_or(std::ptr::null_mut(), |u| u.into_raw())),
            }
        }
        Ok(())
    }
}

macro_rules! private_hooks {
    ($($imp:ident),* $(,)?) => {$(
        impl $imp {
            fn set_private_data(&self, g: *const GUID, n: u32, d: *const c_void) -> Result<()> {
                self.private.set(g, n, d)
            }
            fn set_private_data_interface(&self, g: *const GUID, u: Ref<IUnknown>) -> Result<()> {
                self.private.set_interface(g, u)
            }
            fn get_private_data(&self, g: *const GUID, n: *mut u32, d: *mut c_void) -> Result<()> {
                self.private.get(g, n, d)
            }
        }
    )*};
}

// ---------------------------------------------------------------- objects

pub(crate) fn env_screen() -> (u32, u32) {
    vmmate_brand::var("VMMATE_SCREEN")
        .ok()
        .and_then(|v| {
            let size = v.split('@').next()?;
            let (w, h) = size.split_once(['x', 'X'])?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        })
        .unwrap_or((1920, 1080))
}

fn set_name(dst: &mut [u16], s: &str) {
    for (d, c) in dst
        .iter_mut()
        .zip(s.encode_utf16().chain(std::iter::once(0)))
    {
        *d = c;
    }
}

#[implement(IDXGIFactory7)]
pub struct Factory {
    private: Private,
}

#[implement(IDXGIAdapter4)]
pub struct Adapter {
    factory: IDXGIFactory2,
    /// The output object while anyone holds it: EnumOutputs and GetContainingOutput
    /// hand out the same one, as DXGI does (weak: the output holds its adapter).
    output: Mutex<Option<windows_core::Weak<IDXGIOutput6>>>,
    private: Private,
}

#[implement(IDXGIOutput6)]
pub struct Output {
    adapter: IDXGIAdapter1,
    private: Private,
}

#[implement(IDXGISwapChain4, composition::IVmmCompositionSwapChain)]
pub struct SwapChain {
    factory: IDXGIFactory2,
    device: IUnknown,
    /// The window (null for a composition swap chain: `comp` says where it is shown).
    hwnd: HWND,
    /// CreateSwapChainForComposition's swap chains: the compositor's target and the held
    /// Present (`composition.rs`); None for window swap chains.
    comp: Option<Arc<Mutex<composition::CompState>>>,
    desc: Mutex<DXGI_SWAP_CHAIN_DESC1>,
    /// Buffer 0 (hidden from the app's count with `VMMATE_D3D11_VIEW_REFS`, `refs::Kept`).
    buffer: Mutex<Option<refs::Kept<ID3D11Texture2D>>>,
    /// Buffers 1.. of sequential swap chains (read-only to the app: GetBuffer only).
    extra: Mutex<Vec<Option<refs::Kept<ID3D11Texture2D>>>>,
    /// Frame pacing against the virtual display's vblanks ([`vblank`]).
    pacer: Mutex<FramePacer>,
    /// The frame latency waitable object (swap chains created with
    /// DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT): a manual-reset waitable timer,
    /// armed at every Present for the instant the frame queue has room again. No thread.
    waitable: Option<Waitable>,
    /// IDXGISwapChain2::SetSourceSize (0 x 0: the whole buffer).
    source: Mutex<(u32, u32)>,
    /// IDXGISwapChain1::SetBackgroundColor (r, g, b, a; Office's UI sets it on every flip
    /// swap chain). Kept for GetBackgroundColor: our buffers always cover the window, so the
    /// colour has nothing to fill.
    background: Mutex<[f32; 4]>,
    /// Desktop (winemac) display: the CPU-readable copies Presents are read back through
    /// before they are drawn into the window with GDI ([`SwapChain_Impl::gdi_present`]).
    staging: Mutex<Option<DesktopStaging>>,
    /// Desktop display with the executor: whether the window's Presents go into a Metal
    /// layer of its client area (decided at the first Present; [`winemagic_window_layer`]).
    layer: std::sync::OnceLock<bool>,
    /// HDR1: SetColorSpace1 / SetHDRMetaData (`VMMATE_HDR=1`, com/hdr.rs).
    hdr: Mutex<hdr::HdrState>,
    /// PC1's present waits by cause (`VMMATE_PRESENT_CAP=log|1`, [`crate::pwait`]).
    pw: vmmate_gpucmd::presentwait::Counters,
    /// SetFullscreenState and ResizeTarget state (`fullscreen.rs`).
    fs: fullscreen::FsCore,
    /// The creation's fullscreen description (GetFullscreenDesc, `gamma.rs`).
    full_desc: DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    /// Dirty rectangles presented and buffers 1.. handed out: what [`Self::flip_model`] reads
    /// besides the description, kept as the WoW64 provider keeps it (present_flags::Turns).
    turns: Mutex<gc::present_flags::Turns>,
    /// A Direct3D 12 swap chain (created on one of our D3D12 command queues): its flip-model
    /// buffers rotate, and Presents are ordered with the queue's work (`d3d12::Chain`).
    d12: Option<d3d12::Chain>,
    private: Private,
}

impl Drop for SwapChain {
    /// Gives the window back as the app had it (a swap chain released while fullscreen,
    /// e.g. at a device reset) and releases its Metal layer (winemac's client surface
    /// over the window).
    fn drop(&mut self) {
        self.restore_window();
        if self.layer.get() == Some(&true)
            && let Some(f) = winemagic_window_layer()
        {
            // SAFETY: the export takes any window handle.
            unsafe { f(self.hwnd, 0) };
        }
        if let Some(comp) = &self.comp {
            composition::release_layer(comp);
        }
    }
}

/// The desktop present's readback pair: Present N copies into `tex[N % 2]` (the readback
/// is issued right behind the copy, read-ahead) and draws `tex[(N - 1) % 2]`, whose
/// readback had a frame to land: the Map does not wait for the GPU.
struct DesktopStaging {
    tex: [ID3D11Texture2D; 2],
    key: (u32, u32, DXGI_FORMAT),
    /// Copies issued so far.
    frames: u64,
}

/// `VMMATE_D3D_DESKTOP_SYNC=1`: the desktop present draws the frame just copied (waits for
/// the GPU each Present, no frame of latency), for A/B against the pipelined default.
fn desktop_sync() -> bool {
    static SYNC: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SYNC.get_or_init(|| std::env::var("VMMATE_D3D_DESKTOP_SYNC").is_ok_and(|v| v == "1"))
}

/// An owned kernel timer handle.
struct Waitable(HANDLE);

impl Drop for Waitable {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

impl Waitable {
    fn new() -> Option<Self> {
        // SAFETY: plain call; the result is checked.
        let h = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_MANUAL_RESET,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok()?;
        let w = Waitable(h);
        w.signal_at(0, 0);
        Some(w)
    }
    /// Unsignalled until `at` (ns on [`now_ns`]'s clock), signalled from then on.
    fn signal_at(&self, at: u64, now: u64) {
        // Relative due times are negative, in 100 ns units; -1 = "now".
        let due = -((at.saturating_sub(now) / 100).max(1) as i64);
        // SAFETY: valid timer handle, due time on the stack.
        let _ = unsafe { SetWaitableTimer(self.0, &due, 0, None, None, false) };
    }
}

/// Monotonic nanoseconds (QueryPerformanceCounter): one vblank grid for every swap chain
/// and output, and frame statistics in QPC units.
pub(crate) fn now_ns() -> u64 {
    let (mut c, f) = (0i64, qpc_frequency());
    // SAFETY: valid out pointer.
    let _ = unsafe { QueryPerformanceCounter(&mut c) };
    (c.max(0) as u128 * 1_000_000_000 / f as u128) as u64
}

fn qpc_frequency() -> u64 {
    use std::sync::OnceLock;
    static F: OnceLock<u64> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: valid out pointer.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        if f > 0 { f as u64 } else { 10_000_000 }
    })
}

fn ns_to_qpc(ns: u64) -> i64 {
    (ns as u128 * qpc_frequency() as u128 / 1_000_000_000) as i64
}

/// The display's refresh clock: the virtual display's (`VMMATE_SCREEN=<w>x<h>@<hz>`, default
/// 60 Hz), or with `VMMATE_VSYNC=real` the real display's once the executor reports it
/// ([`vsync`], VS1).
pub(crate) fn display_clock() -> VBlankClock {
    vsync::clock()
}

/// Rev 2.9: the display as the WoW64 native front's DisplayBlock describes it; `modes`
/// receives the mode list the block points at (the caller keeps it alive across the probe).
#[cfg(target_arch = "x86")]
pub(crate) fn display_block(modes: &mut Vec<[u32; 4]>) -> vmmate_d3d_w64abi::DisplayBlock {
    let id = crate::gpuident::get();
    let (dedicated, shared) = hostcaps::video_memory();
    let cur = sysmodes::current();
    *modes = sysmodes::all()
        .iter()
        .map(|m| [m.width, m.height, m.bpp, m.hz])
        .collect();
    modes.truncate(vmmate_d3d_w64abi::MAX_MODES as usize);
    let split = |v: u64| [v as u32, (v >> 32) as u32];
    let mut name = [0u8; 128];
    let n = id.name.len().min(127);
    name[..n].copy_from_slice(&id.name.as_bytes()[..n]);
    // SAFETY: plain call.
    let monitor = unsafe {
        windows::Win32::Graphics::Gdi::MonitorFromPoint(
            POINT::default(),
            windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTOPRIMARY,
        )
    };
    vmmate_d3d_w64abi::DisplayBlock {
        vendor: id.vendor,
        device: id.device,
        subsys: id.subsys,
        revision: id.revision,
        driver_version: split(id.driver_version),
        dedicated: split(dedicated),
        shared: split(shared),
        current: [cur.width, cur.height, cur.bpp, cur.hz],
        hz: display_clock().hz(),
        monitor: monitor.0 as usize as u32,
        qpc_frequency: split(qpc_frequency()),
        modes: modes.as_ptr() as usize as u32,
        mode_count: modes.len() as u32,
        name,
    }
}

/// `NtDelayExecution(alertable, relative 100 ns units as a negative due time)`.
type NtDelayFn = unsafe extern "system" fn(u8, *const i64) -> i32;

/// ntdll's `NtDelayExecution`, looked up once.
fn nt_delay() -> Option<NtDelayFn> {
    use std::sync::OnceLock;
    static F: OnceLock<Option<NtDelayFn>> = OnceLock::new();
    *F.get_or_init(|| {
        // SAFETY: plain module/proc lookups; the export has this signature.
        unsafe {
            let p = GetProcAddress(
                GetModuleHandleW(w!("ntdll.dll")).ok()?,
                s!("NtDelayExecution"),
            )?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                NtDelayFn,
            >(p))
        }
    })
}

/// Sleeps (never spins) until `t` on [`now_ns`]'s clock. Through `NtDelayExecution` with
/// its 100 ns resolution, which VMMate's ntdll serves with an uncoalesced timer (patch
/// 0025): paced Presents return within ~0.05 ms of the vblank instead
/// of the ~1 ms late (p99 several ms) of `std::thread::sleep`'s high-resolution waitable
/// timer, a wineserver timer object with millisecond granularity.
/// Performance mode interp's just-in-time start: after a Present recorded the frame
/// its pacing queued ([`vblank::FramePacer::fg_queued`]), sleeps until the next frame should
/// start (bounded by one slot, never under the pacer's lock) and records the Present's return
/// for the limiter. Nothing when this Present queued no frame (a DO_NOT_WAIT retry, a test).
pub(crate) fn fg_sleep(
    pacer: &std::sync::Mutex<vblank::FramePacer>,
    f: &vmmate_upscale::profile::fg::Fg,
) {
    let now = now_ns();
    let Some(Some((vblank, sync))) = pacer.lock().ok().map(|mut p| p.fg_take_queued()) else {
        return;
    };
    let wake = pacer
        .lock()
        .ok()
        .and_then(|p| p.fg_wake(f, now, vblank, sync));
    if let Some(t) = wake {
        sleep_until(t);
    }
    let end = now_ns();
    if let Ok(mut p) = pacer.lock() {
        p.fg_exit(end, end.saturating_sub(now) * u64::from(wake.is_some()));
    }
}

pub(crate) fn sleep_until(t: u64) {
    loop {
        let now = now_ns();
        if now >= t {
            return;
        }
        let d = t - now;
        match nt_delay() {
            Some(f) => {
                let due = -(d.div_ceil(100).min(i64::MAX as u64) as i64);
                // SAFETY: due time on the stack; non-alertable.
                unsafe { f(0, &due) };
            }
            None => std::thread::sleep(std::time::Duration::from_nanos(d)),
        }
    }
}

#[implement(
    ID3D11Device5,
    IDXGIDevice4,
    ID3D10Device1,
    ID3D10Multithread,
    windows::Win32::Graphics::Direct3D11on12::ID3D11On12Device2
)]
pub struct Device {
    adapter: IDXGIAdapter1,
    level: D3D_FEATURE_LEVEL,
    flags: u32,
    /// IDXGIDevice1::SetMaximumFrameLatency (0: DXGI's default, 3).
    max_latency: AtomicU32,
    /// `VMMATE_D3D11_CAPS=next` (docs/designs/d3d11-caps.md): the D3D11 answers and methods
    /// of d3d11caps.rs. Read at creation; tests set it per device.
    pub(crate) caps11_next: AtomicBool,
    context: Mutex<Option<ID3D11DeviceContext>>,
    gpu: Gpu,
    /// The executor's progress and GPU-state words, read without the recorder's lock: a
    /// removed device ([`Device::removed`]). `gpu` owns the ring, so the cell never outlives it.
    progress: Option<vmmate_gpucmd::ProgressCell>,
    /// `VMMATE_RING_SPACE_WAIT=1`: `gpu`'s reserve before the lock ([`ring_room`], [`rec_staged`];
    /// None with the switch off).
    reserve: Option<Arc<RingReserve>>,
    /// A GPU executor consumes the ring (else M1's CPU present path stays in charge).
    executor: bool,
    /// The executor's blocking fence wait. With it, event queries and `EnqueueSetEvent`
    /// complete when the GPU has finished the work; without it (no executor, or an
    /// older winemagic), at submission.
    fence_wait: Option<FenceWait>,
    events: Arc<EventWaiter>,
    /// Blend, depth-stencil, rasterizer and sampler states by description.
    states: StateCache,
    /// ID3D10Multithread / ID3D11Multithread: Enter/Leave's recursive lock, which the
    /// immediate context's methods take while protection is on.
    pub(crate) mt: Arc<mt::MtLock>,
    /// Objects only the context kept at the last release decision (`hidden_refs`), for
    /// AddRef's app-visible count.
    hidden_kept: AtomicU32,
    /// QueryInterface answers ID3D10Device(1): created through d3d10core
    /// (DXGID3D10CreateDevice), or a D3D10 context state was created on it (D3D11.1).
    pub(crate) d3d10: AtomicBool,
    /// A Direct2D render target was made on the device (Wine's d2d1 creates a context state
    /// at feature level 10_0 emulating ID3D11Device1 for each): it may ask for ID3D10Device.
    d2d: AtomicBool,
    /// The device executes a Direct3D 12 device (`d3d12::Core`): its shader creation also takes
    /// DXIL containers (Shader Model 6), which the host translates with vmmate-dxil. Never
    /// set for a device an app made through D3D11CreateDevice.
    pub(crate) d3d12: AtomicBool,
    /// D3D11On12CreateDevice handed this device out (`d3d12::on12`, `VMMATE_D3D11ON12=1`): its
    /// ID3D11On12Device methods work and the app's Flush on its context is counted.
    pub(crate) on12: AtomicBool,
    /// `VMMATE_D3D_DYNPOOL=1`: the pool its dynamic buffers map from (`crate::dynpool`).
    dynpool: Option<Arc<DynPool>>,
    private: Private,
}

/// Devices alive (tests: every device the app releases is freed).
#[cfg(test)]
pub(crate) static LIVE_DEVICES: AtomicUsize = AtomicUsize::new(0);

/// The lib tests run in parallel: a test that reads `LIVE_DEVICES` back or arms a release
/// pause hook (both process-wide) runs alone; every other device-creating test shares.
#[cfg(test)]
pub(crate) mod test_devices {
    use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

    static DEVICES: RwLock<()> = RwLock::new(());

    pub(crate) fn exclusive() -> RwLockWriteGuard<'static, ()> {
        DEVICES.write().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn shared() -> RwLockReadGuard<'static, ()> {
        DEVICES.read().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        #[cfg(test)]
        LIVE_DEVICES.fetch_sub(1, Ordering::SeqCst);
        self.events.stop();
        // NT handles the app closed meanwhile let go of what they kept alive
        shared::sweep(true);
        a8_detach::unregister(&self.gpu);
        // (once per device: process detach may have taken it, `a8_detach`)
        if crate::format::a8_as_r8()
            && let Some(s) = rec(&self.gpu, |r| r.take_a8_summary()).flatten()
        {
            log_line(&s.to_string());
        }
        if let Some(line) = crate::indirect::COUNTS.line() {
            log_line(&line);
        }
        if let Some(line) = crate::d12native::COUNTS.line() {
            log_line(&line);
        }
        if let Some(line) = crate::stall::summary() {
            log_line(&line);
        }
    }
}

/// The `a8-r8 dispatch` lines a dispatch recorded (`Recorder::take_a8_lines`), logged after
/// the recorder's lock (an empty Vec: nothing to do, no allocation).
fn log_a8_lines(lines: Option<Vec<String>>) {
    for l in lines.into_iter().flatten() {
        log_line(&l);
    }
}

/// A texture of app format `f` and shape `t` is being created on device `gpu` (whose recorder
/// `r` is): an A8_UNORM one stored as R8 (`crate::format::a8_as_r8`) counts in the device's
/// exposure, and the device's first logs a line (`a8-r8 device=<n> first ...`, numbered per
/// process; the summary at release or process detach repeats the number) and registers the
/// device for that summary at detach (`a8_detach`). One with the UAV bind flag logs its shape
/// (`crate::recorder::a8_uav_line`, capped per device).
fn note_a8_texture(gpu: &Gpu, r: &mut Recorder, f: DXGI_FORMAT, t: crate::recorder::A8Texture) {
    static DEVICES: AtomicU32 = AtomicU32::new(0);
    if !a8_stored_as_r8(f) {
        return;
    }
    if r.note_a8_texture(t.bind) {
        let n = DEVICES.fetch_add(1, Ordering::Relaxed) + 1;
        r.a8_exposure.device = n;
        a8_detach::register(gpu);
        log_line(&format!(
            "a8-r8 device={n} first A8_UNORM texture stored as R8 (bind {:#x})",
            t.bind
        ));
    }
    let e = r.a8_exposure;
    if let Some(line) = crate::recorder::a8_uav_line(e.device, e.uav, &t) {
        log_line(&line);
    }
}

#[implement(ID3D11DeviceContext4, ID3DUserDefinedAnnotation, ID3D11Multithread)]
pub struct Context {
    device: ID3D11Device,
    /// The device's multithread lock (held by every method while protection is on).
    mt: Arc<mt::MtLock>,
    gpu: Gpu,
    /// `VMMATE_RING_SPACE_WAIT=1`: the device's reserve before the lock
    /// ([`Context_Impl::record_pushing`]; None with the switch off and on replay contexts).
    reserve: Option<Arc<RingReserve>>,
    /// Event and pipeline-statistics GetData without the recorder's lock
    /// (`VMMATE_D3D11_QUERIES=1` with an executor that completes fences on the GPU).
    poll: Option<Box<queries::EventPoll>>,
    rtvs: Mutex<Vec<Option<ID3D11RenderTargetView>>>,
    /// What the bound render targets and depth-stencil view write (set with them,
    /// cleared by ClearState): the SRV binds' hazard check reads it without the recorder.
    outputs: Mutex<Vec<Sub>>,
    /// Mapped subresources, for Unmap.
    maps: Mutex<Vec<Mapped>>,
    /// Readbacks issued when a copy landed in a CPU-readable subresource.
    ahead: Mutex<ReadAhead>,
    /// SetPredication's predicate and value (for GetPredication).
    predication: Mutex<(Option<ID3D11Predicate>, BOOL)>,
    /// The predicate's result equals its value: draws, dispatches and clears are skipped
    /// (set by SetPredication; see `Context_Impl::set_predication`).
    predicated: AtomicBool,
    /// SwapDeviceContextState's active state object (None: the initial state, no object yet).
    state_object: Mutex<Option<ID3DDeviceContextState>>,
    /// The context's own states parked while ExecuteCommandList(restore) runs a list (one
    /// per nesting level): still the context's references, so `hidden_refs` counts their
    /// objects too. Pushed and popped under the recorder lock (lock order: recorder, then
    /// this).
    #[allow(
        clippy::vec_box,
        reason = "boxed as ContextState::parked: moved without a copy"
    )]
    restoring: Mutex<Vec<Box<Parked>>>,
    private: Private,
}

/// Map(READ) without the stall (protocol 1.5): when a copy (or resolve) writes a
/// CPU-readable (staging) subresource, its readback is issued right behind it into
/// memory of its own, and the Map that follows only waits if the GPU has not got there
/// yet (DO_NOT_WAIT: DXGI_ERROR_WAS_STILL_DRAWING instead). Apps read such results a
/// frame or more later (luminance, occlusion, GPU picking), when they are long done.
#[derive(Default)]
struct ReadAhead {
    /// `VMMATE_D3D_READAHEAD=0` turns it off (A/B).
    off: bool,
    /// (resource id, subresource) -> its pending (or consumed, `fence` 0) readback.
    entries: crate::fasthash::FastMap<(u32, u32), Ahead>,
    /// Subresources (0 only: the CPU shadow's) the GPU wrote since their last readback.
    /// Staging resources are written by the GPU only through copies and resolves; the
    /// app's own writes (Map(WRITE), UpdateSubresource) keep the shadow current. FFXIV
    /// reads back three staging textures it only ever fills from the CPU: once per frame,
    /// each a full GPU round trip, for bytes the shadow already held.
    /// Bounded: past its size every subresource counts as written (`crate::retire2::Dirty`).
    gpu_dirty: crate::retire2::Dirty,
    /// Default buffers with CPU access (MapOnDefaultBuffers) that can be written through
    /// UAVs or stream output: the recorder's `uav_writes` at their last readback. A Map
    /// reads back only when it moved since (or a copy wrote the buffer: `gpu_dirty`).
    uav_seen: crate::fasthash::FastMap<u32, u64>,
    /// Such a buffer's readback issued by a Map(DO_NOT_WAIT) (in `entries`): the
    /// `uav_writes` it covers.
    issued: crate::fasthash::FastMap<u32, u64>,
    /// A default texture's readback issued by a Map(DO_NOT_WAIT) (in `entries`): the
    /// recorder's command count just after it (stale once anything else was recorded).
    tex_issued: crate::fasthash::FastMap<(u32, u32), u64>,
    /// Use counter for evicting the least recently used entry.
    clock: u64,
}

struct Ahead {
    /// Page-aligned memory the GPU writes, tightly packed (rows `row_bytes` apart).
    mem: Mapping,
    /// The fence after which `mem` holds the subresource; 0: consumed (spare memory).
    fence: u64,
    row_bytes: usize,
    rows: usize,
    slices: usize,
    used: u64,
    /// Its share of the memory ledger (`crate::retire2`).
    _held: crate::retire2::Held,
}

impl Drop for Context {
    /// Memory the GPU may still write goes to the recorder, freed after its fence; the
    /// references on bound objects are released (after the lock).
    fn drop(&mut self) {
        let held = rec(&self.gpu, |r| std::mem::take(&mut r.holds)).unwrap_or_default();
        release_held(held.ptrs);
        let rtvs = self.rtvs.get_mut().map(std::mem::take).unwrap_or_default();
        drop_context_refs(rtvs);
        let pred = self.predication.get_mut().ok().and_then(|p| p.0.take());
        drop_context_refs(vec![pred]);
        // the active state object (a tallied context reference; its device reference goes
        // with it when the app holds none: the device -> context -> state -> device cycle)
        let st = self.state_object.get_mut().ok().and_then(Option::take);
        drop_context_refs(vec![st]);
        // (empty: ExecuteCommandList's own reference keeps the context while it restores)
        let parked = std::mem::take(self.restoring.get_mut().unwrap_or_else(|e| e.into_inner()));
        for p in parked {
            p.release();
        }
        let entries = self
            .ahead
            .get_mut()
            .map(|ra| std::mem::take(&mut ra.entries))
            .unwrap_or_default();
        if !entries.is_empty() {
            rec(&self.gpu, |r| {
                for a in entries.into_values() {
                    r.retire_memory(a.mem);
                }
            });
        }
    }
}

/// Entries kept at most (each holds a subresource's worth of memory).
const READ_AHEAD_ENTRIES: usize = 32;
/// Larger subresources keep the synchronous readback at Map.
const READ_AHEAD_MAX: usize = 64 << 20;
const MAP_DO_NOT_WAIT: u32 = 0x10_0000; // D3D11_MAP_FLAG_DO_NOT_WAIT
/// ClearView's rectangles upload at most this many bytes at a time.
const CLEAR_BAND: usize = 4 << 20;

/// The subresources of a view of mip `mip` over array slices `first..first + count` (count 0:
/// one) of a resource with `mips` levels and `array` slices.
fn view_subresources(mip: u32, first: u32, count: u32, mips: u32, array: u32) -> Vec<u32> {
    let end = first.saturating_add(count.max(1)).min(array.max(1));
    (first..end)
        .filter_map(|s| s.checked_mul(mips)?.checked_add(mip))
        .collect()
}

/// One mapped subresource. Subresource 0 maps the resource's CPU shadow in place; other
/// subresources map `temp`, a buffer that lives until Unmap (its heap block does not move
/// when this entry does).
struct Mapped {
    id: u32,
    sub: u32,
    ty: D3D11_MAP,
    temp: Option<Vec<u8>>,
    /// Map with a null pointer (MapOnDefaultTextures): where the mapped copy is (address,
    /// row pitch, depth pitch), for Write/ReadFromSubresource.
    cpu: Option<(usize, u32, u32)>,
    /// A null-pointer WRITE map (MapOnDefaultTextures): nothing was read back, each
    /// WriteToSubresource box is uploaded at once, and Unmap uploads nothing.
    direct: bool,
}

/// CPU shadows hold subresource 0 (mip 0 of slice 0) of every texture.
/// The COM object over [`Texture1DData`]. Views keep the data; by default
/// they also keep this object with a reference the app does not see (`ResObj::Held`), as
/// Windows views do, else only weakly, and a view whose object is gone makes a new one over
/// the same data (GetResource).
#[implement(ID3D11Texture1D, IDXGIResource, ID3D10Texture1D)]
pub struct Texture1D(
    Arc<Texture1DData>,
    #[allow(dead_code, reason = "held only for its reference count on the device")] ID3D11Device,
);

impl Texture1D {
    /// The COM object over `d`, holding its device (counted while it lives), with its
    /// null out-pointer guards installed (`retval_guards`).
    fn com(d: Arc<Texture1DData>) -> ID3D11Texture1D {
        let dev = ID3D11Device::clone(&d.device);
        let o: ID3D11Texture1D = Texture1D(d, dev).into();
        retval_guards::install_Texture1D(&o);
        o
    }
}

impl std::ops::Deref for Texture1D {
    type Target = Texture1DData;
    fn deref(&self) -> &Texture1DData {
        &self.0
    }
}

pub struct Texture1DData {
    /// Not counted: the COM object over this data holds the device (`Texture1D::1`).
    device: WeakDev,
    gpu: Gpu,
    id: u32,
    desc: D3D11_TEXTURE1D_DESC,
    data: Mutex<Vec<u8>>,
    private: Private,
    /// Its share of the memory ledger (`crate::retire2`).
    _mem: crate::retire2::Held,
}

/// The COM object over [`Texture2DData`]. Views keep the data; by default
/// they also keep this object with a reference the app does not see (`ResObj::Held`), as
/// Windows views do, else only weakly, and a view whose object is gone makes a new one over
/// the same data (GetResource).
/// IDXGIResource before IDXGISurface1: QueryInterface for their shared bases
/// (IDXGIDeviceSubObject, IDXGIObject) answers the first interface listed that derives
/// from them, and Windows answers the IDXGIResource pointer (d3d11 test_dxgi_resource).
/// IDXGIResource1 (NT shared handles, com/shared.rs) extends it, so that pointer stays first.
#[implement(
    ID3D11Texture2D1,
    IDXGIResource1,
    IDXGISurface1,
    ID3D10Texture2D,
    IDXGIKeyedMutex
)]
pub struct Texture2D(
    Arc<Texture2DData>,
    #[allow(dead_code, reason = "held only for its reference count on the device")] ID3D11Device,
);

impl Texture2D {
    /// The COM object over `d`, holding its device (counted while it lives), with its
    /// null out-pointer guards installed (`retval_guards`).
    fn com(d: Arc<Texture2DData>) -> ID3D11Texture2D {
        let dev = ID3D11Device::clone(&d.device);
        let o: ID3D11Texture2D = Texture2D(d, dev).into();
        retval_guards::install_Texture2D(&o);
        shared::install_qi(&o);
        o
    }
}

impl std::ops::Deref for Texture2D {
    type Target = Texture2DData;
    fn deref(&self) -> &Texture2DData {
        &self.0
    }
}

pub struct Texture2DData {
    /// Not counted: the COM object over this data holds the device (`Texture2D::1`).
    device: WeakDev,
    gpu: Gpu,
    id: u32,
    /// NV12 / P010 (`planar_tex`): the chroma plane's executor texture (`id` is the luma
    /// plane's); 0 for every other format.
    chroma: u32,
    desc: D3D11_TEXTURE2D_DESC,
    pitch: u32,
    data: Mutex<Vec<u8>>,
    /// A swap chain's buffer: render-target views may cast it to its sRGB / linear twin
    /// (DXGI's back buffer cast).
    backbuffer: AtomicBool,
    /// A swap chain buffer's DXGI usage (BACK_BUFFER, READ_ONLY, DISCARD_ON_PRESENT and
    /// the swap chain's BufferUsage); 0: derived from the bind flags.
    dxgi_usage: AtomicU32,
    /// IDXGISurface1::GetDC's DC while handed out (`gdi.rs`).
    gdi: Mutex<Option<gdi::GdiDc>>,
    private: Private,
    /// A shared texture (D3D11_RESOURCE_MISC_SHARED / SHARED_KEYEDMUTEX, `shared.rs`): its
    /// handle and keyed mutex, common to every device's object over it.
    shared: Option<Arc<shared::SharedTex>>,
    /// This object holds the keyed mutex (between its AcquireSync and ReleaseSync).
    km_held: AtomicBool,
    /// Its share of the memory ledger (`crate::retire2`).
    _mem: crate::retire2::Held,
}

/// The COM object over [`Texture3DData`]. Views keep the data; by default
/// they also keep this object with a reference the app does not see (`ResObj::Held`), as
/// Windows views do, else only weakly, and a view whose object is gone makes a new one over
/// the same data (GetResource).
#[implement(ID3D11Texture3D1, IDXGIResource, ID3D10Texture3D)]
pub struct Texture3D(
    Arc<Texture3DData>,
    #[allow(dead_code, reason = "held only for its reference count on the device")] ID3D11Device,
);

impl Texture3D {
    /// The COM object over `d`, holding its device (counted while it lives), with its
    /// null out-pointer guards installed (`retval_guards`).
    fn com(d: Arc<Texture3DData>) -> ID3D11Texture3D {
        let dev = ID3D11Device::clone(&d.device);
        let o: ID3D11Texture3D = Texture3D(d, dev).into();
        retval_guards::install_Texture3D(&o);
        o
    }
}

impl std::ops::Deref for Texture3D {
    type Target = Texture3DData;
    fn deref(&self) -> &Texture3DData {
        &self.0
    }
}

pub struct Texture3DData {
    /// Not counted: the COM object over this data holds the device (`Texture3D::1`).
    device: WeakDev,
    gpu: Gpu,
    id: u32,
    desc: D3D11_TEXTURE3D_DESC,
    pitch: u32,
    data: Mutex<Vec<u8>>,
    private: Private,
    /// Its share of the memory ledger (`crate::retire2`).
    _mem: crate::retire2::Held,
}

/// The COM object over [`BufferData`]. Views keep the data; by default
/// they also keep this object with a reference the app does not see (`ResObj::Held`), as
/// Windows views do, else only weakly, and a view whose object is gone makes a new one over
/// the same data (GetResource).
#[implement(ID3D11Buffer, IDXGIResource, ID3D10Buffer)]
pub struct Buffer(
    Arc<BufferData>,
    /// Its device (counted while it lives; read by a device nudge, `refs::ChildDevice`).
    ID3D11Device,
);

impl Buffer {
    /// The COM object over `d`, holding its device (counted while it lives), with its
    /// null out-pointer guards installed (`retval_guards`).
    fn com(d: Arc<BufferData>) -> ID3D11Buffer {
        let dev = ID3D11Device::clone(&d.device);
        let o: ID3D11Buffer = Buffer(d, dev).into();
        retval_guards::install_Buffer(&o);
        o
    }
}

impl std::ops::Deref for Buffer {
    type Target = BufferData;
    fn deref(&self) -> &BufferData {
        &self.0
    }
}

pub struct BufferData {
    /// Not counted: the COM object over this data holds the device (`Buffer::1`).
    device: WeakDev,
    gpu: Gpu,
    id: u32,
    desc: D3D11_BUFFER_DESC,
    data: Mutex<Vec<u8>>,
    /// Dynamic buffers the app maps in place (protocol 1.4, see [`DynMem`]).
    dynamic: Option<Mutex<DynMem>>,
    private: Private,
    /// Its share of the memory ledger (`crate::retire2`).
    _mem: crate::retire2::Held,
}

/// Smallest dynamic buffer mapped in place: one page of producer memory per version.
/// Smaller ones (constant buffers) go inline in the ring at Unmap, which is as cheap.
const DYN_MIN: u32 = 16 << 10;
/// Versions a dynamic buffer cycles through before a WRITE_DISCARD waits for the GPU.
const DYN_VERSIONS: usize = 8;
/// Regions a dynamic buffer grows to at deferred lists' splices before a DISCARD there waits
/// for submitted work ([`DynMem::map_nowait`]).
const DYN_VERSIONS_SPLICE: usize = 32;

/// A dynamic buffer whose contents the app writes in place (D3D11 Map WRITE_DISCARD /
/// WRITE_NO_OVERWRITE): page-aligned regions of process memory the executor reads
/// directly (`BufferMemory`, nothing copied at Unmap). WRITE_DISCARD moves to a region no
/// queued GPU work reads (renaming, as a driver does); NO_OVERWRITE keeps writing the
/// current one (the app promises not to touch what queued draws read). A region is
/// reusable once the fence recorded when it was left has completed; regions are freed
/// after the buffer's destruction has completed on the GPU.
struct DynMem {
    gpu: Gpu,
    id: u32,
    /// Bytes per region (the buffer size rounded up to the page).
    len: usize,
    /// (region, fence after which no queued work reads it; 0 = never used).
    versions: Vec<(Mapping, u64)>,
    cur: Option<usize>,
    /// The region the executor was last told about.
    sent: Option<usize>,
    /// `VMMATE_D3D_DYNPOOL=1`: the regions come from the device's pool instead (the
    /// fields above stay empty).
    pooled: Option<(Arc<DynPool>, crate::dynpool::PoolBuf)>,
}

/// The device's pool of dynamic-buffer regions (`crate::dynpool`). Lock order: the
/// recorder, then the pool.
struct DynPool {
    gpu: Gpu,
    pool: Mutex<crate::dynpool::Pool>,
}

impl Drop for DynPool {
    fn drop(&mut self) {
        // The last buffer and the device are gone: every region is free once the work
        // recorded so far has completed.
        let Ok(pool) = self.pool.get_mut() else {
            return;
        };
        let regions = pool.drain();
        rec(&self.gpu, |r| {
            for m in regions {
                r.retire_memory(m);
            }
        });
    }
}

impl DynMem {
    /// Mapped in place at least once (the first map copies the buffer's contents).
    fn started(&self) -> bool {
        match &self.pooled {
            Some((_, pb)) => pb.started(),
            None => self.cur.is_some(),
        }
    }

    /// The region to map: `discard` picks one the GPU is done with; the first map gets
    /// one holding `initial` (the buffer's contents so far).
    fn map(&mut self, r: &mut Recorder, discard: bool, initial: &[u8]) -> Option<*mut u8> {
        use crate::dynpool::{How, WaitWhy, stats};
        let t0 = stats::on().then(std::time::Instant::now);
        let took = |how: How| {
            if let Some(t0) = t0 {
                stats::discard(self.id, self.len, how, t0.elapsed());
            }
        };
        if let Some((dp, pb)) = &mut self.pooled {
            let first = !pb.started();
            let mut pool = dp
                .pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (p, how) = pb.map(&mut pool, r, discard, initial, &mut virtual_alloc)?;
            drop(pool);
            if let Some(how) = how
                && !first
            {
                took(how);
            }
            return Some(p);
        }
        let Some(cur) = self.cur else {
            let m = virtual_alloc(self.len)?;
            crate::retire2::add(crate::retire2::Kind::Dyn, self.len);
            let n = initial.len().min(self.len);
            // SAFETY: fresh mapping of `len` bytes; `initial` is ours.
            unsafe { std::ptr::copy_nonoverlapping(initial.as_ptr(), m.as_ptr(), n) };
            self.versions.push((m, 0));
            self.cur = Some(0);
            return Some(self.versions[0].0.as_ptr());
        };
        if !discard {
            return Some(self.versions[cur].0.as_ptr());
        }
        // Work recorded so far may read the current region: it is free after that.
        self.versions[cur].1 = r.work_fence();
        let done = r.completed_fence();
        let (next, how) =
            match (0..self.versions.len()).find(|&i| i != cur && self.versions[i].1 <= done) {
                Some(i) => (i, How::Reuse),
                None if self.versions.len() < DYN_VERSIONS => {
                    self.versions.push((virtual_alloc(self.len)?, 0));
                    crate::retire2::add(crate::retire2::Kind::Dyn, self.len);
                    (self.versions.len() - 1, How::Grow)
                }
                None => {
                    let (i, f) = (0..self.versions.len())
                        .filter(|&i| i != cur)
                        .map(|i| (i, self.versions[i].1))
                        .min_by_key(|&(_, f)| f)?;
                    let why = if f > r.submitted_fence() {
                        WaitWhy::Unsubmitted
                    } else {
                        WaitWhy::Submitted
                    };
                    // the wait's real result, not F3's deferred one (the region goes to the app
                    // only after it): a timed-out wait leaves queued draws reading region `i`,
                    // which is then not the app's
                    if r.wait_dyn_for(f, crate::bstats::col::FW_MAPDYN_NS)
                        || !crate::recorder::grow_after_timeout(r, self.versions.len(), self.len)
                    {
                        (i, How::Wait(why))
                    } else {
                        self.versions.push((virtual_alloc(self.len)?, 0));
                        crate::retire2::add(crate::retire2::Kind::Dyn, self.len);
                        (self.versions.len() - 1, How::Grow)
                    }
                }
            };
        took(how);
        self.cur = Some(next);
        Some(self.versions[next].0.as_ptr())
    }

    /// [`Self::map`] at a deferred list's splice (`deferred::par`), where the stream may be
    /// inside a pass the device recorder does not know about, so nothing here may flush: a
    /// DISCARD never waits for work not yet submitted (a new region is made instead, past
    /// [`DYN_VERSIONS`] up to [`DYN_VERSIONS_SPLICE`]), and waits only for submitted work
    /// beyond that. None: pooled buffers (decided at record time) or out of memory.
    fn map_nowait(&mut self, r: &mut Recorder, discard: bool, initial: &[u8]) -> Option<*mut u8> {
        if self.pooled.is_some() {
            return None;
        }
        let Some(cur) = self.cur else {
            return self.map(r, discard, initial);
        };
        if !discard {
            return Some(self.versions[cur].0.as_ptr());
        }
        self.versions[cur].1 = r.work_fence();
        let done = r.completed_fence();
        let free = (0..self.versions.len()).find(|&i| i != cur && self.versions[i].1 <= done);
        let next = match free {
            Some(i) => i,
            None => {
                let submitted = r.submitted_fence();
                let oldest = (0..self.versions.len())
                    .filter(|&i| i != cur)
                    .map(|i| (i, self.versions[i].1))
                    .min_by_key(|&(_, f)| f);
                match oldest {
                    Some((i, f))
                        if self.versions.len() >= DYN_VERSIONS_SPLICE && f <= submitted =>
                    {
                        if r.wait_dyn_for(f, crate::bstats::col::FW_MAPDYN_NS)
                            || !crate::recorder::grow_after_timeout(
                                r,
                                self.versions.len(),
                                self.len,
                            )
                        {
                            i
                        } else {
                            self.versions.push((virtual_alloc(self.len)?, 0));
                            crate::retire2::add(crate::retire2::Kind::Dyn, self.len);
                            self.versions.len() - 1
                        }
                    }
                    _ => {
                        self.versions.push((virtual_alloc(self.len)?, 0));
                        self.versions.len() - 1
                    }
                }
            }
        };
        self.cur = Some(next);
        Some(self.versions[next].0.as_ptr())
    }

    /// After Unmap: tell the executor when the buffer moved to another region.
    fn unmap(&mut self, r: &mut Recorder, id: u32) {
        if let Some((dp, pb)) = &mut self.pooled {
            let mut pool = dp
                .pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pb.unmap(&mut pool, r);
            return;
        }
        if let Some(cur) = self.cur
            && self.sent != Some(cur)
        {
            r.buffer_memory(id, &self.versions[cur].0);
            self.sent = Some(cur);
        }
    }
}

impl Drop for DynMem {
    fn drop(&mut self) {
        // After the buffer's Destroy (Buffer::drop runs first): freed once that and every
        // draw reading the regions has completed.
        let versions = std::mem::take(&mut self.versions);
        let pooled = &mut self.pooled;
        rec(&self.gpu, |r| {
            for (m, _) in versions {
                crate::retire2::sub(crate::retire2::Kind::Dyn, m.len());
                r.retire_memory(m);
            }
            // never dropped with regions held (they would be freed while the GPU reads them)
            if let Some((dp, pb)) = pooled {
                let mut pool = dp
                    .pool
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pb.retire(&mut pool, r);
            }
        });
    }
}

// SAFETY: D3D11 resources are free-threaded: the data's mutable parts are behind
// mutexes or atomics, the rest is immutable after creation, and the COM pointers it holds
// (the device) are themselves free-threaded objects.
unsafe impl Send for Texture1DData {}
// SAFETY: as above.
unsafe impl Sync for Texture1DData {}
// SAFETY: as above.
unsafe impl Send for Texture2DData {}
// SAFETY: as above.
unsafe impl Sync for Texture2DData {}
// SAFETY: as above.
unsafe impl Send for Texture3DData {}
// SAFETY: as above.
unsafe impl Sync for Texture3DData {}
// SAFETY: as above.
unsafe impl Send for BufferData {}
// SAFETY: as above.
unsafe impl Sync for BufferData {}

/// A view's resource: its data, and the resource object.
pub struct ResKeep {
    data: ResData,
    obj: ResObj,
}

enum ResObj {
    /// The object while the app holds it (weak) and its `refs::bindable_id`; a view whose
    /// object is gone makes a new one over the same data (`get`). `VMMATE_D3D11_VIEW_REFS`
    /// off, and the views a D3D12 device makes for itself.
    Weak(Mutex<Option<(usize, windows_core::Weak<ID3D11Resource>)>>),
    /// The object, kept by a reference the app does not see, as a Windows view keeps its
    /// resource: its address and count stay the app's (`VMMATE_D3D11_VIEW_REFS`, on by default).
    Held(refs::Kept<ID3D11Resource>),
}

#[derive(Clone)]
enum ResData {
    T1(Arc<Texture1DData>),
    T2(Arc<Texture2DData>),
    T3(Arc<Texture3DData>),
    Buf(Arc<BufferData>),
}

impl ResKeep {
    /// The data behind one of our resources (None: not ours), and the object: held when
    /// `held` (`refs::Kept`), else weak.
    fn of(res: &ID3D11Resource, held: bool) -> Option<ResKeep> {
        let data = if let Some(t) = fastcast::of::<Texture2D, _>(res) {
            ResData::T2(t.0.clone())
        } else if let Some(b) = fastcast::of::<Buffer, _>(res) {
            ResData::Buf(b.0.clone())
        } else if let Some(t) = fastcast::of::<Texture1D, _>(res) {
            ResData::T1(t.0.clone())
        } else {
            ResData::T3(fastcast::of::<Texture3D, _>(res)?.0.clone())
        };
        let obj = if held {
            ResObj::Held(refs::Kept::new(res, true))
        } else {
            ResObj::Weak(Mutex::new(
                res.downgrade()
                    .ok()
                    .map(|w| (refs::bindable_id(res.as_raw() as usize), w)),
            ))
        };
        Some(ResKeep { data, obj })
    }

    /// The same resource (its data, not the COM object).
    fn same(&self, o: &ResKeep) -> bool {
        match (&self.data, &o.data) {
            (ResData::T1(a), ResData::T1(b)) => Arc::ptr_eq(a, b),
            (ResData::T2(a), ResData::T2(b)) => Arc::ptr_eq(a, b),
            (ResData::T3(a), ResData::T3(b)) => Arc::ptr_eq(a, b),
            (ResData::Buf(a), ResData::Buf(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// The resource's D3D11 MiscFlags.
    fn misc_flags(&self) -> u32 {
        match &self.data {
            ResData::T1(d) => d.desc.MiscFlags,
            ResData::T2(d) => d.desc.MiscFlags,
            ResData::T3(d) => d.desc.MiscFlags,
            ResData::Buf(d) => d.desc.MiscFlags,
        }
    }

    /// `f` on the resource object: the held one borrowed (no reference taken: an internal
    /// Release of it would look like the app's last one and redo the device's decision), else
    /// a temporary from `get`.
    fn with<R>(&self, f: impl FnOnce(&ID3D11Resource) -> R) -> Option<R> {
        match &self.obj {
            ResObj::Held(k) => Some(f(k.get())),
            ResObj::Weak(_) => self.get().map(|r| f(&r)),
        }
    }

    /// The resource object: the held one, or (weak) a new one over the same data once the
    /// app released it.
    fn get(&self) -> Option<ID3D11Resource> {
        let w = match &self.obj {
            ResObj::Held(k) => return Some(k.get().clone()),
            ResObj::Weak(w) => w,
        };
        let mut w = w.lock().ok()?;
        // under the tally's lock, not an object whose last reference is going (refs::live)
        let cache =
            match refs::live(|up| w.as_ref().map_or(refs::Upgrade::Dead, |(id, w)| up(*id, w))) {
                refs::Upgrade::Live(r) => return Some(r),
                // a new object for this caller, not cached: the address may already be a new
                // object's (the mark lasts until the release clears it), and the next call
                // finds the dying one gone
                refs::Upgrade::Dying => false,
                refs::Upgrade::Dead => true,
            };
        let r: ID3D11Resource = match &self.data {
            ResData::T1(d) => Texture1D::com(d.clone()).into(),
            ResData::T2(d) => Texture2D::com(d.clone()).into(),
            ResData::T3(d) => Texture3D::com(d.clone()).into(),
            ResData::Buf(d) => Buffer::com(d.clone()).into(),
        };
        if cache {
            *w = r
                .downgrade()
                .ok()
                .map(|wk| (refs::bindable_id(r.as_raw() as usize), wk));
        }
        Some(r)
    }

    /// The resource's identity across its COM objects (its data).
    fn key(&self) -> usize {
        match &self.data {
            ResData::T1(d) => Arc::as_ptr(d) as usize,
            ResData::T2(d) => Arc::as_ptr(d) as usize,
            ResData::T3(d) => Arc::as_ptr(d) as usize,
            ResData::Buf(d) => Arc::as_ptr(d) as usize,
        }
    }

    fn texture2d(&self) -> Option<&Texture2DData> {
        match &self.data {
            ResData::T2(d) => Some(d),
            _ => None,
        }
    }
}

#[implement(ID3D11RenderTargetView1, ID3D10RenderTargetView)]
pub struct Rtv {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    samples: u32,
    resource: ResKeep,
    desc: D3D11_RENDER_TARGET_VIEW_DESC,
    private: Private,
}

#[implement(ID3D11ShaderResourceView1, ID3D10ShaderResourceView1)]
pub struct Srv {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    /// A view of a D3D12 upload-heap buffer the executor does not read in place: that
    /// buffer's D3D12 virtual address and the viewed bytes (offset, length; unset: none).
    /// Heap records naming it make the replay copy those bytes to the buffer's GPU copy once
    /// per ExecuteCommandLists (d3d12.md 12.22, 12.24).
    pub(crate) cpu_range: std::sync::OnceLock<[u64; 3]>,
    resource: ResKeep,
    desc: D3D11_SHADER_RESOURCE_VIEW_DESC,
    private: Private,
}

#[implement(ID3D11UnorderedAccessView1)]
pub struct Uav {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    /// A view of a D3D12 upload-heap buffer the executor does not read in place: that
    /// buffer's D3D12 virtual address and the viewed bytes (offset, length; unset: none).
    /// Heap records naming it make the replay copy those bytes to the buffer's GPU copy once
    /// per ExecuteCommandLists (d3d12.md 12.22, 12.24).
    pub(crate) cpu_range: std::sync::OnceLock<[u64; 3]>,
    resource: ResKeep,
    desc: D3D11_UNORDERED_ACCESS_VIEW_DESC,
    private: Private,
}

#[implement(ID3D11DepthStencilView, ID3D10DepthStencilView)]
pub struct Dsv {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    samples: u32,
    resource: ResKeep,
    desc: D3D11_DEPTH_STENCIL_VIEW_DESC,
    private: Private,
}

macro_rules! child_get_device {
    ($($imp:ident),* $(,)?) => {$(
        impl $imp {
            fn get_device(&self, out: OutRef<ID3D11Device>) {
                let _ = out.write(Some(self.device.clone()));
            }
        }
    )*};
}

#[implement(ID3D11VertexShader, ID3D10VertexShader)]
pub struct VertexShader {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    private: Private,
}
#[implement(ID3D11PixelShader, ID3D10PixelShader)]
pub struct PixelShader {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    private: Private,
}
#[implement(ID3D11ComputeShader)]
pub struct ComputeShader {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    private: Private,
}
/// A geometry shader: executed as a Metal mesh draw where the executor supports it
/// (protocol 1.6, vmmate-dxbc gs.rs); `id` 0 (an older executor, a stream-output
/// shader, a failed creation): draws with it bound are skipped.
/// Hull and domain shaders: executed (tessellated draws, protocol 1.20) for DXIL bytecode
/// (a Direct3D 12 pipeline's); `id` 0 (DXBC, whose hull phases the executor does not
/// translate yet, an older executor, a failed creation): draws with one bound are skipped.
#[implement(ID3D11HullShader)]
pub struct HullShader {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    private: Private,
}
#[implement(ID3D11DomainShader)]
pub struct DomainShader {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    private: Private,
}
impl HullShader_Impl {
    fn get_device(&self, out: OutRef<ID3D11Device>) {
        let _ = out.write(Some(self.device.clone()));
    }
}
impl DomainShader_Impl {
    fn get_device(&self, out: OutRef<ID3D11Device>) {
        let _ = out.write(Some(self.device.clone()));
    }
}

/// A hull or domain shader on the executor: DXIL only, with an executor of protocol 1.20
/// (DXBC hull shaders' phases are not translated yet: 0, and draws with it are skipped).
fn tess_shader(gpu: &Gpu, stage: ShaderStage, code: &[u8]) -> u32 {
    let dxil = crate::shaderck::dxil_program(code).is_some();
    rec(gpu, |r| {
        // DXIL from protocol 1.20, DXBC (SM5) from 1.21; older consumers: id 0, draws
        // with the stage bound are skipped (never rasterized as plain triangles)
        if (dxil && r.executes_tessellation()) || (!dxil && r.executes_dxbc_tessellation()) {
            r.create_shader(stage, code)
        } else {
            0
        }
    })
    .unwrap_or(0)
}

/// A D3D12 mesh pipeline's shaders on the executor (VMMATE_D3D12_MESH): the mesh shader as
/// a vertex shader object (it rides the pipeline's vertex slot, d3d12-mesh.md D2) and the
/// amplification shader as a geometry shader object (its tables are the geometry stage's);
/// each destroys its executor shader with its last reference. None: the consumer draws no mesh pipelines
/// (`vmmate_gpucmd::MINOR_MESH`), or `dev` is not ours.
pub(crate) fn mesh_shaders(
    dev: &ID3D11Device,
    ms: &[u8],
    amp: Option<&[u8]>,
) -> Option<(ID3D11VertexShader, Option<ID3D11GeometryShader>)> {
    let d = dev.cast_object_ref::<Device>().ok()?;
    let (ms, amp) = rec(&d.gpu, |r| {
        r.executes_mesh().then(|| {
            let ms = r.create_shader(ShaderStage::Mesh, ms);
            (
                ms,
                amp.map(|c| r.create_shader(ShaderStage::Amplification, c)),
            )
        })
    })
    .flatten()?;
    let vs = VertexShader {
        device: dev.clone(),
        gpu: d.gpu.clone(),
        id: ms,
        private: Private::default(),
    };
    let amp = amp.map(|id| {
        GeometryShader {
            device: dev.clone(),
            gpu: d.gpu.clone(),
            id,
            private: Private::default(),
        }
        .into()
    });
    Some((vs.into(), amp))
}

/// A DXBC container's header (magic, then the total size within `len`).
fn dxbc_ok(code: *const c_void, len: usize) -> bool {
    if code.is_null() || len < 32 {
        return false;
    }
    // SAFETY: the app passes `len` readable bytes.
    let b = unsafe { std::slice::from_raw_parts(code as *const u8, len) };
    let total = u32::from_le_bytes([b[24], b[25], b[26], b[27]]) as usize;
    &b[..4] == b"DXBC" && total <= len
}

#[implement(ID3D11GeometryShader, ID3D10GeometryShader)]
pub struct GeometryShader {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    private: Private,
}
#[implement(ID3D11InputLayout, ID3D10InputLayout)]
pub struct InputLayout {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    private: Private,
}
/// Minimal ID3D11ClassLinkage (ID3D11Device::CreateClassLinkage): keeps the device alive and
/// answers GetDevice and private data; GetClassInstance / CreateClassInstance keep the
/// generator's logged E_NOTIMPL default (shader interfaces stay unsupported).
#[implement(ID3D11ClassLinkage)]
pub struct ClassLinkage {
    device: ID3D11Device,
    private: Private,
}
impl ClassLinkage {
    pub(crate) fn create(device: ID3D11Device) -> ID3D11ClassLinkage {
        let obj: ID3D11ClassLinkage = ClassLinkage {
            device,
            private: Private::default(),
        }
        .into();
        retval_guards::install_ClassLinkage(&obj);
        obj
    }
}
child_get_device!(
    VertexShader_Impl,
    PixelShader_Impl,
    ComputeShader_Impl,
    GeometryShader_Impl,
    InputLayout_Impl,
    ClassLinkage_Impl
);

macro_rules! state_hooks {
    ($($imp:ident / $desc:ty),* $(,)?) => {$(
        impl $imp {
            fn get_device(&self, out: OutRef<ID3D11Device>) {
                let _ = out.write(Some(self.device.clone()));
            }
            fn get_desc(&self, d: *mut $desc) {
                if !d.is_null() {
                    // SAFETY: caller-provided out pointer of the documented type.
                    unsafe { *d = self.desc };
                }
            }
        }
    )*};
}

#[implement(ID3D11BlendState1, ID3D10BlendState1)]
pub struct BlendState {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    /// Normalised ([`norm_blend`]).
    desc: D3D11_BLEND_DESC1,
    private: Private,
}
#[implement(ID3D11RasterizerState2, ID3D10RasterizerState)]
pub struct RasterizerState {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    desc: D3D11_RASTERIZER_DESC1,
    private: Private,
}

impl BlendState_Impl {
    fn get_device(&self, out: OutRef<ID3D11Device>) {
        let _ = out.write(Some(self.device.clone()));
    }
    fn get_desc(&self, d: *mut D3D11_BLEND_DESC) {
        if !d.is_null() {
            // SAFETY: caller-provided out pointer of the documented type.
            unsafe { *d = blend_desc0(&self.desc) };
        }
    }
    fn get_desc1(&self, d: *mut D3D11_BLEND_DESC1) {
        if !d.is_null() {
            // SAFETY: as above.
            unsafe { *d = self.desc };
        }
    }
}

impl RasterizerState_Impl {
    fn get_device(&self, out: OutRef<ID3D11Device>) {
        let _ = out.write(Some(self.device.clone()));
    }
    fn get_desc(&self, d: *mut D3D11_RASTERIZER_DESC) {
        if !d.is_null() {
            let s = &self.desc;
            // SAFETY: caller-provided out pointer of the documented type.
            unsafe {
                *d = D3D11_RASTERIZER_DESC {
                    FillMode: s.FillMode,
                    CullMode: s.CullMode,
                    FrontCounterClockwise: s.FrontCounterClockwise,
                    DepthBias: s.DepthBias,
                    DepthBiasClamp: s.DepthBiasClamp,
                    SlopeScaledDepthBias: s.SlopeScaledDepthBias,
                    DepthClipEnable: s.DepthClipEnable,
                    ScissorEnable: s.ScissorEnable,
                    MultisampleEnable: s.MultisampleEnable,
                    AntialiasedLineEnable: s.AntialiasedLineEnable,
                }
            };
        }
    }
    fn get_desc1(&self, d: *mut D3D11_RASTERIZER_DESC1) {
        if !d.is_null() {
            // SAFETY: as above.
            unsafe { *d = self.desc };
        }
    }
}

/// D3D11 state descriptions as the runtime keeps them (what GetDesc returns, and what
/// makes two creations return the same object): fields a disabled feature ignores take
/// their defaults, render targets without independent blending copy target 0, and
/// sampler fields the filter or address modes do not use are reset.
fn norm_blend(d: &D3D11_BLEND_DESC1) -> D3D11_BLEND_DESC1 {
    let mut n = *d;
    if !n.IndependentBlendEnable.as_bool() {
        let first = n.RenderTarget[0];
        for t in n.RenderTarget.iter_mut().skip(1) {
            *t = first;
        }
    }
    for t in &mut n.RenderTarget {
        if !t.BlendEnable.as_bool() {
            t.SrcBlend = D3D11_BLEND_ONE;
            t.DestBlend = D3D11_BLEND_ZERO;
            t.BlendOp = D3D11_BLEND_OP_ADD;
            t.SrcBlendAlpha = D3D11_BLEND_ONE;
            t.DestBlendAlpha = D3D11_BLEND_ZERO;
            t.BlendOpAlpha = D3D11_BLEND_OP_ADD;
        }
        if !t.LogicOpEnable.as_bool() {
            t.LogicOp = D3D11_LOGIC_OP_NOOP;
        }
    }
    n
}

fn blend_desc1(d: &D3D11_BLEND_DESC) -> D3D11_BLEND_DESC1 {
    let mut n = D3D11_BLEND_DESC1 {
        AlphaToCoverageEnable: d.AlphaToCoverageEnable,
        IndependentBlendEnable: d.IndependentBlendEnable,
        ..Default::default()
    };
    for (t, s) in n.RenderTarget.iter_mut().zip(&d.RenderTarget) {
        *t = D3D11_RENDER_TARGET_BLEND_DESC1 {
            BlendEnable: s.BlendEnable,
            LogicOpEnable: false.into(),
            SrcBlend: s.SrcBlend,
            DestBlend: s.DestBlend,
            BlendOp: s.BlendOp,
            SrcBlendAlpha: s.SrcBlendAlpha,
            DestBlendAlpha: s.DestBlendAlpha,
            BlendOpAlpha: s.BlendOpAlpha,
            LogicOp: D3D11_LOGIC_OP_NOOP,
            RenderTargetWriteMask: s.RenderTargetWriteMask,
        };
    }
    n
}

fn blend_desc0(d: &D3D11_BLEND_DESC1) -> D3D11_BLEND_DESC {
    let mut n = D3D11_BLEND_DESC {
        AlphaToCoverageEnable: d.AlphaToCoverageEnable,
        IndependentBlendEnable: d.IndependentBlendEnable,
        ..Default::default()
    };
    for (t, s) in n.RenderTarget.iter_mut().zip(&d.RenderTarget) {
        *t = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: s.BlendEnable,
            SrcBlend: s.SrcBlend,
            DestBlend: s.DestBlend,
            BlendOp: s.BlendOp,
            SrcBlendAlpha: s.SrcBlendAlpha,
            DestBlendAlpha: s.DestBlendAlpha,
            BlendOpAlpha: s.BlendOpAlpha,
            RenderTargetWriteMask: s.RenderTargetWriteMask,
        };
    }
    n
}

/// Valid D3D11_BLEND / D3D11_BLEND_OP values (1-19 without 12/13; 1-5).
fn blend_ok(d: &D3D11_BLEND_DESC1) -> bool {
    let factor = |b: D3D11_BLEND| (1..=19).contains(&b.0) && b.0 != 12 && b.0 != 13;
    let op = |o: D3D11_BLEND_OP| (1..=5).contains(&o.0);
    d.RenderTarget.iter().all(|t| {
        !t.BlendEnable.as_bool()
            || (factor(t.SrcBlend)
                && factor(t.DestBlend)
                && op(t.BlendOp)
                && factor(t.SrcBlendAlpha)
                && factor(t.DestBlendAlpha)
                && op(t.BlendOpAlpha))
    }) && d
        .RenderTarget
        .iter()
        .all(|t| t.RenderTargetWriteMask <= 0xf)
}

fn norm_depth(d: &D3D11_DEPTH_STENCIL_DESC) -> D3D11_DEPTH_STENCIL_DESC {
    let mut n = *d;
    if !n.DepthEnable.as_bool() {
        n.DepthWriteMask = D3D11_DEPTH_WRITE_MASK_ALL;
        n.DepthFunc = D3D11_COMPARISON_LESS;
    }
    if !n.StencilEnable.as_bool() {
        n.StencilReadMask = D3D11_DEFAULT_STENCIL_READ_MASK as u8;
        n.StencilWriteMask = D3D11_DEFAULT_STENCIL_WRITE_MASK as u8;
        let keep = D3D11_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D11_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
            StencilPassOp: D3D11_STENCIL_OP_KEEP,
            StencilFunc: D3D11_COMPARISON_ALWAYS,
        };
        n.FrontFace = keep;
        n.BackFace = keep;
    }
    n
}

fn norm_sampler(d: &D3D11_SAMPLER_DESC) -> D3D11_SAMPLER_DESC {
    let mut n = *d;
    let f = n.Filter.0;
    // D3D11_FILTER bits: 0x40 anisotropic (with 0x15), 0x80 comparison, 0x100/0x180
    // minimum/maximum reduction
    if f & 0x40 == 0 {
        n.MaxAnisotropy = 0;
    }
    if f & 0x180 != 0x80 {
        n.ComparisonFunc = D3D11_COMPARISON_NEVER;
    }
    let border = [n.AddressU, n.AddressV, n.AddressW].contains(&D3D11_TEXTURE_ADDRESS_BORDER);
    if !border {
        n.BorderColor = [0.0; 4];
    }
    n
}

/// Valid sampler descriptions (address modes 1-5, anisotropy up to 16, a known filter).
fn sampler_ok(d: &D3D11_SAMPLER_DESC) -> bool {
    let addr = |a: D3D11_TEXTURE_ADDRESS_MODE| (1..=5).contains(&a.0);
    let f = d.Filter.0;
    let filter = (f & !0x1d5) == 0 && (f & 0x40 == 0 || f & 0x15 == 0x15);
    addr(d.AddressU) && addr(d.AddressV) && addr(d.AddressW) && d.MaxAnisotropy <= 16 && filter
}

/// Device-wide dedup of state objects: an identical (normalised) description returns
/// the existing object (Windows' behaviour; Wine's tests compare the pointers).
#[derive(Default)]
/// Weak references with their `refs::bindable_id`, upgraded only through `refs::live`
/// (not an object whose last reference is going); the upgraded references are dropped
/// after the locks (their Release may take the tally's lock).
struct StateCache(Mutex<HashMap<String, (usize, windows_core::Weak<IUnknown>)>>);

impl StateCache {
    fn get<I: Interface>(&self, key: &str) -> Option<I> {
        let u = {
            let m = self.0.lock().ok()?;
            let (id, w) = m.get(key)?;
            match refs::live(|up| up(*id, w)) {
                refs::Upgrade::Live(u) => u,
                _ => return None,
            }
        };
        u.cast().ok()
    }

    /// Caches `s`, a state just created for `key`, and returns the one to hand out: the
    /// cached one when another thread's identical state got there first and lives (the
    /// pointers stay equal); `s`, uncached, when the cached one is dying (its address may
    /// be a new object's until the release clears the mark).
    fn put<I: Interface>(&self, key: String, s: I) -> I {
        let Ok(obj) = s.cast::<IUnknown>() else {
            return s;
        };
        let Ok(w) = obj.downgrade() else { return s };
        let id = refs::bindable_id(obj.as_raw() as usize);
        // upgraded references, dropped after the locks (their Release may take the
        // tally's lock)
        let mut alive: Vec<IUnknown> = Vec::new();
        let mut existing = None;
        if let Ok(mut m) = self.0.lock() {
            let replace = match m.get(&key) {
                None => true,
                Some((eid, ew)) => match refs::live(|up| up(*eid, ew)) {
                    refs::Upgrade::Live(o) => {
                        existing = Some(o);
                        false
                    }
                    refs::Upgrade::Dying => false,
                    refs::Upgrade::Dead => true,
                },
            };
            if replace {
                if m.len() >= 4096 {
                    // the dead and the dying go, one entry per hold of the tally's lock
                    m.retain(|_, (eid, ew)| match refs::live(|up| up(*eid, ew)) {
                        refs::Upgrade::Live(o) => {
                            alive.push(o);
                            true
                        }
                        _ => false,
                    });
                }
                m.insert(key, (id, w));
            }
        }
        drop(alive);
        drop(obj);
        existing.and_then(|o| o.cast::<I>().ok()).unwrap_or(s)
    }
}
#[implement(ID3D11DepthStencilState, ID3D10DepthStencilState)]
pub struct DepthStencilState {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    desc: D3D11_DEPTH_STENCIL_DESC,
    private: Private,
}
#[implement(ID3D11SamplerState, ID3D10SamplerState)]
pub struct SamplerState {
    device: ID3D11Device,
    gpu: Gpu,
    id: u32,
    desc: D3D11_SAMPLER_DESC,
    private: Private,
}
gpu_object!(
    GeometryShader,
    HullShader,
    DomainShader,
    Texture1DData,
    Texture3DData,
    BufferData,
    Rtv,
    Srv,
    Dsv,
    Uav,
    VertexShader,
    PixelShader,
    ComputeShader,
    InputLayout,
    BlendState,
    RasterizerState,
    DepthStencilState,
    SamplerState,
);

/// The GPU id of our object of type `$t` behind an optional interface reference (0 if
/// none or not ours).
macro_rules! id_of {
    ($t:ident, $i:expr) => {
        $i.and_then(|i| fastcast::of::<$t, _>(i))
            .map_or(0, |o| o.id)
    };
}

/// A PIPELINE_STATISTICS query's totals at Begin and at End, and the recorder its Begin is open on.
type StatsSpan = (
    crate::pipestats::PipeStats,
    crate::pipestats::PipeStats,
    Option<Gpu>,
);

/// A query's state and results, shared by [`Query`] and [`Predicate`].
pub struct QueryCore {
    desc: D3D11_QUERY_DESC,
    /// PIPELINE_STATISTICS with `VMMATE_D3D11_QUERIES=1`: the recorder's totals at Begin and
    /// at End, and the recorder a Begin is open on ([`crate::pipestats`],
    /// [`Recorder::stats_queries_open`]); None otherwise (the result reads zero).
    stats: Option<Box<Mutex<StatsSpan>>>,
    /// When the first DONOTFLUSH poll of an unsubmitted issue came (query clock; 0: none
    /// since End): [`queries::EventPoll`] flushes after a budget.
    unflushed_since: AtomicU64,
    /// The thread that called the last End (a DONOTFLUSH poll from it flushes at once).
    end_thread: AtomicU32,
    /// The fence after the work before End (0: none recorded yet).
    fence: AtomicU64,
    /// 0: never issued; 1: building (between Begin and End); 2: issued (End called).
    state: AtomicU32,
    /// TIMESTAMP: the time End was recorded at (ns since the process's clock origin).
    stamp: AtomicU64,
    /// SO_STATISTICS / SO_OVERFLOW_PREDICATE: the recorder's (primitives written, storage
    /// needed) at Begin and at End.
    so_begin: [AtomicU64; 2],
    so_end: [AtomicU64; 2],
    /// TIMESTAMP / TIMESTAMP_DISJOINT: the tick rate of `stamp` (0 until End: nanoseconds); GPU ticks
    /// in GPU timestamp mode (VMMATE_GPU_TIMESTAMPS, com/tsq.rs).
    freq: AtomicU64,
    /// TIMESTAMP in GPU mode: the pool slot the GPU writes at End (taken on the first End, given back
    /// with the query); `stamp` then holds the CPU estimate a slot still 0 falls back to.
    slot: Mutex<Option<crate::recorder::ts::Slot>>,
    /// TIMESTAMP_DISJOINT: the device's slotless GPU-mode timestamps at Begin, and whether the
    /// bracket had any (it mixed GPU and CPU times: Disjoint).
    unslotted: AtomicU64,
    disjoint: AtomicBool,
    /// TIMESTAMP_DISJOINT: the device's slot-end count at Begin, and the bracket's slot timestamps
    /// (End), checked when the result is read: one the GPU did not write makes it disjoint.
    ends_from: AtomicU64,
    bracket: Mutex<Option<crate::recorder::ts::Bracket>>,
    /// Occlusion queries counted by the GPU (`VMMATE_GPU_OCCLUSION`).
    occl: OcclQuery,
}

/// An occlusion query's GPU count (docs/designs/gpu-occlusion.md): its
/// result cell, taken at the first counted Begin and given back when the query is released.
#[derive(Default)]
pub(crate) struct OcclQuery {
    /// (the recorder, the cell, the cell's address).
    cell: std::sync::OnceLock<(Gpu, u32, usize)>,
    /// The issue being built sent a Begin to the GPU.
    counting: AtomicBool,
    /// The last issue was counted (its End went to the GPU): GetData reads the cell.
    counted: AtomicBool,
    budget: Mutex<vmmate_gpucmd::occlusion::PollBudget>,
}

impl OcclQuery {
    /// Begin of a counted occlusion query on `gpu` (`binary`: a predicate): its cell, or None
    /// when the query is not counted (switch off, an older executor, no free cell).
    pub(crate) fn begin(&self, gpu: &Gpu, binary: bool) -> bool {
        let cell = match self.cell.get() {
            Some(c) => Some(c.1),
            None => rec(gpu, |r| {
                let c = r.occlusion_alloc(1, virtual_alloc)?;
                let addr = r.occlusion_cell_addr(c)?;
                Some((c, addr))
            })
            .flatten()
            .and_then(|(c, addr)| {
                self.cell
                    .set((gpu.clone(), c, addr))
                    .map(|()| c)
                    .map_err(|_| rec(gpu, |r| r.occlusion_free(c, 1)))
                    .ok()
            }),
        };
        let Some(cell) = cell.filter(|_| self.cell.get().is_some_and(|c| Arc::ptr_eq(&c.0, gpu)))
        else {
            self.counting.store(false, Ordering::Relaxed);
            return false;
        };
        rec(gpu, |r| {
            r.occlusion_mark_visible(cell, binary);
            r.occlusion_begin(cell, binary)
        });
        self.counting.store(true, Ordering::Relaxed);
        true
    }

    /// End, inside the recorder lock before the End fence is taken: true if counted.
    pub(crate) fn end(&self, r: &mut Recorder) -> bool {
        let counting = self.counting.swap(false, Ordering::Relaxed);
        if let (true, Some(c)) = (counting, self.cell.get()) {
            r.occlusion_end(c.1);
        }
        self.counted.store(counting, Ordering::Relaxed);
        if let Ok(mut b) = self.budget.lock() {
            *b = Default::default();
        }
        counting
    }

    /// The count, once the fence after the End completed (the caller checked); None: not
    /// counted ("visible").
    pub(crate) fn value(&self) -> Option<u64> {
        if !self.counted.load(Ordering::Relaxed) {
            return None;
        }
        let addr = self.cell.get()?.2;
        // SAFETY: the cell's address in the recorder's cell region, which lives as long as
        // the recorder this query holds; the GPU wrote it before the fence the caller saw
        // complete (an Acquire load).
        Some(unsafe { std::ptr::read_volatile(addr as *const u64) })
    }

    /// Whether this issue is counted.
    pub(crate) fn counted(&self) -> bool {
        self.counted.load(Ordering::Relaxed)
    }

    /// A not-ready poll of a counted issue: true once the caller spun past the budget (the
    /// answer is then "visible").
    pub(crate) fn spent(&self) -> bool {
        self.budget
            .lock()
            .map(|mut b| b.not_ready(query_clock_ns().max(1)))
            .unwrap_or(true)
    }
}

impl Drop for OcclQuery {
    fn drop(&mut self) {
        let counting = *self.counting.get_mut();
        if let Some((gpu, cell, _)) = self.cell.take() {
            // a query released between Begin and End stops counting first (the executor
            // would keep it active)
            rec(&gpu, |r| {
                if counting {
                    r.occlusion_end(cell);
                }
                r.occlusion_free(cell, 1)
            });
        }
    }
}

impl Drop for QueryCore {
    /// A statistics query released between Begin and End closes on its recorder, which
    /// otherwise would keep indirect draws on the readback route.
    fn drop(&mut self) {
        let open = self.stats.as_mut().and_then(|s| s.get_mut().ok()?.2.take());
        if let Some(g) = open {
            rec(&g, |r| r.stats_query_closed());
        }
    }
}

impl QueryCore {
    fn new(desc: D3D11_QUERY_DESC) -> QueryCore {
        QueryCore {
            desc,
            stats: (desc.Query == D3D11_QUERY_PIPELINE_STATISTICS && crate::pipestats::switch())
                .then(Box::default),
            unflushed_since: AtomicU64::new(0),
            end_thread: AtomicU32::new(0),
            fence: AtomicU64::new(0),
            state: AtomicU32::new(0),
            stamp: AtomicU64::new(0),
            so_begin: Default::default(),
            so_end: Default::default(),
            freq: AtomicU64::new(0),
            slot: Mutex::new(None),
            unslotted: AtomicU64::new(0),
            disjoint: AtomicBool::new(false),
            ends_from: AtomicU64::new(0),
            bracket: Mutex::new(None),
            occl: OcclQuery::default(),
        }
    }

    /// OCCLUSION or OCCLUSION_PREDICATE.
    fn is_occlusion(&self) -> bool {
        matches!(
            self.desc.Query,
            D3D11_QUERY_OCCLUSION | D3D11_QUERY_OCCLUSION_PREDICATE
        )
    }

    /// An occlusion result: the GPU's count (None: "visible", today's answer).
    fn write_occlusion(&self, out: &mut [u8], count: Option<u64>) {
        out.fill(0);
        let n = count.unwrap_or(OCCLUSION_VISIBLE);
        match self.desc.Query {
            D3D11_QUERY_OCCLUSION if out.len() >= 8 => out[..8].copy_from_slice(&n.to_le_bytes()),
            D3D11_QUERY_OCCLUSION_PREDICATE if !out.is_empty() => out[0] = u8::from(n != 0),
            _ => {}
        }
    }

    /// TIMESTAMP in GPU mode: the GPU's time from the slot (None: no slot, or the GPU wrote none).
    fn gpu_time(&self) -> Option<u64> {
        self.slot
            .lock()
            .ok()
            .and_then(|s| s.as_ref().and_then(|s| s.gpu_time()))
    }

    /// Bytes GetData returns (D3D11: per query type).
    fn data_size(&self) -> u32 {
        match self.desc.Query {
            D3D11_QUERY_EVENT => 4,
            D3D11_QUERY_TIMESTAMP_DISJOINT => 16,
            D3D11_QUERY_PIPELINE_STATISTICS => 88,
            D3D11_QUERY_OCCLUSION_PREDICATE | D3D11_QUERY_SO_OVERFLOW_PREDICATE => 4,
            q if (9..=15).contains(&q.0) && q.0 % 2 == 1 => 4, // SO_OVERFLOW_PREDICATE_STREAMn
            q if (8..=14).contains(&q.0) => 16,                // SO_STATISTICS_STREAMn
            D3D11_QUERY_SO_STATISTICS => 16,
            _ => 8,
        }
    }

    /// (primitives written, storage needed) between Begin and End.
    fn so_delta(&self) -> (u64, u64) {
        let d = |i: usize| {
            self.so_end[i]
                .load(Ordering::Relaxed)
                .saturating_sub(self.so_begin[i].load(Ordering::Relaxed))
        };
        (d(0), d(1))
    }

    /// Event and timestamp queries have no Begin.
    fn has_begin(&self) -> bool {
        !matches!(self.desc.Query, D3D11_QUERY_EVENT | D3D11_QUERY_TIMESTAMP)
    }

    /// Stream-output statistics or overflow predicate (of any stream).
    fn is_so(&self) -> bool {
        (D3D11_QUERY_SO_STATISTICS.0..=D3D11_QUERY_SO_OVERFLOW_PREDICATE_STREAM3.0)
            .contains(&self.desc.Query.0)
    }

    /// Writes the result (the work before End has completed).
    fn write_result(&self, out: &mut [u8]) {
        out.fill(0);
        match self.desc.Query {
            D3D11_QUERY_EVENT => out[0] = 1,
            D3D11_QUERY_TIMESTAMP => {
                let t = self
                    .gpu_time()
                    .unwrap_or_else(|| self.stamp.load(Ordering::Relaxed));
                out.copy_from_slice(&t.to_le_bytes())
            }
            // D3D11_QUERY_DATA_TIMESTAMP_DISJOINT: the timestamps' rate, never disjoint
            D3D11_QUERY_TIMESTAMP_DISJOINT => {
                let f = match self.freq.load(Ordering::Relaxed) {
                    0 => 1_000_000_000,
                    f => f,
                };
                out[..8].copy_from_slice(&f.to_le_bytes());
                // CPU times in the bracket, or a slot timestamp of it the GPU did not write
                let unwritten = self
                    .bracket
                    .lock()
                    .ok()
                    .is_some_and(|b| b.as_ref().is_some_and(|b| !b.complete()));
                out[8] = u8::from(self.disjoint.load(Ordering::Relaxed) || unwritten);
            }
            // stream 0 is the only one streamed
            D3D11_QUERY_SO_STATISTICS | D3D11_QUERY_SO_STATISTICS_STREAM0 => {
                let (w, n) = self.so_delta();
                out[..8].copy_from_slice(&w.to_le_bytes());
                out[8..16].copy_from_slice(&n.to_le_bytes());
            }
            D3D11_QUERY_SO_OVERFLOW_PREDICATE | D3D11_QUERY_SO_OVERFLOW_PREDICATE_STREAM0 => {
                let (w, n) = self.so_delta();
                out[0] = u8::from(n > w);
            }
            // occlusion: the executor does not count samples yet, so every query reads
            // "visible", as Direct3D 12's occlusion heaps do (com/d3d12/list.rs
            // occlusion_visible): an app culling on the result never hides a visible object
            // (0 = "hidden" made every occlusion-culled object vanish). Real counts: Metal
            // visibility result buffers (docs/designs/d3d12.md 12.16).
            D3D11_QUERY_OCCLUSION => out[..8].copy_from_slice(&OCCLUSION_VISIBLE.to_le_bytes()),
            D3D11_QUERY_OCCLUSION_PREDICATE => out[0] = 1,
            // pipeline statistics: counted by the recorder with VMMATE_D3D11_QUERIES=1
            // (crate::pipestats: exact input-assembler and compute counts, estimates and
            // GPU-only zeros elsewhere); zero with the switch off
            D3D11_QUERY_PIPELINE_STATISTICS => {
                if self.stats.is_some() {
                    static NOTED: std::sync::Once = std::sync::Once::new();
                    NOTED.call_once(|| log_line(crate::pipestats::FIELD_NOTE));
                }
                if let Some(s) = self.stats.as_ref().and_then(|s| s.lock().ok()) {
                    s.1.since(&s.0).write_le(out);
                }
            }
            _ => {}
        }
    }

    /// The value a predicate of this query compares with SetPredication's value: occlusion
    /// predicates their GPU count when it is known (`completed`: the device's completed
    /// fence has passed the End), else "visible" (TRUE, see `write_result`: drawing an
    /// occluded object changes no pixel, and nothing waits); stream-output overflow
    /// predicates their overflow as of now. None: not a predicate.
    fn predicate_result(&self, completed: u64) -> Option<bool> {
        match self.desc.Query {
            D3D11_QUERY_OCCLUSION_PREDICATE => Some(
                (self.fence.load(Ordering::Relaxed) <= completed
                    && self.state.load(Ordering::Relaxed) == 2)
                    .then(|| self.occl.value())
                    .flatten()
                    .is_none_or(|n| n != 0),
            ),
            q if self.is_so() && (q == D3D11_QUERY_SO_OVERFLOW_PREDICATE || q.0 % 2 == 1) => {
                let (w, n) = self.so_delta();
                Some(n > w)
            }
            _ => None,
        }
    }
}

/// An occlusion query's sample count while samples are not counted: a 4K frame at 2x MSAA
/// (any positive count reads as visible).
const OCCLUSION_VISIBLE: u64 = 3840 * 2160 * 2;

/// Tests: GetData's default path takes the fence model of an executor that completes
/// fences on the GPU (the query microbenchmark, com/queries.rs).
#[cfg(test)]
static FORCE_FENCE_WAIT: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    /// Tests: devices this thread creates take the in-process drain even where winemagic has
    /// an executor (the Mac), so a test can hold their fences (com/queries.rs `gate`).
    static NO_EXECUTOR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: devices this thread creates without an executor get the stand-in
    /// ([`executor_or_stand_in`]).
    static STAND_IN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests: devices and capability probes without an executor are refused as in a release build
    /// ([`require_executor`]); off by default, so plain-Wine tests keep the in-process drain.
    static REQUIRE_EXECUTOR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Nanoseconds on a process-wide monotonic clock (TIMESTAMP query values).
fn query_clock_ns() -> u64 {
    static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    ORIGIN
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_nanos() as u64
}

#[implement(ID3D11Query1, ID3D10Query)]
pub struct Query {
    device: ID3D11Device,
    core: QueryCore,
    private: Private,
}

#[implement(ID3D11Predicate, ID3D10Predicate)]
pub struct Predicate {
    device: ID3D11Device,
    core: QueryCore,
    private: Private,
}

/// The objects implement the newest interface of a chain (ID3D11Device5, ID3D11DeviceContext4,
/// ID3D11Texture2D1, ...): one vtable, which answers the chain's base interfaces too. windows-rs
/// generates `into`/`to_interface` only for the interfaces `#[implement]` lists; these give them
/// for the bases (the same pointer: a derived interface's vtable starts with its base's).
macro_rules! base_interfaces {
    ($($t:ident / $imp:ident : $leaf:ty => $($base:ty),+;)*) => {$($(
        impl windows_core::ComObjectInterface<$base> for $imp {
            fn as_interface_ref(&self) -> windows_core::InterfaceRef<'_, $base> {
                let leaf = <Self as windows_core::ComObjectInterface<$leaf>>::as_interface_ref(self);
                // SAFETY: the leaf interface derives from the base: its pointer is a valid base
                // pointer for as long as the leaf reference (bound to `self`).
                unsafe {
                    windows_core::InterfaceRef::from_raw(std::ptr::NonNull::new_unchecked(
                        leaf.as_raw(),
                    ))
                }
            }
        }
        impl From<$t> for $base {
            fn from(o: $t) -> Self {
                <$leaf>::from(o).into()
            }
        }
    )+)*};
}
base_interfaces! {
    Device / Device_Impl: ID3D11Device5 => ID3D11Device, ID3D11Device1;
    Context / Context_Impl: ID3D11DeviceContext4 => ID3D11DeviceContext, ID3D11DeviceContext1;
    Deferred / Deferred_Impl: ID3D11DeviceContext4 => ID3D11DeviceContext, ID3D11DeviceContext1;
    Texture2D / Texture2D_Impl: ID3D11Texture2D1 => ID3D11Texture2D;
    Texture3D / Texture3D_Impl: ID3D11Texture3D1 => ID3D11Texture3D;
    Rtv / Rtv_Impl: ID3D11RenderTargetView1 => ID3D11RenderTargetView;
    Srv / Srv_Impl: ID3D11ShaderResourceView1 => ID3D11ShaderResourceView;
    Uav / Uav_Impl: ID3D11UnorderedAccessView1 => ID3D11UnorderedAccessView;
    RasterizerState / RasterizerState_Impl: ID3D11RasterizerState2 => ID3D11RasterizerState1;
    Query / Query_Impl: ID3D11Query1 => ID3D11Query;
}

mod d3d10;
pub(crate) mod d3d12;
mod deferred;
mod dev11x;
pub(crate) mod diag;
mod nvapi;
pub(crate) mod upscale;
use dev11x::Fence_Impl;
mod a8_detach;
#[cfg(test)]
mod a8_tests;
mod budgetev;
pub(crate) mod calltrace;
#[cfg(test)]
mod caps11_tests;
#[cfg(test)]
mod classlinkage_tests;
mod composition;
#[cfg(test)]
mod ctxstate_tests;
#[cfg(test)]
mod deferred_par_tests;
#[cfg(test)]
mod dev11x_tests;
mod dllmain;
#[cfg(test)]
mod dynmem_timeout_tests;
#[cfg(test)]
mod dynpool_tests;
mod fastcast;
#[cfg(target_arch = "x86")]
pub(crate) mod fs_w64;
mod ftrace;
mod fullscreen;
#[cfg(test)]
mod fullscreen_tests;
mod gamma;
mod gdi;
#[cfg(test)]
mod gdi_tests;
#[cfg(test)]
mod glue_tests;
#[cfg(test)]
mod hazard_tests;
mod hdr;
pub(crate) mod hostcaps;
pub(crate) mod hotpatch;
#[cfg(test)]
mod indirect_tests;
#[cfg(test)]
mod log_line_tests;
#[cfg(test)]
mod modes_tests;
mod mt;
#[cfg(test)]
mod null_out_tests;
#[cfg(test)]
mod overrelease_tests;
#[cfg(test)]
mod planar_tests;
mod planar_tex;
mod queries;
mod refs;
#[cfg(test)]
mod release_tests;
#[cfg(test)]
mod require_executor_tests;
#[cfg(test)]
mod ring_room_tests;
pub(crate) mod tsq;
#[cfg(test)]
mod tsq_tests;
#[cfg(test)]
mod upload_bounds_tests;
#[cfg(test)]
mod view_refs_tests;
mod viewguard;
#[cfg(test)]
mod viewguard_tests;
#[cfg(test)]
mod w64diff_tests;

macro_rules! child_device {
    ($($t:ident),* $(,)?) => {$(
        impl refs::ChildDevice for $t {
            fn child_device(&self) -> ID3D11Device {
                self.device.clone()
            }
            fn device_id(&self) -> usize {
                device_id(&self.device)
            }
        }
    )*};
}
child_device!(
    Rtv,
    Srv,
    Dsv,
    Uav,
    VertexShader,
    PixelShader,
    GeometryShader,
    HullShader,
    DomainShader,
    ComputeShader,
    InputLayout,
    BlendState,
    RasterizerState,
    DepthStencilState,
    SamplerState,
    Predicate,
    ContextState,
);
/// Resources: the device their COM object holds (`.1`).
macro_rules! resource_child_device {
    ($($t:ident),* $(,)?) => {$(
        impl refs::ChildDevice for $t {
            fn child_device(&self) -> ID3D11Device {
                self.1.clone()
            }
            fn device_id(&self) -> usize {
                device_id(&self.1)
            }
        }
    )*};
}
resource_child_device!(Buffer, Texture1D, Texture2D, Texture3D);

/// The device object's address behind `device` (0 for another implementation), no
/// reference taken.
fn device_id(device: &ID3D11Device) -> usize {
    device
        .cast_object_ref::<Device>()
        .map_or(0, |d| d as *const Device_Impl as usize)
}

/// `VMMATE_D3D11_CAPS=next` on `device` (false for another implementation).
fn caps11_next(device: &ID3D11Device) -> bool {
    device
        .cast_object_ref::<Device>()
        .is_ok_and(|d| d.caps11_next.load(Ordering::Relaxed))
}
#[cfg(test)]
mod flipmodel_tests;
mod shared;
#[cfg(test)]
mod shared_tests;
#[cfg(test)]
mod swapstate_tests;
pub(crate) mod sysmodes;
pub(crate) mod vsync;
mod wine_route;
#[cfg(test)]
mod wine_route_tests;

/// ID3DUserDefinedAnnotation of both kinds of context: no capture tool listens, so events
/// are not nested (-1) and the status is off.
macro_rules! annotation_hooks {
    ($($imp:ident),*) => {$(
        impl $imp {
            pub(crate) fn begin_event(&self, _name: &PCWSTR) -> i32 {
                -1
            }
            pub(crate) fn end_event(&self) -> i32 {
                -1
            }
            pub(crate) fn set_marker(&self, _name: &PCWSTR) {}
            pub(crate) fn get_status(&self) -> BOOL {
                FALSE
            }
        }
    )*};
}
annotation_hooks!(Context_Impl, Deferred_Impl);
use deferred::{CommandList, CommandList_Impl, Deferred, Deferred_Impl, DeferredState};

/// An ID3D11DeviceContext1 state object (CreateDeviceContextState): owns the immediate
/// context's state while it is not the active one. SwapDeviceContextState moves the state
/// between the context and its state objects by exchange: the
/// recorder's binding block and the held references change owner, nothing is copied slot by
/// slot, and no reference is taken or given back (the parked references stay the context's,
/// tallied in `refs`: invisible in the objects' app counts, as D3D11's state objects keep them).
#[implement(ID3DDeviceContextState)]
pub struct ContextState {
    device: ID3D11Device,
    /// The state while the object is not active. None: never active (activating it gives
    /// the cleared state), or active now (the state is the context's).
    parked: Mutex<Option<Box<Parked>>>,
    private: Private,
}

/// An inactive state: what `Context` keeps of the immediate context's state outside its
/// own fields' locks, field for field (see `Context_Impl::swap_device_context_state`).
struct Parked {
    rec: SavedState,
    /// Hold slots (`hold`), each nonzero one owning a tallied context reference.
    holds: crate::recorder::Holds,
    /// Render targets (context references, as `Context::rtvs`).
    rtvs: Vec<Option<ID3D11RenderTargetView>>,
    outputs: Vec<Sub>,
    /// The predicate (a context reference) and value.
    predication: (Option<ID3D11Predicate>, BOOL),
}

impl Parked {
    fn cleared() -> Box<Parked> {
        Box::new(Parked {
            rec: SavedState::cleared(),
            holds: Default::default(),
            rtvs: Vec::new(),
            outputs: Vec::new(),
            predication: (None, false.into()),
        })
    }
}

impl Drop for ContextState {
    /// A parked state's references go with the object (released outside every lock).
    fn drop(&mut self) {
        let Some(p) = self.parked.get_mut().ok().and_then(Option::take) else {
            return;
        };
        p.release();
    }
}

impl Parked {
    /// Gives back the context references a parked state holds (outside every lock).
    fn release(self: Box<Self>) {
        let Parked {
            holds,
            rtvs,
            predication,
            ..
        } = *self;
        release_held(holds.ptrs);
        drop_context_refs(rtvs);
        drop_context_refs(vec![predication.0]);
    }
}

impl ContextState_Impl {
    fn get_device(&self, out: OutRef<ID3D11Device>) {
        let _ = out.write(Some(self.device.clone()));
    }
}

/// Every piece of immediate-context state an app can set, captured through the context's
/// own Get* methods and restored through its Set* methods.
#[derive(Default)]
pub struct Snapshot {
    layout: Option<ID3D11InputLayout>,
    vbs: Vec<Option<ID3D11Buffer>>,
    strides: Vec<u32>,
    offsets: Vec<u32>,
    ib: Option<ID3D11Buffer>,
    ib_format: DXGI_FORMAT,
    ib_offset: u32,
    topology: D3D_PRIMITIVE_TOPOLOGY,
    vs: Option<ID3D11VertexShader>,
    hs: Option<ID3D11HullShader>,
    ds: Option<ID3D11DomainShader>,
    gs: Option<ID3D11GeometryShader>,
    ps: Option<ID3D11PixelShader>,
    cs: Option<ID3D11ComputeShader>,
    /// per stage (VS, HS, DS, GS, PS, CS): constant buffers + ranges, views, samplers
    cbs: [Vec<Option<ID3D11Buffer>>; 6],
    cb_first: [Vec<u32>; 6],
    cb_num: [Vec<u32>; 6],
    srvs: [Vec<Option<ID3D11ShaderResourceView>>; 6],
    samplers: [Vec<Option<ID3D11SamplerState>>; 6],
    cs_uavs: Vec<Option<ID3D11UnorderedAccessView>>,
    rs: Option<ID3D11RasterizerState>,
    viewports: Vec<D3D11_VIEWPORT>,
    scissors: Vec<RECT>,
    rtvs: Vec<Option<ID3D11RenderTargetView>>,
    dsv: Option<ID3D11DepthStencilView>,
    ps_uavs: Vec<Option<ID3D11UnorderedAccessView>>,
    blend: Option<ID3D11BlendState>,
    blend_factor: [f32; 4],
    sample_mask: u32,
    depth: Option<ID3D11DepthStencilState>,
    stencil_ref: u32,
    so: Vec<Option<ID3D11Buffer>>,
    predicate: Option<ID3D11Predicate>,
    predicate_value: BOOL,
}

/// Slots up to and including the last bound one (apply runs after ClearState, so the
/// unbound tail is cleared already and need not be set again).
fn bound<T>(v: &[Option<T>]) -> usize {
    v.iter().rposition(Option::is_some).map_or(0, |i| i + 1)
}

impl Snapshot {
    /// The context's current state.
    ///
    /// # Safety
    /// `c` is a live immediate context.
    unsafe fn capture(c: &ID3D11DeviceContext1) -> Snapshot {
        const CB: usize = D3D11_COMMONSHADER_CONSTANT_BUFFER_API_SLOT_COUNT as usize;
        const SRV: usize = D3D11_COMMONSHADER_INPUT_RESOURCE_SLOT_COUNT as usize;
        const SAM: usize = D3D11_COMMONSHADER_SAMPLER_SLOT_COUNT as usize;
        const VB: usize = D3D11_IA_VERTEX_INPUT_RESOURCE_SLOT_COUNT as usize;
        let mut s = Snapshot {
            vbs: vec![None; VB],
            strides: vec![0; VB],
            offsets: vec![0; VB],
            cs_uavs: vec![None; D3D11_1_UAV_SLOT_COUNT as usize],
            rtvs: vec![None; D3D11_SIMULTANEOUS_RENDER_TARGET_COUNT as usize],
            ps_uavs: vec![None; D3D11_1_UAV_SLOT_COUNT as usize],
            so: vec![None; 4],
            ..Default::default()
        };
        for i in 0..6 {
            s.cbs[i] = vec![None; CB];
            s.cb_first[i] = vec![0; CB];
            s.cb_num[i] = vec![0; CB];
            s.srvs[i] = vec![None; SRV];
            s.samplers[i] = vec![None; SAM];
        }
        // SAFETY: per the contract; every array is as long as the count passed.
        unsafe {
            s.layout = c.IAGetInputLayout().ok();
            c.IAGetVertexBuffers(
                0,
                VB as u32,
                Some(s.vbs.as_mut_ptr()),
                Some(s.strides.as_mut_ptr()),
                Some(s.offsets.as_mut_ptr()),
            );
            c.IAGetIndexBuffer(
                Some(&mut s.ib),
                Some(&mut s.ib_format),
                Some(&mut s.ib_offset),
            );
            s.topology = c.IAGetPrimitiveTopology();
            c.VSGetShader(&mut s.vs, None, None);
            c.HSGetShader(&mut s.hs, None, None);
            c.DSGetShader(&mut s.ds, None, None);
            c.GSGetShader(&mut s.gs, None, None);
            c.PSGetShader(&mut s.ps, None, None);
            c.CSGetShader(&mut s.cs, None, None);
            macro_rules! stage {
                ($i:expr, $cb:ident, $srv:ident, $sam:ident) => {{
                    c.$cb(
                        0,
                        CB as u32,
                        Some(s.cbs[$i].as_mut_ptr()),
                        Some(s.cb_first[$i].as_mut_ptr()),
                        Some(s.cb_num[$i].as_mut_ptr()),
                    );
                    c.$srv(0, Some(&mut s.srvs[$i]));
                    c.$sam(0, Some(&mut s.samplers[$i]));
                }};
            }
            stage!(
                0,
                VSGetConstantBuffers1,
                VSGetShaderResources,
                VSGetSamplers
            );
            stage!(
                1,
                HSGetConstantBuffers1,
                HSGetShaderResources,
                HSGetSamplers
            );
            stage!(
                2,
                DSGetConstantBuffers1,
                DSGetShaderResources,
                DSGetSamplers
            );
            stage!(
                3,
                GSGetConstantBuffers1,
                GSGetShaderResources,
                GSGetSamplers
            );
            stage!(
                4,
                PSGetConstantBuffers1,
                PSGetShaderResources,
                PSGetSamplers
            );
            stage!(
                5,
                CSGetConstantBuffers1,
                CSGetShaderResources,
                CSGetSamplers
            );
            c.CSGetUnorderedAccessViews(0, Some(&mut s.cs_uavs));
            s.rs = c.RSGetState().ok();
            // the bound counts first (a null array returns the count)
            let mut n = 0;
            c.RSGetViewports(&mut n, None);
            s.viewports = vec![D3D11_VIEWPORT::default(); n as usize];
            c.RSGetViewports(&mut n, Some(s.viewports.as_mut_ptr()));
            let mut n = 0;
            c.RSGetScissorRects(&mut n, None);
            s.scissors = vec![RECT::default(); n as usize];
            c.RSGetScissorRects(&mut n, Some(s.scissors.as_mut_ptr()));
            c.OMGetRenderTargetsAndUnorderedAccessViews(
                Some(&mut s.rtvs),
                Some(&mut s.dsv),
                0,
                Some(&mut s.ps_uavs),
            );
            c.OMGetBlendState(
                Some(&mut s.blend),
                Some(&mut s.blend_factor),
                Some(&mut s.sample_mask),
            );
            c.OMGetDepthStencilState(Some(&mut s.depth), Some(&mut s.stencil_ref));
            c.SOGetTargets(Some(&mut s.so));
            c.GetPredication(Some(&mut s.predicate), Some(&mut s.predicate_value));
        }
        s
    }

    /// Sets this state on the context (after ClearState: unset slots stay cleared).
    ///
    /// # Safety
    /// `c` is a live immediate context.
    unsafe fn apply(&self, c: &ID3D11DeviceContext1) {
        // SAFETY: per the contract; arrays as captured.
        unsafe {
            c.ClearState();
            c.IASetInputLayout(self.layout.as_ref());
            // only the bound slots: SwapDeviceContextState runs twice per Direct2D
            // BeginDraw/EndDraw (Office's UI: thousands a second while it animates), and
            // re-setting 128 empty views per stage was most of its cost
            let n = bound(&self.vbs);
            if n > 0 {
                c.IASetVertexBuffers(
                    0,
                    n as u32,
                    Some(self.vbs.as_ptr()),
                    Some(self.strides.as_ptr()),
                    Some(self.offsets.as_ptr()),
                );
            }
            c.IASetIndexBuffer(self.ib.as_ref(), self.ib_format, self.ib_offset);
            c.IASetPrimitiveTopology(self.topology);
            c.VSSetShader(self.vs.as_ref(), None);
            c.HSSetShader(self.hs.as_ref(), None);
            c.DSSetShader(self.ds.as_ref(), None);
            c.GSSetShader(self.gs.as_ref(), None);
            c.PSSetShader(self.ps.as_ref(), None);
            c.CSSetShader(self.cs.as_ref(), None);
            macro_rules! stage {
                ($i:expr, $cb:ident, $srv:ident, $sam:ident) => {{
                    let n = bound(&self.cbs[$i]);
                    if n > 0 {
                        c.$cb(
                            0,
                            n as u32,
                            Some(self.cbs[$i].as_ptr()),
                            Some(self.cb_first[$i].as_ptr()),
                            Some(self.cb_num[$i].as_ptr()),
                        );
                    }
                    let n = bound(&self.srvs[$i]);
                    if n > 0 {
                        c.$srv(0, Some(&self.srvs[$i][..n]));
                    }
                    let n = bound(&self.samplers[$i]);
                    if n > 0 {
                        c.$sam(0, Some(&self.samplers[$i][..n]));
                    }
                }};
            }
            stage!(
                0,
                VSSetConstantBuffers1,
                VSSetShaderResources,
                VSSetSamplers
            );
            stage!(
                1,
                HSSetConstantBuffers1,
                HSSetShaderResources,
                HSSetSamplers
            );
            stage!(
                2,
                DSSetConstantBuffers1,
                DSSetShaderResources,
                DSSetSamplers
            );
            stage!(
                3,
                GSSetConstantBuffers1,
                GSSetShaderResources,
                GSSetSamplers
            );
            stage!(
                4,
                PSSetConstantBuffers1,
                PSSetShaderResources,
                PSSetSamplers
            );
            stage!(
                5,
                CSSetConstantBuffers1,
                CSSetShaderResources,
                CSSetSamplers
            );
            let n = bound(&self.cs_uavs);
            if n > 0 {
                c.CSSetUnorderedAccessViews(0, n as u32, Some(self.cs_uavs.as_ptr()), None);
            }
            c.RSSetState(self.rs.as_ref());
            if !self.viewports.is_empty() {
                c.RSSetViewports(Some(&self.viewports));
            }
            if !self.scissors.is_empty() {
                c.RSSetScissorRects(Some(&self.scissors));
            }
            let n = bound(&self.rtvs);
            let u = bound(&self.ps_uavs).max(n);
            if n > 0 || u > n || self.dsv.is_some() {
                c.OMSetRenderTargetsAndUnorderedAccessViews(
                    Some(&self.rtvs[..n]),
                    self.dsv.as_ref(),
                    n as u32,
                    (u - n) as u32,
                    Some(self.ps_uavs[n..u].as_ptr()),
                    None,
                );
            }
            c.OMSetBlendState(
                self.blend.as_ref(),
                Some(&self.blend_factor),
                self.sample_mask,
            );
            c.OMSetDepthStencilState(self.depth.as_ref(), self.stencil_ref);
            let n = bound(&self.so);
            if n > 0 {
                let offs = [0u32; 4];
                c.SOSetTargets(n as u32, Some(self.so.as_ptr()), Some(offs.as_ptr()));
            }
            if self.predicate.is_some() {
                c.SetPredication(self.predicate.as_ref(), self.predicate_value.as_bool());
            }
        }
    }
}

/// Whether rendering is skipped under SetPredication's (predicate, value): the predicate's
/// result, taken now, equals the value (see `Context_Impl::set_predication`). Borrows the
/// predicate: no reference of our own through its hooked Release (`refs`).
fn predicate_skips(p: Option<&ID3D11Predicate>, value: BOOL, completed: u64) -> bool {
    p.and_then(|q| q.cast_object_ref::<Predicate>().ok())
        .and_then(|q| q.core.predicate_result(completed))
        .is_some_and(|r| r == value.as_bool())
}

/// The query state behind an ID3D11Asynchronous of this device (queries and predicates).
fn query_core(a: &ID3D11Asynchronous) -> Option<&QueryCore> {
    if let Ok(q) = a.cast_object_ref::<Query>() {
        return Some(&q.core);
    }
    a.cast_object_ref::<Predicate>().ok().map(|p| &p.core)
}

macro_rules! query_hooks {
    ($($imp:ident),*) => {$(
        impl $imp {
            fn get_device(&self, out: OutRef<ID3D11Device>) {
                let _ = out.write(Some(self.device.clone()));
            }
            fn get_desc(&self, d: *mut D3D11_QUERY_DESC) {
                if !d.is_null() {
                    // SAFETY: caller-provided out pointer of the documented type.
                    unsafe { *d = self.core.desc };
                }
            }
            fn get_data_size(&self) -> u32 {
                self.core.data_size()
            }
        }
    )*};
}
query_hooks!(Query_Impl, Predicate_Impl);

state_hooks!(
    DepthStencilState_Impl / D3D11_DEPTH_STENCIL_DESC,
    SamplerState_Impl / D3D11_SAMPLER_DESC,
);
private_hooks!(
    Factory_Impl,
    Adapter_Impl,
    Output_Impl,
    SwapChain_Impl,
    Device_Impl,
    Context_Impl,
    Texture1D_Impl,
    Texture2D_Impl,
    Texture3D_Impl,
    Buffer_Impl,
    Rtv_Impl,
    Srv_Impl,
    Dsv_Impl,
    Uav_Impl,
    VertexShader_Impl,
    PixelShader_Impl,
    ComputeShader_Impl,
    GeometryShader_Impl,
    InputLayout_Impl,
    BlendState_Impl,
    RasterizerState_Impl,
    DepthStencilState_Impl,
    SamplerState_Impl,
    Query_Impl,
    Predicate_Impl,
    ContextState_Impl,
    Fence_Impl,
    Deferred_Impl,
    CommandList_Impl,
    HullShader_Impl,
    DomainShader_Impl,
    ClassLinkage_Impl,
);

// ---------------------------------------------------------------- DXGI hooks

fn parent(of: &impl Interface, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
    // SAFETY: riid/pp come from the caller per IDXGIObject::GetParent.
    unsafe { of.query(riid, pp) }.ok()
}

impl Factory_Impl {
    fn me(&self) -> IDXGIFactory2 {
        self.to_interface::<IDXGIFactory7>().into()
    }
    fn get_parent(&self, _riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
        if !pp.is_null() {
            // SAFETY: out pointer per GetParent.
            unsafe { *pp = std::ptr::null_mut() };
        }
        Err(E_NOINTERFACE.into())
    }
    fn enum_adapters(&self, i: u32) -> Result<IDXGIAdapter> {
        self.enum_adapters1(i).and_then(|a| a.cast())
    }
    fn enum_adapters1(&self, i: u32) -> Result<IDXGIAdapter1> {
        if i > 0 {
            return Err(DXGI_ERROR_NOT_FOUND.into());
        }
        let a: IDXGIAdapter4 = Adapter {
            factory: self.me(),
            output: Mutex::new(None),
            private: Private::default(),
        }
        .into();
        if let Ok(u) = a.cast::<IUnknown>() {
            retval_guards::install_Adapter(&u);
        }
        wine_route::hook_adapter(&a);
        Ok(a.into())
    }
    fn make_window_association(&self, _hwnd: HWND, _flags: DXGI_MWA_FLAGS) -> Result<()> {
        Ok(())
    }
    fn get_window_association(&self) -> Result<HWND> {
        Ok(HWND::default())
    }
    fn is_current(&self) -> BOOL {
        TRUE
    }
    fn create_swap_chain(
        &self,
        device: Ref<IUnknown>,
        desc: *const DXGI_SWAP_CHAIN_DESC,
        out: OutRef<IDXGISwapChain>,
    ) -> HRESULT {
        if desc.is_null() || device.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: non-null per check; layout per DXGI.
        let d = unsafe { &*desc };
        let d1 = DXGI_SWAP_CHAIN_DESC1 {
            Width: d.BufferDesc.Width,
            Height: d.BufferDesc.Height,
            Format: d.BufferDesc.Format,
            SampleDesc: d.SampleDesc,
            BufferUsage: d.BufferUsage,
            BufferCount: d.BufferCount,
            SwapEffect: d.SwapEffect,
            Flags: d.Flags,
            ..Default::default()
        };
        // the fullscreen part, for a foreign D3D12 queue's swap chain made by Wine's DXGI
        let full = DXGI_SWAP_CHAIN_FULLSCREEN_DESC {
            RefreshRate: d.BufferDesc.RefreshRate,
            ScanlineOrdering: d.BufferDesc.ScanlineOrdering,
            Scaling: d.BufferDesc.Scaling,
            Windowed: d.Windowed,
        };
        match self.make_swap_chain(device.unwrap().clone(), d.OutputWindow, d1, Some(&full)) {
            Ok(sc) => {
                // ours; Wine's (a foreign D3D12 queue's) got the fullscreen description already
                if !d.Windowed.as_bool() && sc.cast_object_ref::<SwapChain>().is_ok() {
                    // SAFETY: plain COM call on our swap chain.
                    let _ = unsafe { sc.SetFullscreenState(true, None) };
                }
                out.write(sc.cast().ok())
                    .map_or_else(|e| e.code(), |_| S_OK)
            }
            Err(e) => e.code(),
        }
    }
    fn create_swap_chain_for_hwnd(
        &self,
        device: Ref<IUnknown>,
        hwnd: HWND,
        desc: *const DXGI_SWAP_CHAIN_DESC1,
        full: *const DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
        _restrict: Ref<IDXGIOutput>,
    ) -> Result<IDXGISwapChain1> {
        if desc.is_null() || device.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: checked non-null; `full` is null or the app's description.
        self.make_swap_chain(device.unwrap().clone(), hwnd, unsafe { *desc }, unsafe {
            full.as_ref()
        })
    }
    /// `full`: the app's fullscreen description, used only for a foreign D3D12 queue's swap
    /// chain (ours go fullscreen through SetFullscreenState).
    fn make_swap_chain(
        &self,
        device: IUnknown,
        hwnd: HWND,
        d: DXGI_SWAP_CHAIN_DESC1,
        full: Option<&DXGI_SWAP_CHAIN_FULLSCREEN_DESC>,
    ) -> Result<IDXGISwapChain1> {
        self.make_swap_chain_ex(device, hwnd, d, full, false)
    }
    /// `comp`: a composition swap chain (no window; `composition.rs`).
    fn make_swap_chain_ex(
        &self,
        device: IUnknown,
        hwnd: HWND,
        mut d: DXGI_SWAP_CHAIN_DESC1,
        full: Option<&DXGI_SWAP_CHAIN_FULLSCREEN_DESC>,
        comp: bool,
    ) -> Result<IDXGISwapChain1> {
        // DISCARD, SEQUENTIAL, FLIP_SEQUENTIAL, FLIP_DISCARD; 1-16 buffers, 2 at least
        // for the flip model
        let flip = matches!(d.SwapEffect.0, 3 | 4);
        if !matches!(d.SwapEffect.0, 0 | 1 | 3 | 4)
            || d.BufferCount == 0
            || d.BufferCount > 16
            || (flip && d.BufferCount < 2)
        {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        if d.Width == 0 || d.Height == 0 {
            let mut r = RECT::default();
            // SAFETY: valid out pointer; hwnd from the app.
            let _ = unsafe { GetClientRect(hwnd, &mut r) };
            d.Width = (r.right - r.left).max(1) as u32;
            d.Height = (r.bottom - r.top).max(1) as u32;
        }
        if d.Format == DXGI_FORMAT_UNKNOWN {
            d.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        }
        // another implementation's D3D12 queue (Wine's d3d12 on vkd3d): Wine's DXGI presents it
        if wine_route::foreign_d3d12_queue(&device) {
            return wine_route::wine_swap_chain(&device, hwnd, &d, full);
        }
        // One line per swap chain: which window an app (or Chromium's GPU process, for a
        // window of the browser process) really presents to.
        log_line(&format!(
            "{} {:#x} {}x{} format {} buffers {} effect {} flags {:#x}",
            if comp {
                "composition swap chain alpha"
            } else {
                "swap chain hwnd"
            },
            if comp {
                d.AlphaMode.0 as usize
            } else {
                hwnd.0 as usize
            },
            d.Width,
            d.Height,
            d.Format.0,
            d.BufferCount,
            d.SwapEffect.0,
            d.Flags
        ));
        let waitable = if d.Flags & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32 != 0
        {
            Some(Waitable::new().ok_or(Error::from(E_OUTOFMEMORY))?)
        } else {
            None
        };
        // One of our D3D12 command queues presents through its D3D11 device's executor
        // (another implementation's went to Wine's DXGI above).
        let (device, d12) = match d3d12::Chain::from_queue(&device, d.BufferCount) {
            Some((chain, d11)) => (d11.cast::<IUnknown>()?, Some(chain)),
            None => (device, None),
        };
        // Waitable swap chains start at a frame latency of 1 (DXGI); others follow the
        // device's IDXGIDevice1 latency at every Present.
        let sc = SwapChain {
            factory: self.me(),
            device,
            hwnd,
            comp: comp.then(|| Arc::new(Mutex::new(composition::CompState::default()))),
            desc: Mutex::new(d),
            buffer: Mutex::new(None),
            extra: Mutex::new(Vec::new()),
            pacer: Mutex::new(FramePacer::new(display_clock(), 1)),
            waitable,
            source: Mutex::new((0, 0)),
            background: Mutex::new([0.0, 0.0, 0.0, 0.0]),
            staging: Mutex::new(None),
            layer: std::sync::OnceLock::new(),
            hdr: Mutex::new(hdr::HdrState::default()),
            pw: vmmate_gpucmd::presentwait::Counters::new(),
            fs: fullscreen::FsCore::new(hwnd),
            full_desc: full.copied().unwrap_or_default(),
            turns: Mutex::new(Default::default()),
            d12,
            private: Private::default(),
        };
        let sc: IDXGISwapChain4 = sc.into();
        if let Ok(u) = sc.cast::<IUnknown>() {
            retval_guards::install_SwapChain(&u);
            hotpatch::swap_chain(&u);
        }
        Ok(sc.into())
    }
}

/// A byte count as a SIZE_T field: at most isize::MAX rounded down to MiB (a 32-bit process).
fn size_t(v: u64) -> usize {
    let cap = (isize::MAX as u64) & !((1u64 << 20) - 1);
    usize::try_from(v.min(cap)).unwrap_or(0)
}

impl Adapter_Impl {
    fn get_parent(&self, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
        parent(&self.factory, riid, pp)
    }
    fn enum_outputs(&self, i: u32) -> Result<IDXGIOutput> {
        if i > 0 {
            return Err(DXGI_ERROR_NOT_FOUND.into());
        }
        let mut cache = self.output.lock().map_err(|_| Error::from(E_FAIL))?;
        if let Some(o) = cache.as_ref().and_then(|w| w.upgrade()) {
            return Ok(o.into());
        }
        let o: IDXGIOutput6 = Output {
            adapter: self.to_interface::<IDXGIAdapter4>().into(),
            private: Private::default(),
        }
        .into();
        if let Ok(u) = o.cast::<IUnknown>() {
            retval_guards::install_Output(&u);
        }
        *cache = o.downgrade().ok();
        Ok(o.into())
    }
    fn get_desc1(&self) -> Result<DXGI_ADAPTER_DESC1> {
        // VMMATE_D3D12_CAPS=next (the default): the host's memory (vmmate_d3d12::caps::video_memory)
        let (dedicated, shared) = hostcaps::video_memory();
        let mut d = DXGI_ADAPTER_DESC1 {
            VendorId: 0x106b,
            // next: the prefix's id for this GPU (win32u / D3DKMT), else 0x0001
            DeviceId: hostcaps::device_id(),
            // SIZE_T: a 32-bit process sees the sizes capped below 2 GiB (isize::MAX rounded
            // to MiB), not wrapped or 0xFFFFFFFF, so one that reads them as a signed int sees
            // a positive size
            DedicatedVideoMemory: size_t(dedicated),
            SharedSystemMemory: size_t(shared),
            // Wine's adapter's under `d3d12: wine` (a D3D12 device made through our adapter
            // reports that one; wine_route), else our own
            AdapterLuid: wine_route::adapter_luid().unwrap_or(LUID {
                LowPart: 0x766d_6d00,
                HighPart: 0,
            }),
            ..Default::default()
        };
        // the one identity win32u's registry, D3DKMT and WMI also report (crate::gpuident)
        let id = crate::gpuident::get();
        // NVIDIA's vendor id while the NGX front end serves (com/nvapi.rs): DLSS games offer DLSS
        // only on an NVIDIA adapter (DXMT does the same)
        d.VendorId = if upscale::ngx_enabled() {
            crate::gpuident::VENDOR_NVIDIA
        } else {
            id.vendor
        };
        d.DeviceId = id.device;
        d.SubSysId = id.subsys;
        d.Revision = id.revision;
        crate::gpuident::copy_wide(&mut d.Description, &id.name);
        Ok(d)
    }
    fn get_desc(&self) -> Result<DXGI_ADAPTER_DESC> {
        let d1 = self.get_desc1()?;
        Ok(DXGI_ADAPTER_DESC {
            Description: d1.Description,
            VendorId: d1.VendorId,
            DeviceId: d1.DeviceId,
            SubSysId: d1.SubSysId,
            Revision: d1.Revision,
            DedicatedVideoMemory: d1.DedicatedVideoMemory,
            DedicatedSystemMemory: d1.DedicatedSystemMemory,
            SharedSystemMemory: d1.SharedSystemMemory,
            AdapterLuid: d1.AdapterLuid,
        })
    }
    fn check_interface_support(&self, iid: *const GUID) -> Result<i64> {
        // SAFETY: caller passes a GUID pointer.
        let iid = unsafe { iid.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        // D3D10 devices (and DXGI's own); DXGI answers DXGI_ERROR_UNSUPPORTED for D3D11
        if *iid == IDXGIDevice::IID
            || *iid == windows::Win32::Graphics::Direct3D10::ID3D10Device::IID
            || *iid == ID3D10Device1::IID
        {
            // the UMD version: the display class key's DriverVersion (crate::gpuident)
            Ok(crate::gpuident::get().driver_version as i64)
        } else {
            Err(DXGI_ERROR_UNSUPPORTED.into())
        }
    }
}

/// DXGI 1.2-1.6 adapter methods.
impl Adapter_Impl {
    fn get_desc2(&self) -> Result<DXGI_ADAPTER_DESC2> {
        let d = self.get_desc1()?;
        Ok(DXGI_ADAPTER_DESC2 {
            Description: d.Description,
            VendorId: d.VendorId,
            DeviceId: d.DeviceId,
            SubSysId: d.SubSysId,
            Revision: d.Revision,
            DedicatedVideoMemory: d.DedicatedVideoMemory,
            DedicatedSystemMemory: d.DedicatedSystemMemory,
            SharedSystemMemory: d.SharedSystemMemory,
            AdapterLuid: d.AdapterLuid,
            Flags: d.Flags,
            GraphicsPreemptionGranularity: DXGI_GRAPHICS_PREEMPTION_DMA_BUFFER_BOUNDARY,
            ComputePreemptionGranularity: DXGI_COMPUTE_PREEMPTION_DMA_BUFFER_BOUNDARY,
        })
    }
    fn get_desc3(&self) -> Result<DXGI_ADAPTER_DESC3> {
        let d = self.get_desc1()?;
        Ok(DXGI_ADAPTER_DESC3 {
            Description: d.Description,
            VendorId: d.VendorId,
            DeviceId: d.DeviceId,
            SubSysId: d.SubSysId,
            Revision: d.Revision,
            DedicatedVideoMemory: d.DedicatedVideoMemory,
            DedicatedSystemMemory: d.DedicatedSystemMemory,
            SharedSystemMemory: d.SharedSystemMemory,
            AdapterLuid: d.AdapterLuid,
            // Chromium's D3DSharedFence::IsSupported asks for monitored fences: shared ones
            // exist with VMMATE_D3D_SHARED_FENCE=1 (`shared.rs`)
            Flags: DXGI_ADAPTER_FLAG3(
                d.Flags as i32
                    | if shared::shared_fence_on() {
                        DXGI_ADAPTER_FLAG3_SUPPORT_MONITORED_FENCES.0
                    } else {
                        0
                    },
            ),
            GraphicsPreemptionGranularity: DXGI_GRAPHICS_PREEMPTION_DMA_BUFFER_BOUNDARY,
            ComputePreemptionGranularity: DXGI_COMPUTE_PREEMPTION_DMA_BUFFER_BOUNDARY,
        })
    }
    /// The budget is the adapter's memory of that segment (unified memory: "local" is the
    /// dedicated share); usage is not tracked (0).
    fn query_video_memory_info(
        &self,
        node: u32,
        group: DXGI_MEMORY_SEGMENT_GROUP,
        info: *mut DXGI_QUERY_VIDEO_MEMORY_INFO,
    ) -> Result<()> {
        if info.is_null() || node != 0 {
            return Err(E_INVALIDARG.into());
        }
        // UINT64 fields: the whole size, not the SIZE_T desc's cap in a 32-bit process (MG3)
        let (dedicated, shared) = hostcaps::video_memory();
        let size = match group {
            DXGI_MEMORY_SEGMENT_GROUP_LOCAL => dedicated,
            DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL => shared,
            _ => return Err(E_INVALIDARG.into()),
        };
        // VMMATE_D3D12_CAPS=next: the local budget shrinks under memory pressure and the
        // usage is what the executor's GPU has allocated (one pool: all of it is "local")
        let (a, host) = hostcaps::answers();
        let (budget, usage) = if a.host_memory && group == DXGI_MEMORY_SEGMENT_GROUP_LOCAL {
            (
                vmmate_d3d12::caps::budget(size, host.pressure),
                host.allocated,
            )
        } else {
            (size, 0)
        };
        // SAFETY: checked non-null out pointer.
        unsafe {
            *info = DXGI_QUERY_VIDEO_MEMORY_INFO {
                Budget: budget,
                CurrentUsage: usage,
                AvailableForReservation: budget / 2,
                CurrentReservation: 0,
            }
        };
        Ok(())
    }
    fn set_video_memory_reservation(
        &self,
        node: u32,
        _group: DXGI_MEMORY_SEGMENT_GROUP,
        _bytes: u64,
    ) -> Result<()> {
        if node != 0 {
            return Err(E_INVALIDARG.into());
        }
        Ok(())
    }
    /// G24: the event is set when the budget moves (com/budgetev.rs). VMMATE_DXGI_BUDGET_LIVE=0:
    /// never set, any cookie will do.
    fn register_video_memory_budget_change_notification_event(&self, e: HANDLE) -> Result<u32> {
        budgetev::register(e)
    }
    fn unregister_video_memory_budget_change_notification(&self, cookie: u32) {
        budgetev::unregister(cookie)
    }
    fn register_hardware_content_protection_teardown_status_event(
        &self,
        _e: HANDLE,
    ) -> Result<u32> {
        Ok(1)
    }
    fn unregister_hardware_content_protection_teardown_status(&self, _cookie: u32) {}
}

/// DXGI 1.3-1.6 factory methods (one adapter, the VMMate GPU).
impl Factory_Impl {
    fn get_creation_flags(&self) -> DXGI_CREATE_FACTORY_FLAGS {
        DXGI_CREATE_FACTORY_FLAGS(0)
    }
    fn enum_adapter_by_luid(
        &self,
        luid: &LUID,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        let a = self.enum_adapters1(0)?;
        // SAFETY: the adapter's own description.
        let d = unsafe { a.GetDesc1() }?;
        // a D3D12 device of Wine's d3d12 reports the LUID of the Wine adapter our adapter
        // stood for (wine_route): the same GPU
        if (d.AdapterLuid.LowPart != luid.LowPart || d.AdapterLuid.HighPart != luid.HighPart)
            && !wine_route::is_wine_luid(luid)
        {
            if !pp.is_null() {
                // SAFETY: out pointer per API.
                unsafe { *pp = std::ptr::null_mut() };
            }
            return Err(E_INVALIDARG.into());
        }
        parent(&a, riid, pp)
    }
    fn enum_warp_adapter(&self, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
        // no software adapter: the GPU serves WARP requests
        parent(&self.enum_adapters1(0)?, riid, pp)
    }
    fn check_feature_support(&self, f: DXGI_FEATURE, data: *mut c_void, size: u32) -> Result<()> {
        if f != DXGI_FEATURE_PRESENT_ALLOW_TEARING || data.is_null() || size != 4 {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        // SAFETY: a BOOL-sized out buffer, checked.
        unsafe { *(data as *mut BOOL) = TRUE };
        Ok(())
    }
    fn enum_adapter_by_gpu_preference(
        &self,
        i: u32,
        _pref: DXGI_GPU_PREFERENCE,
        riid: *const GUID,
        pp: *mut *mut c_void,
    ) -> Result<()> {
        match self.enum_adapters1(i) {
            Ok(a) => parent(&a, riid, pp),
            Err(e) => {
                if !pp.is_null() {
                    // SAFETY: out pointer per API.
                    unsafe { *pp = std::ptr::null_mut() };
                }
                Err(e)
            }
        }
    }
    fn register_adapters_changed_event(&self, _e: HANDLE) -> Result<u32> {
        Ok(1)
    }
    fn unregister_adapters_changed_event(&self, _cookie: u32) -> Result<()> {
        Ok(())
    }
}

/// DXGI 1.2-1.6 output methods: DXGI_MODE_DESC1 views of the mode list, an SDR sRGB
/// colour description, no overlays.
impl Output_Impl {
    fn get_display_mode_list1(
        &self,
        format: DXGI_FORMAT,
        flags: DXGI_ENUM_MODES,
        count: *mut u32,
        out: *mut DXGI_MODE_DESC1,
    ) -> Result<()> {
        if count.is_null() {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        let modes: Vec<DXGI_MODE_DESC1> = self.modes(format).iter().map(mode1).collect();
        let _ = flags;
        // SAFETY: count non-null; out holds *count entries when non-null (DXGI contract).
        unsafe {
            if out.is_null() {
                *count = modes.len() as u32;
                return Ok(());
            }
            let n = (*count as usize).min(modes.len());
            std::ptr::copy_nonoverlapping(modes.as_ptr(), out, n);
            if n < modes.len() {
                *count = n as u32;
                return Err(DXGI_ERROR_MORE_DATA.into());
            }
            *count = n as u32;
        }
        Ok(())
    }
    fn find_closest_matching_mode1(
        &self,
        want: *const DXGI_MODE_DESC1,
        out: *mut DXGI_MODE_DESC1,
        dev: Ref<IUnknown>,
    ) -> Result<()> {
        if want.is_null() || out.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: both checked non-null.
        let w = unsafe { &*want };
        let w0 = DXGI_MODE_DESC {
            Width: w.Width,
            Height: w.Height,
            RefreshRate: w.RefreshRate,
            Format: w.Format,
            ScanlineOrdering: w.ScanlineOrdering,
            Scaling: w.Scaling,
        };
        let mut best = DXGI_MODE_DESC::default();
        self.find_closest_matching_mode(&w0, &mut best, dev)?;
        // SAFETY: checked non-null.
        unsafe { *out = mode1(&best) };
        Ok(())
    }
    fn supports_overlays(&self) -> BOOL {
        FALSE
    }
    fn check_overlay_support(&self, _f: DXGI_FORMAT, _dev: Ref<IUnknown>) -> Result<u32> {
        Ok(0)
    }
    fn check_overlay_color_space_support(
        &self,
        _f: DXGI_FORMAT,
        _cs: DXGI_COLOR_SPACE_TYPE,
        _dev: Ref<IUnknown>,
    ) -> Result<u32> {
        Ok(0)
    }
    fn get_desc1(&self) -> Result<DXGI_OUTPUT_DESC1> {
        let d = self.get_desc()?;
        // HDR1: an HDR output on a screen with EDR headroom (VMMATE_HDR=1)
        if let Some(h) = crate::hdr::desc_headroom(hdr::hdr_output(), crate::hdr::executor_minor())
        {
            let o = crate::hdr::output_desc(h);
            return Ok(DXGI_OUTPUT_DESC1 {
                DeviceName: d.DeviceName,
                DesktopCoordinates: d.DesktopCoordinates,
                AttachedToDesktop: d.AttachedToDesktop,
                Rotation: d.Rotation,
                Monitor: d.Monitor,
                BitsPerColor: 10,
                ColorSpace: DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                RedPrimary: o.red,
                GreenPrimary: o.green,
                BluePrimary: o.blue,
                WhitePoint: o.white,
                MinLuminance: o.min_luminance,
                MaxLuminance: o.max_luminance,
                MaxFullFrameLuminance: o.max_full_frame_luminance,
            });
        }
        Ok(DXGI_OUTPUT_DESC1 {
            DeviceName: d.DeviceName,
            DesktopCoordinates: d.DesktopCoordinates,
            AttachedToDesktop: d.AttachedToDesktop,
            Rotation: d.Rotation,
            Monitor: d.Monitor,
            BitsPerColor: 8,
            ColorSpace: DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            RedPrimary: [0.64, 0.33],
            GreenPrimary: [0.30, 0.60],
            BluePrimary: [0.15, 0.06],
            WhitePoint: [0.3127, 0.3290],
            MinLuminance: 0.5,
            MaxLuminance: 270.0,
            MaxFullFrameLuminance: 270.0,
        })
    }
    fn check_hardware_composition_support(&self) -> Result<u32> {
        Ok(0)
    }
}

fn mode1(m: &DXGI_MODE_DESC) -> DXGI_MODE_DESC1 {
    DXGI_MODE_DESC1 {
        Width: m.Width,
        Height: m.Height,
        RefreshRate: m.RefreshRate,
        Format: m.Format,
        ScanlineOrdering: m.ScanlineOrdering,
        Scaling: m.Scaling,
        Stereo: FALSE,
    }
}

/// DXGI 1.4/1.5 swap chain methods: one buffer (index 0) for D3D11, rotating flip-model
/// buffers for D3D12; SDR sRGB output.
impl SwapChain_Impl {
    fn get_current_back_buffer_index(&self) -> u32 {
        self.d12.as_ref().map_or(0, d3d12::Chain::current)
    }
    fn check_color_space_support(&self, cs: DXGI_COLOR_SPACE_TYPE) -> Result<u32> {
        if crate::hdr::enabled() {
            return Ok(self.hdr_support(cs.0));
        }
        Ok(if cs == DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 {
            DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32
        } else {
            0
        })
    }
    fn set_color_space1(&self, cs: DXGI_COLOR_SPACE_TYPE) -> Result<()> {
        if crate::hdr::enabled() {
            return self.hdr_set_color_space(cs.0);
        }
        if cs == DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 {
            Ok(())
        } else {
            Err(E_INVALIDARG.into())
        }
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors IDXGISwapChain3::ResizeBuffers1's parameter list"
    )]
    fn resize_buffers1(
        &self,
        count: u32,
        w: u32,
        h: u32,
        format: DXGI_FORMAT,
        flags: &DXGI_SWAP_CHAIN_FLAG,
        _nodes: *const u32,
        _queues: *const Option<IUnknown>,
    ) -> Result<()> {
        self.resize_buffers(count, w, h, format, flags)
    }
    fn set_hdr_meta_data(&self, t: DXGI_HDR_METADATA_TYPE, n: u32, d: *const c_void) -> Result<()> {
        if crate::hdr::enabled() {
            return self.hdr_set_meta(t.0, n, d);
        }
        Ok(())
    }
}

impl Output_Impl {
    fn get_parent(&self, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
        parent(&self.adapter, riid, pp)
    }
    fn get_desc(&self) -> Result<DXGI_OUTPUT_DESC> {
        // the current (possibly emulated) mode's size: the desktop follows mode changes
        let cur = sysmodes::current();
        let (w, h) = (cur.width, cur.height);
        let mut d = DXGI_OUTPUT_DESC {
            DesktopCoordinates: RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            },
            AttachedToDesktop: TRUE,
            Rotation: DXGI_MODE_ROTATION_IDENTITY,
            ..Default::default()
        };
        set_name(&mut d.DeviceName, "\\\\.\\DISPLAY1");
        // The real HMONITOR of the (single) display: apps match outputs to windows by it
        // (MonitorFromWindow); Qt's vblank service keys its per-output threads on it.
        // SAFETY: plain call.
        d.Monitor = unsafe {
            windows::Win32::Graphics::Gdi::MonitorFromPoint(
                POINT::default(),
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTOPRIMARY,
            )
        };
        Ok(d)
    }
    /// The modes of `format`: the system's modes of its depth (`sysmodes`; 16-bit formats
    /// list the 16 bpp ones, every other format the 32 bpp ones), ascending like a Windows
    /// driver's list. Progressive scan-out, like every real display mode: apps filter on it
    /// (FFXIV's client keeps only `PROGRESSIVE` + `UNSPECIFIED` scaling modes and crashes on
    /// an empty list).
    fn modes(&self, format: DXGI_FORMAT) -> Vec<DXGI_MODE_DESC> {
        if format == DXGI_FORMAT_UNKNOWN {
            return Vec::new(); // no display format, no modes (Wine's dxgi tests)
        }
        let all = sysmodes::all();
        let mut v = crate::modes::of_depth(&all, crate::modes::dxgi_depth(format.0 as u32));
        if v.is_empty() {
            // a depth the display lacks: its 32 bpp modes rather than none
            v = crate::modes::of_depth(&all, 32);
        }
        v.into_iter()
            .map(|m| DXGI_MODE_DESC {
                Width: m.width,
                Height: m.height,
                RefreshRate: DXGI_RATIONAL {
                    Numerator: if m.hz == 0 {
                        display_clock().hz()
                    } else {
                        m.hz
                    },
                    Denominator: 1,
                },
                Format: format,
                ScanlineOrdering: DXGI_MODE_SCANLINE_ORDER_PROGRESSIVE,
                Scaling: DXGI_MODE_SCALING_UNSPECIFIED,
            })
            .collect()
    }
    fn get_display_mode_list(
        &self,
        format: DXGI_FORMAT,
        _flags: DXGI_ENUM_MODES,
        count: *mut u32,
        out: *mut DXGI_MODE_DESC,
    ) -> Result<()> {
        if count.is_null() {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        let modes = self.modes(format);
        // SAFETY: count non-null; out holds *count entries when non-null (DXGI contract).
        unsafe {
            if out.is_null() {
                *count = modes.len() as u32;
                return Ok(());
            }
            let n = (*count as usize).min(modes.len());
            std::ptr::copy_nonoverlapping(modes.as_ptr(), out, n);
            *count = n as u32;
        }
        Ok(())
    }
    fn find_closest_matching_mode(
        &self,
        want: *const DXGI_MODE_DESC,
        out: *mut DXGI_MODE_DESC,
        _dev: Ref<IUnknown>,
    ) -> Result<()> {
        if want.is_null() || out.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: both checked non-null.
        let w = unsafe { &*want };
        // a size is both dimensions or neither; an unknown format needs the device
        if (w.Width == 0) != (w.Height == 0) || (w.Format == DXGI_FORMAT_UNKNOWN && _dev.is_null())
        {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        let fmt = if w.Format == DXGI_FORMAT_UNKNOWN {
            DXGI_FORMAT_B8G8R8A8_UNORM
        } else {
            w.Format
        };
        // no size: the current mode's; then the nearest size, then the nearest refresh rate
        let cur = sysmodes::current();
        let (ww, wh) = if w.Width == 0 {
            (cur.width, cur.height)
        } else {
            (w.Width, w.Height)
        };
        let hz = match w.RefreshRate {
            r if r.Numerator != 0 && r.Denominator != 0 => r.Numerator / r.Denominator,
            _ => cur.hz,
        };
        let best = self
            .modes(fmt)
            .into_iter()
            .min_by_key(|m| {
                let size = (m.Width as i64 - ww as i64).abs() + (m.Height as i64 - wh as i64).abs();
                let rate = (m.RefreshRate.Numerator as i64 - hz as i64).abs();
                (size, rate)
            })
            .ok_or(Error::from(DXGI_ERROR_NOT_FOUND))?;
        // SAFETY: checked non-null.
        unsafe { *out = best };
        Ok(())
    }
    /// Blocks until the display's next vblank, or a little longer after a run of very short
    /// waits ([`vblank::VBlankWait`]: Qt's refresh thread would otherwise report no refresh).
    fn wait_for_v_blank(&self) -> Result<()> {
        sleep_until(vblank::thread_wake(&display_clock(), now_ns()));
        Ok(())
    }
    fn get_frame_statistics(&self, s: *mut DXGI_FRAME_STATISTICS) -> Result<()> {
        if s.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let clock = display_clock();
        let count = clock.count_at(now_ns());
        // SAFETY: checked non-null out pointer.
        unsafe {
            *s = DXGI_FRAME_STATISTICS {
                SyncRefreshCount: count as u32,
                SyncQPCTime: ns_to_qpc(clock.time_of(count)),
                ..Default::default()
            }
        };
        Ok(())
    }
}

impl SwapChain_Impl {
    fn get_parent(&self, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
        parent(&self.factory, riid, pp)
    }
    fn get_device(&self, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
        match &self.d12 {
            // a D3D12 swap chain's "device" is the command queue it was created on
            Some(c) => parent(&c.queue, riid, pp),
            None => parent(&self.device, riid, pp),
        }
    }
    fn d3d_device(&self) -> Result<ID3D11Device> {
        self.device.cast()
    }
    fn back_buffer(&self) -> Result<ID3D11Texture2D> {
        if let Some(c) = &self.d12 {
            return c.texture(c.current(), || self.new_back_texture());
        }
        let mut b = self.buffer.lock().map_err(|_| Error::from(E_FAIL))?;
        if let Some(t) = b.as_ref() {
            return Ok(t.get().clone());
        }
        let t = self.new_back_texture()?;
        *b = Some(refs::Kept::new(&t, refs::view_refs_on()));
        Ok(t)
    }
    /// A new back buffer texture for the swap chain's current description.
    fn new_back_texture(&self) -> Result<ID3D11Texture2D> {
        let d = *self.desc.lock().map_err(|_| Error::from(E_FAIL))?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: d.Width,
            Height: d.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: d.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            // DXGI_SWAP_CHAIN_FLAG_GDI_COMPATIBLE: the buffer takes GetDC (Direct2D's GDI
            // interop render targets ask for it)
            MiscFlags: if d.Flags & DXGI_SWAP_CHAIN_FLAG_GDI_COMPATIBLE.0 as u32 != 0
                && gdi::gdi_format(d.Format)
            {
                D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32
            } else {
                0
            },
            ..Default::default()
        };
        let device = self.d3d_device()?;
        let (gpu, _) = device_gpu(&device)?;
        let t = new_texture(device, &gpu, desc, std::ptr::null())?;
        if let Ok(o) = t.cast_object_ref::<Texture2D>() {
            o.backbuffer.store(true, Ordering::Relaxed);
            // DXGI_USAGE_BACK_BUFFER, + DISCARD_ON_PRESENT for DXGI_SWAP_EFFECT_DISCARD
            let discard = if d.SwapEffect.0 == 0 { 0x200 } else { 0 };
            o.dxgi_usage
                .store(d.BufferUsage.0 | 0x40 | discard, Ordering::Relaxed);
        }
        Ok(t)
    }
    /// GetBuffer: buffer 0 is the back buffer; sequential swap chains (SEQUENTIAL,
    /// FLIP_SEQUENTIAL) also hand out buffers 1..BufferCount, read-only to the app.
    fn get_buffer(&self, i: u32, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
        if let Some(c) = &self.d12 {
            // D3D12: every buffer, as an ID3D12Resource
            let n = self
                .desc
                .lock()
                .map_err(|_| Error::from(E_FAIL))?
                .BufferCount;
            if i >= n {
                return Err(DXGI_ERROR_INVALID_CALL.into());
            }
            return parent(&c.resource(i, || self.new_back_texture())?, riid, pp);
        }
        if i == 0 {
            return parent(&self.back_buffer()?, riid, pp);
        }
        let d = *self.desc.lock().map_err(|_| Error::from(E_FAIL))?;
        if !matches!(d.SwapEffect.0, 1 | 3) || i >= d.BufferCount {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        if let Ok(mut t) = self.turns.lock() {
            t.get_buffer(i);
        }
        let mut extra = self.extra.lock().map_err(|_| Error::from(E_FAIL))?;
        if extra.len() < i as usize {
            extra.resize_with(i as usize, || None);
        }
        let slot = &mut extra[i as usize - 1];
        let t = match slot {
            Some(t) => t.get().clone(),
            None => {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: d.Width,
                    Height: d.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: d.Format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    ..Default::default()
                };
                let device = self.d3d_device()?;
                let (gpu, _) = device_gpu(&device)?;
                let t = new_texture(device, &gpu, desc, std::ptr::null())?;
                if let Ok(o) = t.cast_object_ref::<Texture2D>() {
                    // BACK_BUFFER | READ_ONLY
                    o.dxgi_usage
                        .store(d.BufferUsage.0 | 0x40 | 0x100, Ordering::Relaxed);
                }
                *slot = Some(refs::Kept::new(&t, refs::view_refs_on()));
                t
            }
        };
        parent(&t, riid, pp)
    }
    /// Frames a Present of this swap chain may leave in flight on the GPU: the device's
    /// maximum frame latency, or with LQ1 a waitable swap chain's own ([`vblank::gpu_frames`]).
    fn gpu_latency(&self) -> u32 {
        let device = self
            .d3d_device()
            .ok()
            .and_then(|d| {
                d.cast_object_ref::<Device>()
                    .ok()
                    .map(|d| d.frame_latency())
            })
            .unwrap_or(vblank::DEFAULT_MAX_LATENCY);
        let lq1 = vblank::lq1();
        let chain = self
            .waitable
            .as_ref()
            .filter(|_| lq1)
            .and_then(|_| self.pacer.lock().ok().map(|p| p.max_latency()));
        vblank::gpu_frames(device, chain, lq1)
    }
    /// Paces a Present against the virtual display: queues the frame for its
    /// vblank, sleeping first while `max latency` frames are queued, unless the swap chain
    /// paces on its waitable object or the app asked not to wait.
    fn pace(&self, sync: u32, flags: DXGI_PRESENT) -> HRESULT {
        let block = self.waitable.is_none();
        let latency = if block {
            self.d3d_device()
                .ok()
                .and_then(|d| {
                    d.cast_object_ref::<Device>()
                        .ok()
                        .map(|d| d.frame_latency())
                })
                .unwrap_or(vblank::DEFAULT_MAX_LATENCY)
        } else {
            0
        };
        // performance mode interp's limiter: one frame queued under jit, sync 2
        // while the cadence cap holds
        let fgp = vblank::fg_pace();
        let (sync, latency) = match &fgp {
            Some(f) => {
                // a panic elsewhere never leaves Presents unpaced (F3): the pacer's state is plain
                let mut p = self
                    .pacer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                p.set_clock(display_clock());
                (
                    p.fg_enter(f, now_ns(), sync),
                    if f.jit { 1 } else { latency },
                )
            }
            None => (sync, latency),
        };
        loop {
            let now = now_ns();
            let pace = {
                // a panic elsewhere never leaves Presents unpaced (F3): the pacer's state is plain
                let mut p = self
                    .pacer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                p.set_clock(display_clock());
                if block {
                    p.set_max_latency(latency);
                }
                let pace = p.present(now, sync.min(4), block);
                if let (Pace::Queued { .. }, Some(w)) = (pace, &self.waitable) {
                    let room = p.room_at(now);
                    w.signal_at(room, now);
                    if room > now && crate::pwait::on() {
                        crate::pwait::waited(&self.pw, Cause::Waitable, room - now);
                    }
                }
                pace
            };
            match pace {
                Pace::Queued { vblank, .. } => {
                    if fgp.is_some()
                        && let Ok(mut p) = self.pacer.lock()
                    {
                        p.fg_queued(vblank, sync.min(4));
                    }
                    return S_OK;
                }
                Pace::WaitUntil(_) if flags.0 & DXGI_PRESENT_DO_NOT_WAIT.0 != 0 => {
                    return DXGI_ERROR_WAS_STILL_DRAWING;
                }
                Pace::WaitUntil(t) => {
                    sleep_until(t);
                    if crate::pwait::on() {
                        crate::pwait::waited(&self.pw, Cause::Pace, now_ns().saturating_sub(now));
                    }
                }
            }
        }
    }
    fn present(&self, sync: u32, flags: DXGI_PRESENT) -> HRESULT {
        self.present_dirty(sync, flags, None)
    }
    /// Whether this window's Presents go into its Metal layer (created at the first call).
    fn window_layer(&self) -> bool {
        *self.layer.get_or_init(|| {
            let ok = winemagic_window_layer()
                // SAFETY: the swap chain's window; the export only reads the handle.
                .is_some_and(|f| unsafe { f(self.hwnd, 1) } != 0);
            log_line(if ok {
                "desktop present: the executor draws into the window's Metal layer"
            } else {
                "desktop present: no window layer, reading frames back (GDI)"
            });
            ok
        })
    }
    /// Desktop display: the back buffer is copied into one of two staging textures and the
    /// other one (last Present's copy, already read back) is drawn into the window's client
    /// area with `StretchDIBits`, scaled like DXGI's stretch present: one frame of latency
    /// instead of a GPU round trip per Present. The mapped rows go to GDI as they are (RGBA
    /// formats described by BI_BITFIELDS masks): no per-pixel work in this DLL, which an
    /// x86 app runs under the emulator; win32u converts natively. Headless presents stay
    /// zero-copy.
    fn gdi_present(&self, tex: &ID3D11Texture2D, d: D3D11_TEXTURE2D_DESC) {
        self.gdi_present_at(tex, d, self.hwnd, None);
    }
    /// [`Self::gdi_present`] into `hwnd`; `at`: only that part of the buffer, unscaled at
    /// its client position (a composition swap chain), else the whole buffer stretched to
    /// the client area.
    fn gdi_present_at(
        &self,
        tex: &ID3D11Texture2D,
        d: D3D11_TEXTURE2D_DESC,
        hwnd: HWND,
        at: Option<crate::compplace::Place>,
    ) -> bool {
        if d.SampleDesc.Count > 1 {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                log_line("desktop present of a multisampled back buffer is not drawn");
            }
            return false;
        }
        // (RGBA byte order, R16G16B16A16_FLOAT converted on the CPU)
        let (rgba, fp16) = match d.Format.0 {
            87 | 88 | 90..=93 => (false, false),
            27..=32 => (true, false),
            10 => (true, true),
            _ => return false,
        };
        let Ok(dev) = self.d3d_device() else {
            return false;
        };
        // SAFETY: a COM call on this device.
        let Ok(ctx) = (unsafe { dev.GetImmediateContext() }) else {
            return false;
        };
        // One desktop present at a time over the whole copy-and-draw (concurrent Presents
        // would copy into the texture another one draws from). The context calls below take
        // the device's multithread lock when the app turned protection on, so that lock is
        // taken first, always (the app may toggle protection meanwhile): lock order
        // multithread, then staging.
        let mt = dev.cast_object_ref::<Device>().ok().map(|d| d.mt.clone());
        let _mt = mt.as_deref().map(mt::MtLock::hold);
        let Ok(mut st) = self.staging.lock() else {
            return false;
        };
        let (copy_to, staging) = {
            let key = (d.Width, d.Height, d.Format);
            if st.as_ref().is_none_or(|s| s.key != key) {
                let desc = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    MipLevels: 1,
                    ArraySize: 1,
                    ..d
                };
                let make = || {
                    let mut out = None;
                    // SAFETY: valid desc and out pointer.
                    unsafe { dev.CreateTexture2D(&desc, None, Some(&mut out)) }
                        .ok()
                        .and(out)
                };
                let (Some(a), Some(b)) = (make(), make()) else {
                    return false;
                };
                *st = Some(DesktopStaging {
                    tex: [a, b],
                    key,
                    frames: 0,
                });
            }
            let Some(s) = st.as_mut() else {
                return false;
            };
            let cur = (s.frames % 2) as usize;
            s.frames += 1;
            let show = if desktop_sync() || s.frames == 1 {
                cur
            } else {
                cur ^ 1
            };
            (s.tex[cur].clone(), s.tex[show].clone())
        };
        // SAFETY: COM call on this device's own objects.
        unsafe { ctx.CopyResource(&copy_to, tex) };
        use windows::Win32::Graphics::Gdi::{
            BI_BITFIELDS, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, ReleaseDC,
            SRCCOPY, StretchDIBits,
        };
        /// BITMAPINFO with the three BI_BITFIELDS masks after the header.
        #[repr(C)]
        struct Bmi {
            h: BITMAPINFOHEADER,
            masks: [u32; 3],
        }
        // SAFETY: COM calls on this device's own objects; the mapping is read only while
        // mapped, `pitch` bytes per row for `Height` rows; `Bmi` starts with the header and
        // is laid out as BITMAPINFO with BI_BITFIELDS masks.
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if ctx
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))
                .is_err()
            {
                return false;
            }
            let (w, h) = (d.Width as i32, d.Height as i32);
            // FP16 (scRGB, linear): encoded to 8-bit sRGB rows of `Width` pixels
            let conv = fp16.then(|| {
                fp16_to_srgb8(
                    m.pData.cast_const().cast::<u8>(),
                    m.RowPitch as usize,
                    d.Width as usize,
                    d.Height as usize,
                )
            });
            let (pixels, pitch) = match &conv {
                Some(v) => (v.as_ptr().cast::<c_void>(), d.Width * 4),
                None => (m.pData.cast_const(), m.RowPitch),
            };
            let bmi = Bmi {
                h: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    // DIB rows are 4-byte aligned: a wider pitch is a wider bitmap whose
                    // extra columns the source rectangle crops
                    biWidth: (pitch / 4) as i32,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: if rgba { BI_BITFIELDS.0 } else { BI_RGB.0 },
                    ..Default::default()
                },
                masks: [0x0000_00ff, 0x0000_ff00, 0x00ff_0000],
            };
            let mut rc = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
            // (dst x, y, w, h), (src x, y, w, h); a top-down DIB's source y is from its top row
            let (dst, src) = match at {
                Some(p) => (
                    (p.dx as i32, p.dy as i32, p.w as i32, p.h as i32),
                    (p.sx as i32, p.sy as i32, p.w as i32, p.h as i32),
                ),
                None => ((0, 0, rc.right - rc.left, rc.bottom - rc.top), (0, 0, w, h)),
            };
            let hdc = GetDC(Some(hwnd));
            if !hdc.is_invalid() {
                let mut prof = crate::prof::Scope::new(crate::prof::Ev::DesktopBlit);
                prof.bytes = (w * h) as usize;
                StretchDIBits(
                    hdc,
                    dst.0,
                    dst.1,
                    dst.2,
                    dst.3,
                    src.0,
                    src.1,
                    src.2,
                    src.3,
                    Some(pixels),
                    std::ptr::from_ref(&bmi).cast::<BITMAPINFO>(),
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
                ReleaseDC(Some(hwnd), hdc);
            }
            ctx.Unmap(&staging, 0);
        }
        true
    }
    /// Present with `region` (bounding box of the `Present1` dirty rects, texture pixels)
    /// as the only part that changed; None: the whole buffer.
    /// The Present's flags on the wire: DXGI's, plus how a buffer of another size than the
    /// window's client is shown (the swap chain's `Scaling`; a legacy `CreateSwapChain` chain
    /// stretches, as Windows' bitblt model does; docs/designs/display-modes.md).
    fn wire_flags(&self, flags: DXGI_PRESENT) -> u32 {
        use gc::present_flags as pf;
        if self.comp.is_some() {
            return pf::with_scaling(flags.0, pf::SCALE_NONE);
        }
        let scaling = self.desc.lock().map_or(DXGI_SCALING_STRETCH, |d| d.Scaling);
        let mode = match scaling {
            DXGI_SCALING_NONE => pf::SCALE_NONE,
            DXGI_SCALING_ASPECT_RATIO_STRETCH => pf::SCALE_ASPECT,
            _ => pf::SCALE_STRETCH,
        };
        pf::with_scaling(flags.0, mode)
    }

    /// How this swap chain's buffers take turns (`present_flags` FLIP_*, the executor's zero-copy
    /// presents, `VMMATE_PRESENT_ZEROCOPY`): D3D12's buffers are distinct textures; a D3D11
    /// FLIP_DISCARD swap chain of 2+ buffers renames buffer 0 at each Present (only buffer 0
    /// handed out, never a partial Present), and a blt DISCARD one's contents are undefined
    /// after it too.
    fn flip_model(&self) -> u32 {
        let (Ok((effect, count)), Ok(turns)) = (
            self.desc
                .lock()
                .map(|d| (d.SwapEffect.0 as u32, d.BufferCount)),
            self.turns.lock().map(|t| *t),
        ) else {
            return gc::present_flags::FLIP_NONE;
        };
        turns.model(self.d12.is_some(), self.comp.is_some(), effect, count)
    }

    fn present_dirty(&self, sync: u32, flags: DXGI_PRESENT, region: Option<[u32; 4]>) -> HRESULT {
        if flags.0 & DXGI_PRESENT_TEST.0 == 0
            && let Ok(mut t) = self.turns.lock()
        {
            t.present(region.is_some());
        }
        ftrace::ev(ftrace::Ev::Present, 0);
        let timer = (flags.0 & DXGI_PRESENT_TEST.0 == 0 && crate::pwait::on())
            .then(|| crate::pwait::PresentTimer::start(now_ns(), sync));
        let hr = self.present_dirty_inner(sync, flags, region);
        // The just-in-time sleep once the frame is recorded (a frame queued by pace)
        if let Some(f) = vblank::fg_pace() {
            fg_sleep(&self.pacer, &f);
        }
        if let Some(line) = timer.and_then(|t| {
            t.finish(&self.pw, now_ns(), || {
                format!("d3d hwnd={:x}", self.hwnd.0 as usize)
            })
        }) {
            log_line(&line);
        }
        ftrace::ev(ftrace::Ev::PresentEnd, 0);
        hr
    }

    fn present_dirty_inner(
        &self,
        sync: u32,
        flags: DXGI_PRESENT,
        region: Option<[u32; 4]>,
    ) -> HRESULT {
        if crate::prof::on()
            && let Some(line) = crate::prof::due()
        {
            log_line(&line);
            if let Some(line) = crate::indirect::COUNTS.line() {
                log_line(&line);
            }
            if let Some(line) = crate::d12native::COUNTS.line() {
                log_line(&line);
            }
            if let Some(line) = crate::stall::summary() {
                log_line(&line);
            }
            if ring_space_wait_switch()
                && let Some(line) = self
                    .d3d_device()
                    .ok()
                    .and_then(|d| device_gpu(&d).ok())
                    .and_then(|(g, _)| rec(&g, |r| r.kick_line()))
            {
                log_line(&line);
            }
        }
        for line in crate::dynpool::stats::frame().into_iter().flatten() {
            log_line(&line);
        }
        if let Some(line) = crate::retire2::frame(|| {
            self.d3d_device()
                .ok()
                .and_then(|d| device_gpu(&d).ok())
                .and_then(|(g, _)| rec(&g, |r| r.gpu_live()))
                .unwrap_or((0, 0))
        }) {
            log_line(&line);
        }
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Present);
        // the executor or D3D12 front end removed the device: as after a Windows TDR
        // (poll D3D12 first so a watchdog kill completes fences even if the app only checks Present)
        if self.d12.as_ref().is_some_and(|c| c.core().poll_removed())
            || self
                .d3d_device()
                .is_ok_and(|d| d.cast_object_ref::<Device>().is_ok_and(|d| d.removed()))
        {
            return DXGI_ERROR_DEVICE_REMOVED;
        }
        if flags.0 & DXGI_PRESENT_TEST.0 != 0 {
            return S_OK;
        }
        let paced = self.pace(sync, flags);
        if paced != S_OK {
            return paced;
        }
        if let Some(c) = &self.d12
            && let Some(q) = c.queue_thread()
        {
            // D3D12 with a queue thread: the Present is a queue job after the frame's lists
            // (this thread goes on with the next frame); the synchronous ways (no executor,
            // GDI desktop presents) wait for the queue first.
            if self.comp.is_some() {
                if let Some(target) = self.comp_direct() {
                    return self.present_queued(c, q, target, sync, flags, region);
                }
            } else {
                let executor = self
                    .d3d_device()
                    .and_then(|d| device_gpu(&d))
                    .is_ok_and(|(_, e)| e);
                let desktop = desktop_display();
                if executor && (!desktop || self.window_layer()) {
                    return self.present_queued(c, q, self.hwnd, sync, flags, region);
                }
            }
            // through the core: first the queue gates (`progress`; a no-op without them)
            c.core().queue_drain();
            if c.core().poll_removed() {
                return DXGI_ERROR_DEVICE_REMOVED;
            }
        }
        if let Some(c) = &self.d12 {
            c.core().queue_settle(); // without a queue thread: the same order
        }
        // D3D12: ordered after the queue's submitted work; the next buffer becomes current
        // when this Present is recorded (the guard's drop).
        let _d12 = self.d12.as_ref().map(d3d12::Chain::present_guard);
        let Ok(tex) = self.back_buffer().map(refs::Ours::new) else {
            return S_OK;
        };
        let Ok(t) = tex.cast_object_ref::<Texture2D>() else {
            return S_OK;
        };
        let latency = self.gpu_latency();
        let executor = self
            .d3d_device()
            .and_then(|d| device_gpu(&d))
            .is_ok_and(|(_, e)| e);
        // A visible desktop (winemac.drv is the display driver, `display: "desktop"`): the
        // window is a real macOS window that winemagic's frames never reach. The executor
        // draws Presents into a Metal layer of the window's client area (set up
        // before this Present is recorded, so the executor finds it); without one the frame
        // is read back and drawn into the window with GDI.
        if let Some(comp) = &self.comp {
            return self.comp_present(comp, &tex, sync, flags.0, latency);
        }
        let desktop = desktop_display();
        let layer = desktop && executor && self.window_layer();
        let gamma = self.gamma_for_present();
        let hdr = self.hdr_for_present();
        let timed = crate::pwait::on();
        let (_, latency_wait) = rec_ticket(&t.gpu, |r| {
            r.set_frames_in_flight(latency);
            r.time_present_waits(timed);
            if let Some(g) = &gamma {
                r.set_gamma(self.hwnd.0 as u64, g.as_ref());
            }
            if let Some(h) = hdr {
                r.set_hdr(self.hwnd.0 as u64, h);
            }
            r.present_region(
                t.id,
                self.hwnd.0 as u64,
                sync,
                gc::present_flags::with_flip(self.wire_flags(flags), self.flip_model()),
                region,
            );
            vsync::note(r);
            if timed {
                let queued = r.take_present_wait_ns();
                if queued > 0 {
                    crate::pwait::waited(&self.pw, Cause::Queue, queued);
                }
            }
        })
        .unwrap_or(((), None));
        // F3: the frame-latency wait, with the recorder unlocked
        if let Some(w) = latency_wait {
            let t0 = timed.then(std::time::Instant::now);
            wait_ticket(&t.gpu, &w);
            if let Some(t0) = t0 {
                crate::pwait::waited(&self.pw, Cause::Queue, t0.elapsed().as_nanos() as u64);
            }
        }
        if desktop && !layer {
            self.gdi_present(&tex, t.desc);
            return S_OK;
        }
        if executor {
            return S_OK; // the GPU executor presents
        }
        let Some(present) = winemagic_present() else {
            return S_OK;
        };
        let (w, h) = (t.desc.Width, t.desc.Height);
        let data = t.data.lock().map(|d| d.clone()).unwrap_or_default();
        let bgra = match t.desc.Format.0 {
            87 | 88 | 90..=93 => data,
            27..=32 => {
                let mut v = data;
                for px in v.as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
                v
            }
            _ => return S_OK, // M2: format conversion on the GPU
        };
        // SAFETY: bgra holds w*h*4 bytes (pitch == w*4 for these formats).
        unsafe { present(self.hwnd, bgra.as_ptr(), w, h) };
        S_OK
    }
    /// A D3D12 swap chain's Present as a job of the device's queue thread: waits for room
    /// (at most the frame latency's Presents queued), makes the next buffer current and
    /// queues the executor's Present of this one.
    fn present_queued(
        &self,
        c: &d3d12::Chain,
        q: &Arc<d3d12::QueueThread>,
        target: HWND,
        sync: u32,
        flags: DXGI_PRESENT,
        region: Option<[u32; 4]>,
    ) -> HRESULT {
        let latency = self.gpu_latency();
        // BET-STALL S9/S10: the frame-latency wait on this thread, the queue thread never waits
        // (never on the queue worker: Present would wait for its own record, review B4)
        let gate = (crate::app_latency::on() && !q.on_worker()).then(|| c.latency.clone());
        let number = gate.as_ref().map(|g| g.begin());
        // records this Present (with no ticket) even when it returns early, so no later
        // Present waits for it
        let mut recorded = gate
            .clone()
            .zip(number)
            .map(|(g, n)| crate::app_latency::Recorded::new(g, n));
        if gate.is_none()
            && !q.present_room_unless(latency, || c.core().is_removed())
            && c.core().poll_removed()
        {
            return DXGI_ERROR_DEVICE_REMOVED;
        }
        let Ok(tex) = self.back_buffer().map(refs::Ours::new) else {
            return S_OK;
        };
        let Ok(t) = tex.cast_object_ref::<Texture2D>() else {
            return S_OK;
        };
        let (gpu, id, hwnd) = (t.gpu.clone(), t.id, target.0 as u64);
        // the app's frame-latency wait below needs the recorder alive after the job took `gpu`
        let issuer = gate.is_some().then(|| gpu.clone());
        let wire = gc::present_flags::with_flip(self.wire_flags(flags), self.flip_model());
        // the ramp as of this Present (GR1), not as of when the queue runs it
        let gamma = self.gamma_for_present();
        // HDR1: the colour state as of this Present too
        let hdr = self.hdr_for_present();
        // the job holds the buffer (a swap chain released meanwhile frees it after)
        let keep = SendCom(tex.clone());
        let core = c.core().clone();
        let done = d3d12::PresentDone(q.clone());
        let comp = self.comp.clone().map(|s| (s, c.current()));
        c.advance();
        core.clone().queue_op(
            c.queue_id(),
            Box::new(move || {
                let (_keep, _done) = (keep, done);
                let order = crate::unlocked_wait::lock_counted(
                    &core.replay,
                    crate::unlocked_wait::Which::Replay,
                    crate::bstats::Lock::Replay,
                );
                if core.is_removed() {
                    return;
                }
                core.kicked
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                // a composition swap chain whose target changed since `comp_direct`: held, not
                // shown there. Its state stays locked until the Present is recorded, so no
                // target change returns with a frame for the old window still to come.
                let shown = match &comp {
                    Some((comp, buffer)) => {
                        match composition::shown_in(comp, hwnd, sync, flags.0, *buffer) {
                            Some(st) => Some(st),
                            None => return,
                        }
                    }
                    None => None,
                };
                let app_side = recorded.is_some();
                let latency_wait = rec_ticket(&gpu, |r| {
                    // app-side latency (BET-STALL): the recorder's own wait only as a backstop
                    r.set_frames_in_flight(if app_side { 16 } else { latency });
                    if let Some(g) = &gamma {
                        r.set_gamma(hwnd, g.as_ref());
                    }
                    if let Some(h) = hdr {
                        r.set_hdr(hwnd, h);
                    }
                    r.present_region(id, hwnd, sync, wire, region);
                    vsync::note(r);
                    app_side.then(|| r.present_ticket()).flatten()
                })
                .and_then(|(frame, w)| {
                    if let Some(g) = recorded.as_mut() {
                        g.set(frame);
                    }
                    w
                });
                drop(shown);
                // the app's Present `latency` frames later may wait for this one from now on
                drop(recorded);
                // F3: the frame-latency wait runs with the replay lock released too, so other
                // queues' replays and signals go on meanwhile
                drop(order);
                if let Some(w) = latency_wait {
                    wait_ticket(&gpu, &w);
                }
            }),
            None,
            true,
        );
        // BET-STALL fix A: Present `n` is queued first, then the app waits for frame
        // `n - latency`, as DXGI's queue holds frame n's work while Present blocks and DXVK's
        // Present presents before SyncFrameLatency. Waiting before queueing held frame n's
        // Present (and with VMMATE_D3D12_COALESCE_SUBMIT the un-kicked tail of its lists) off the
        // executor for the whole wait: one frame less in flight than with the switch off.
        if let (Some(g), Some(n), Some(gpu)) = (&gate, number, &issuer) {
            let queued = crate::bstats::Timer::start();
            let frame = g.turn_unless(n, latency, crate::app_latency::RECORD_TIMEOUT, || {
                c.core().is_removed()
            });
            queued.stop(crate::bstats::col::PW_D12Q_NS);
            if c.core().poll_removed() {
                return DXGI_ERROR_DEVICE_REMOVED;
            }
            if let Some(f) = frame {
                wait_ticket(gpu, &f);
            }
        }
        S_OK
    }
    /// Present1: dirty rectangles become the region the executor copies (their bounding
    /// box). Only for swap effects whose buffer keeps its contents between presents
    /// (sequential, flip): with DISCARD the app redraws everything. A scroll rectangle
    /// moves pixels outside the dirty rects, which a region copy would not show: such
    /// presents copy the whole buffer.
    fn present1(
        &self,
        sync: u32,
        flags: DXGI_PRESENT,
        p: *const DXGI_PRESENT_PARAMETERS,
    ) -> HRESULT {
        // SAFETY: the app passes a valid DXGI_PRESENT_PARAMETERS or null.
        let region = unsafe { p.as_ref() }.and_then(|p| {
            if p.DirtyRectsCount == 0 || p.pDirtyRects.is_null() || !p.pScrollRect.is_null() {
                return None;
            }
            let d = self.desc.lock().ok().map(|d| *d)?;
            if d.SwapEffect == DXGI_SWAP_EFFECT_DISCARD {
                return None;
            }
            // SAFETY: `DirtyRectsCount` RECTs at `pDirtyRects` (checked non-null).
            let rects = unsafe {
                std::slice::from_raw_parts(p.pDirtyRects, p.DirtyRectsCount.min(4096) as usize)
            };
            let rects: Vec<[i32; 4]> = rects
                .iter()
                .map(|r| [r.left, r.top, r.right, r.bottom])
                .collect();
            crate::recorder::dirty_bounds(&rects, d.Width, d.Height)
        });
        self.present_dirty(sync, flags, region)
    }
    fn get_desc1(&self) -> Result<DXGI_SWAP_CHAIN_DESC1> {
        self.desc.lock().map(|d| *d).map_err(|_| E_FAIL.into())
    }
    fn get_desc(&self) -> Result<DXGI_SWAP_CHAIN_DESC> {
        let d = self.get_desc1()?;
        Ok(DXGI_SWAP_CHAIN_DESC {
            BufferDesc: DXGI_MODE_DESC {
                Width: d.Width,
                Height: d.Height,
                RefreshRate: DXGI_RATIONAL {
                    Numerator: display_clock().hz(),
                    Denominator: 1,
                },
                Format: d.Format,
                ..Default::default()
            },
            SampleDesc: d.SampleDesc,
            BufferUsage: d.BufferUsage,
            BufferCount: d.BufferCount,
            OutputWindow: self.hwnd,
            Windowed: (!self.is_fullscreen()).into(),
            SwapEffect: d.SwapEffect,
            Flags: d.Flags,
        })
    }
    fn resize_buffers(
        &self,
        count: u32,
        w: u32,
        h: u32,
        fmt: DXGI_FORMAT,
        flags: &DXGI_SWAP_CHAIN_FLAG,
    ) -> Result<()> {
        // D3D12: the queue's work runs first (DXGI waits for the GPU before it releases the
        // buffers). Queued Presents hold their buffer until they ran; draining before the
        // reference check below keeps those from counting as the app's references. Not
        // under `desc`: nothing the queue runs needs it, but a Present on the app's side does.
        if let Some(c) = &self.d12 {
            if c.core().poll_removed() {
                return Err(DXGI_ERROR_DEVICE_REMOVED.into());
            }
            c.core().queue_drain();
            if c.core().poll_removed() {
                return Err(DXGI_ERROR_DEVICE_REMOVED.into());
            }
        }
        let mut d = self.desc.lock().map_err(|_| Error::from(E_FAIL))?;
        // a new count follows creation's rules (1-16, 2 at least for the flip model)
        let flip = matches!(d.SwapEffect.0, 3 | 4);
        if count != 0 && (count > 16 || (flip && count < 2)) {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        // DXGI: every reference to the buffers (the app's, its views', the context's
        // bindings of those) must be gone. This side holds none outside a Present (queued
        // ones drained above; a synchronous one concurrent with this ResizeBuffers on
        // another thread, which DXGI does not allow either).
        // The count Release reports: the app's (a hidden slot reference is not in it) and, for
        // a plain one, the slot's too. The probe is ours: no device decision redone for it.
        let held_elsewhere = |k: &refs::Kept<ID3D11Texture2D>| {
            let t = k.get();
            // SAFETY: AddRef/Release pair on a live texture (the swap chain's reference).
            let n = refs::internal_release(|| unsafe {
                (Interface::vtable(t).base__.base__.base__.AddRef)(t.as_raw());
                (Interface::vtable(t).base__.base__.base__.Release)(t.as_raw())
            });
            n > u32::from(!k.hidden())
        };
        let busy = self
            .buffer
            .lock()
            .map_err(|_| Error::from(E_FAIL))?
            .iter()
            .any(held_elsewhere)
            || self
                .extra
                .lock()
                .map_err(|_| Error::from(E_FAIL))?
                .iter()
                .flatten()
                .any(held_elsewhere);
        if busy {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        let (mut w, mut h) = (w, h);
        if (w == 0 || h == 0) && self.comp.is_some() {
            // no window to size from: a composition swap chain keeps its size
            (w, h) = (d.Width, d.Height);
        } else if w == 0 || h == 0 {
            let mut r = RECT::default();
            // SAFETY: valid out pointer.
            let _ = unsafe { GetClientRect(self.hwnd, &mut r) };
            w = (r.right - r.left).max(1) as u32;
            h = (r.bottom - r.top).max(1) as u32;
        }
        d.Width = w;
        d.Height = h;
        if count != 0 {
            d.BufferCount = count;
        }
        if fmt != DXGI_FORMAT_UNKNOWN {
            d.Format = fmt;
        }
        d.Flags = flags.0 as u32;
        drop(d);
        if let Some(comp) = &self.comp {
            composition::resized(comp);
        }
        // the slots' references given back after their locks (the last one frees the texture,
        // and its device reference may redo the device's decision)
        let old = self.buffer.lock().map_err(|_| Error::from(E_FAIL))?.take();
        let extra = std::mem::take(&mut *self.extra.lock().map_err(|_| Error::from(E_FAIL))?);
        drop((old, extra));
        if let Ok(mut t) = self.turns.lock() {
            t.resize();
        }
        if let Some(c) = &self.d12 {
            c.reset(count);
        }
        Ok(())
    }
    fn get_containing_output(&self) -> Result<IDXGIOutput> {
        let dxgi: IDXGIDevice = self.device.cast()?;
        // SAFETY: plain COM calls.
        unsafe { dxgi.GetAdapter()?.EnumOutputs(0) }
    }
    fn get_hwnd(&self) -> Result<HWND> {
        // composition swap chains have no window (DXGI_ERROR_INVALID_CALL, as on Windows)
        if self.comp.is_some() {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        Ok(self.hwnd)
    }
    /// IDXGISwapChain1::SetRotation: the virtual display is never rotated, so only the
    /// identity is accepted (SDL3's renderer sets it on flip-model swap chains).
    fn set_rotation(&self, r: DXGI_MODE_ROTATION) -> Result<()> {
        if r == DXGI_MODE_ROTATION_IDENTITY || r == DXGI_MODE_ROTATION_UNSPECIFIED {
            Ok(())
        } else {
            Err(DXGI_ERROR_INVALID_CALL.into())
        }
    }
    fn get_rotation(&self) -> Result<DXGI_MODE_ROTATION> {
        Ok(DXGI_MODE_ROTATION_IDENTITY)
    }
    fn set_background_color(&self, c: *const DXGI_RGBA) -> Result<()> {
        if c.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: the app's colour.
        let c = unsafe { c.read_unaligned() };
        if let Ok(mut g) = self.background.lock() {
            *g = [c.r, c.g, c.b, c.a];
        }
        Ok(())
    }
    fn get_background_color(&self) -> Result<DXGI_RGBA> {
        let [r, g, b, a] = self.background.lock().map(|g| *g).unwrap_or_default();
        Ok(DXGI_RGBA { r, g, b, a })
    }
    fn get_last_present_count(&self) -> Result<u32> {
        let p = self.pacer.lock().map_err(|_| Error::from(E_FAIL))?;
        Ok(p.presents())
    }
    fn get_frame_statistics(&self, s: *mut DXGI_FRAME_STATISTICS) -> Result<()> {
        if s.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let st = {
            let mut p = self.pacer.lock().map_err(|_| Error::from(E_FAIL))?;
            p.set_clock(display_clock());
            p.stats(now_ns())
        };
        // SAFETY: checked non-null out pointer.
        unsafe {
            *s = DXGI_FRAME_STATISTICS {
                PresentCount: st.present_count,
                PresentRefreshCount: st.present_refresh_count as u32,
                SyncRefreshCount: st.sync_refresh_count as u32,
                SyncQPCTime: ns_to_qpc(st.sync_time),
                SyncGPUTime: 0,
            }
        };
        Ok(())
    }
    fn set_maximum_frame_latency(&self, n: u32) -> Result<()> {
        let Some(w) = &self.waitable else {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        };
        if n == 0 || n > vblank::MAX_FRAME_LATENCY {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        let mut p = self.pacer.lock().map_err(|_| Error::from(E_FAIL))?;
        p.set_clock(display_clock());
        p.set_max_latency(n);
        let now = now_ns();
        w.signal_at(p.room_at(now), now);
        Ok(())
    }
    fn get_maximum_frame_latency(&self) -> Result<u32> {
        if self.waitable.is_none() {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        let p = self.pacer.lock().map_err(|_| Error::from(E_FAIL))?;
        Ok(p.max_latency())
    }
    /// A new handle to the waitable object (the app closes it), signalled while the frame
    /// queue has room.
    fn get_frame_latency_waitable_object(&self) -> HANDLE {
        let Some(w) = &self.waitable else {
            return HANDLE::default();
        };
        let mut h = HANDLE::default();
        // SAFETY: duplicating our own handle within this process.
        let ok = unsafe {
            let me = GetCurrentProcess();
            DuplicateHandle(me, w.0, me, &mut h, 0, false, DUPLICATE_SAME_ACCESS)
        };
        if ok.is_ok() { h } else { HANDLE::default() }
    }
    fn set_source_size(&self, w: u32, h: u32) -> Result<()> {
        let d = self.get_desc1()?;
        if w == 0 || h == 0 || w > d.Width || h > d.Height {
            return Err(E_INVALIDARG.into());
        }
        *self.source.lock().map_err(|_| Error::from(E_FAIL))? = (w, h);
        Ok(())
    }
    fn get_source_size(&self, w: *mut u32, h: *mut u32) -> Result<()> {
        if w.is_null() || h.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let d = self.get_desc1()?;
        let (sw, sh) = *self.source.lock().map_err(|_| Error::from(E_FAIL))?;
        let (sw, sh) = if sw == 0 {
            (d.Width, d.Height)
        } else {
            (sw, sh)
        };
        // SAFETY: checked non-null out pointers.
        unsafe {
            *w = sw;
            *h = sh;
        }
        Ok(())
    }
    /// Matrix transforms apply to composition swap chains only.
    fn set_matrix_transform(&self, _m: *const DXGI_MATRIX_3X2_F) -> Result<()> {
        Err(DXGI_ERROR_INVALID_CALL.into())
    }
    fn get_matrix_transform(&self, _m: *mut DXGI_MATRIX_3X2_F) -> Result<()> {
        Err(DXGI_ERROR_INVALID_CALL.into())
    }
}

// ---------------------------------------------------------------- D3D11 hooks

/// The recorder of the device behind `d`, and whether a GPU executor consumes it.
fn device_gpu(d: &ID3D11Device) -> Result<(Gpu, bool)> {
    let dev = d.cast_object_ref::<Device>()?;
    Ok((dev.gpu.clone(), dev.executor))
}

/// The reserve before the lock for a create that records on `gpu` (`VMMATE_RING_SPACE_WAIT=1`;
/// None with the switch off): the device's, only when `gpu` is the device's own recorder, so the
/// ring the reserve polls is always the ring the create pushes to (a caller that records on
/// another recorder, e.g. composition's surfaces, gets none and records as `rec` does).
fn reserve_on(d: &ID3D11Device, gpu: &Gpu) -> Option<Arc<RingReserve>> {
    let dev = d.cast_object_ref::<Device>().ok()?;
    if !Arc::ptr_eq(&dev.gpu, gpu) {
        return None;
    }
    dev.reserve.clone()
}

/// MipLevels, with 0 (= full chain) resolved for the largest dimension `max_dim`.
fn mip_count(levels: u32, max_dim: u32) -> u32 {
    if levels != 0 {
        levels
    } else {
        32 - max_dim.max(1).leading_zeros()
    }
}

/// The shape of any texture (1D: height = depth = 1; 3D: array = 1).
#[derive(Clone, Copy)]
struct Shape {
    w: u32,
    h: u32,
    d: u32,
    mips: u32,
    array: u32,
    format: DXGI_FORMAT,
}

/// One subresource: its full box, bytes per data row, data rows per slice, slices, and
/// texel rows per data row.
#[derive(Clone, Copy)]
struct SubGeo {
    extent: gc::Box3,
    row_bytes: usize,
    rows: usize,
    slices: usize,
    block: u32,
}

impl Shape {
    fn tex1d(d: &D3D11_TEXTURE1D_DESC) -> Self {
        Shape {
            w: d.Width,
            h: 1,
            d: 1,
            mips: d.MipLevels.max(1),
            array: d.ArraySize.max(1),
            format: d.Format,
        }
    }
    fn tex2d(d: &D3D11_TEXTURE2D_DESC) -> Self {
        Shape {
            w: d.Width,
            h: d.Height,
            d: 1,
            mips: d.MipLevels.max(1),
            array: d.ArraySize.max(1),
            format: d.Format,
        }
    }
    fn tex3d(d: &D3D11_TEXTURE3D_DESC) -> Self {
        Shape {
            w: d.Width,
            h: d.Height,
            d: d.Depth,
            mips: d.MipLevels.max(1),
            array: 1,
            format: d.Format,
        }
    }
    fn subresources(&self) -> u32 {
        self.mips.saturating_mul(self.array)
    }
    /// Bytes of every subresource, tightly packed (single-sampled), saturating: the memory
    /// ledger's size, which nothing caps (16384² RGBA32F alone is 4 GiB, past a 32-bit usize).
    fn bytes(&self) -> u64 {
        (0..self.subresources())
            .map(|s| {
                let g = self.sub(s);
                (g.row_bytes as u64)
                    .saturating_mul(g.rows as u64)
                    .saturating_mul(g.slices as u64)
            })
            .fold(0, u64::saturating_add)
    }
    fn sub(&self, sub: u32) -> SubGeo {
        let mip = (sub % self.mips).min(31);
        let (w, h, d) = (
            (self.w >> mip).max(1),
            (self.h >> mip).max(1),
            (self.d >> mip).max(1),
        );
        SubGeo {
            extent: gc::Box3 {
                right: w,
                bottom: h,
                back: d,
                ..Default::default()
            },
            row_bytes: row_pitch(self.format, w) as usize,
            rows: row_count(self.format, h) as usize,
            slices: d as usize,
            block: format_info(self.format).1,
        }
    }
}

fn wire_texture_desc(d: &D3D11_TEXTURE2D_DESC) -> gc::Texture2DDesc {
    gc::Texture2DDesc {
        width: d.Width,
        height: d.Height,
        mip_levels: d.MipLevels,
        array_size: d.ArraySize,
        format: crate::format::stored_format(d.Format.0 as u32, crate::format::a8_as_r8()),
        sample_count: d.SampleDesc.Count,
        sample_quality: d.SampleDesc.Quality,
        usage: d.Usage.0 as u32,
        bind_flags: d.BindFlags,
        cpu_access: d.CPUAccessFlags,
        misc_flags: d.MiscFlags,
    }
}

fn wire_texture1d_desc(d: &D3D11_TEXTURE1D_DESC) -> gc::Texture1DDesc {
    gc::Texture1DDesc {
        width: d.Width,
        mip_levels: d.MipLevels,
        array_size: d.ArraySize,
        format: crate::format::stored_format(d.Format.0 as u32, crate::format::a8_as_r8()),
        usage: d.Usage.0 as u32,
        bind_flags: d.BindFlags,
        cpu_access: d.CPUAccessFlags,
        misc_flags: d.MiscFlags,
    }
}

fn wire_texture3d_desc(d: &D3D11_TEXTURE3D_DESC) -> gc::Texture3DDesc {
    gc::Texture3DDesc {
        width: d.Width,
        height: d.Height,
        depth: d.Depth,
        mip_levels: d.MipLevels,
        format: crate::format::stored_format(d.Format.0 as u32, crate::format::a8_as_r8()),
        usage: d.Usage.0 as u32,
        bind_flags: d.BindFlags,
        cpu_access: d.CPUAccessFlags,
        misc_flags: d.MiscFlags,
    }
}

/// Box `b` lies inside `extent` (a subresource's full box): right / bottom (and back for a
/// 3D texture) at most the extent's, rounded up to whole `block`s (a block-compressed mip
/// smaller than a block is written as one block). An empty box is "within" (callers treat
/// it as a no-op).
pub(crate) fn box_within(b: &D3D11_BOX, extent: &gc::Box3, block: u32, three_d: bool) -> bool {
    let blk = block.max(1);
    b.right <= extent.right.next_multiple_of(blk)
        && b.bottom <= extent.bottom.next_multiple_of(blk)
        && (!three_d || b.back <= extent.back)
}

fn wire_box(b: &D3D11_BOX) -> gc::Box3 {
    gc::Box3 {
        left: b.left,
        top: b.top,
        front: b.front,
        right: b.right,
        bottom: b.bottom,
        back: b.back,
    }
}

/// Subresource `sub` of a 2D texture: its full box, bytes per data row, data rows, and
/// texel rows per data row.
fn sub_geometry(d: &D3D11_TEXTURE2D_DESC, sub: u32) -> (gc::Box3, usize, usize, u32) {
    let g = Shape::tex2d(d).sub(sub);
    (g.extent, g.row_bytes, g.rows, g.block)
}

/// `slices` slices of `rows` rows of `row_bytes` app bytes (`pitch` / `slice_pitch` apart).
///
/// # Safety
/// `src` must be readable for `(slices - 1) * slice_pitch + (rows - 1) * pitch +
/// row_bytes` bytes during `'a` (or null).
unsafe fn app_volume<'a>(
    src: *const c_void,
    pitch: usize,
    slice_pitch: usize,
    g: &SubGeo,
    rows: usize,
    slices: usize,
) -> Volume<'a> {
    let len = if rows == 0 || slices == 0 || src.is_null() {
        0
    } else {
        (slices - 1) * slice_pitch + (rows - 1) * pitch + g.row_bytes
    };
    Volume {
        slice: Upload {
            src: if len == 0 {
                &[]
            } else {
                // SAFETY: non-null `src` is readable for `len` bytes during 'a (the caller's
                // contract, `len` computed as it states).
                unsafe { std::slice::from_raw_parts(src as *const u8, len) }
            },
            src_pitch: pitch,
            row_bytes: g.row_bytes,
            rows: if len == 0 { 0 } else { rows },
            block: g.block,
        },
        slices: if len == 0 { 0 } else { slices },
        depth_pitch: slice_pitch,
    }
}

/// `rows` rows of `row_bytes` app bytes, `pitch` apart from `src`.
///
/// # Safety
/// `src` must be readable for `(rows - 1) * pitch + row_bytes` bytes during `'a`.
unsafe fn app_rows<'a>(
    src: *const c_void,
    pitch: usize,
    row_bytes: usize,
    rows: usize,
    block: u32,
) -> Upload<'a> {
    let len = if rows == 0 || src.is_null() {
        0
    } else {
        (rows - 1) * pitch + row_bytes
    };
    Upload {
        src: if len == 0 {
            &[]
        } else {
            // SAFETY: non-null `src` is readable for `len` bytes during 'a (the caller's contract,
            // `len` computed as it states).
            unsafe { std::slice::from_raw_parts(src as *const u8, len) }
        },
        src_pitch: pitch,
        row_bytes,
        rows: if len == 0 { 0 } else { rows },
        block,
    }
}

/// `n` entries of an app array of optional interfaces (empty if null).
///
/// # Safety
/// `p`, when non-null, points to `n` entries valid during `'a`.
unsafe fn com_slice<'a, I>(p: *const Option<I>, n: u32) -> &'a [Option<I>] {
    if p.is_null() || n == 0 {
        &[]
    } else {
        // SAFETY: caller contract.
        unsafe { std::slice::from_raw_parts(p, n as usize) }
    }
}

fn new_texture(
    device: ID3D11Device,
    gpu: &Gpu,
    mut desc: D3D11_TEXTURE2D_DESC,
    init: *const D3D11_SUBRESOURCE_DATA,
) -> Result<ID3D11Texture2D> {
    if desc.Width == 0 || desc.Height == 0 || desc.Width > 16384 || desc.Height > 16384 {
        return Err(E_INVALIDARG.into());
    }
    // GDI interop (D3D11_RESOURCE_MISC_GDI_COMPATIBLE): a single-sample render target of
    // a B8G8R8A8 format, not a staging resource, not shared with a keyed mutex (documented
    // as mutually exclusive)
    if desc.MiscFlags & gdi::MISC_GDI_COMPATIBLE != 0
        && (desc.Usage == D3D11_USAGE_STAGING
            || !gdi::gdi_format(desc.Format)
            || desc.BindFlags & D3D11_BIND_RENDER_TARGET.0 as u32 == 0
            || desc.SampleDesc.Count > 1
            || desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32 != 0)
    {
        return Err(E_INVALIDARG.into());
    }
    desc.MipLevels = mip_count(desc.MipLevels, desc.Width.max(desc.Height));
    desc.ArraySize = desc.ArraySize.max(1);
    desc.SampleDesc.Count = desc.SampleDesc.Count.max(1);
    if crate::planar::is_planar(desc.Format.0 as u32) {
        return planar_tex::new_planar_texture(device, gpu, desc, init);
    }
    let pitch = row_pitch(desc.Format, desc.Width);
    let rows = row_count(desc.Format, desc.Height);
    let keep = keeps_shadow(&device, desc.Usage, desc.CPUAccessFlags, desc.MiscFlags);
    let shadow_len = pitch as usize * rows as usize;
    let mut data = if keep {
        vec![0u8; shadow_len]
    } else {
        Vec::new()
    };
    let mem = ledger_share(
        crate::retire2::Kind::Tex,
        || {
            Shape::tex2d(&desc)
                .bytes()
                .saturating_mul(u64::from(desc.SampleDesc.Count))
        },
        shadow_len,
        keep,
    );
    if keep
        // SAFETY: init, when non-null, is an array of one entry per subresource (D3D11).
        && let Some(i) = unsafe { init.as_ref() }
        && !i.pSysMem.is_null()
    {
        let src_pitch = if i.SysMemPitch == 0 {
            pitch
        } else {
            i.SysMemPitch
        } as usize;
        debug_assert!(
            (rows as usize - 1) * src_pitch + pitch as usize
                <= crate::format::tight_footprint(
                    desc.Format.0 as u32,
                    desc.Width,
                    desc.Height,
                    1,
                    src_pitch,
                    0,
                )
        );
        for y in 0..rows as usize {
            // SAFETY: the app guarantees `rows` rows of SysMemPitch bytes.
            let row = unsafe {
                std::slice::from_raw_parts(
                    (i.pSysMem as *const u8).add(y * src_pitch),
                    pitch as usize,
                )
            };
            data[y * pitch as usize..(y + 1) * pitch as usize].copy_from_slice(row);
        }
    }
    let mut ups = Vec::new();
    if !init.is_null() {
        for sub in 0..desc.MipLevels * desc.ArraySize {
            // SAFETY: one D3D11_SUBRESOURCE_DATA per subresource.
            let sd = unsafe { &*init.add(sub as usize) };
            if sd.pSysMem.is_null() {
                break;
            }
            let (extent, row_bytes, rows, block) = sub_geometry(&desc, sub);
            let pitch = if sd.SysMemPitch == 0 {
                row_bytes
            } else {
                sd.SysMemPitch as usize
            };
            // SAFETY: the app passes rows of SysMemPitch bytes covering the subresource.
            let up = unsafe { app_rows(sd.pSysMem, pitch, row_bytes, rows, block) };
            debug_assert!(
                up.src.len()
                    <= crate::format::tight_footprint(
                        desc.Format.0 as u32,
                        extent.right,
                        extent.bottom,
                        1,
                        pitch,
                        0,
                    )
            );
            ups.push((up, extent));
        }
    }
    let res = reserve_on(&device, gpu);
    let heap = crate::recorder::heap_need(ups.iter().filter_map(|(u, _)| u.total()));
    let id = rec_staged(gpu, res.as_deref(), 0, heap, |r| {
        let t = crate::recorder::A8Texture {
            bind: desc.BindFlags,
            width: desc.Width,
            height: desc.Height,
            depth: 0,
            mips: desc.MipLevels,
            array: desc.ArraySize,
            misc: desc.MiscFlags,
        };
        note_a8_texture(gpu, r, desc.Format, t);
        r.create_texture2d(wire_texture_desc(&desc), &ups)
    })
    .unwrap_or(0);
    let shared = shared::share(gpu, id, &desc);
    let data = Arc::new(Texture2DData {
        device: WeakDev::new(&device),
        gpu: gpu.clone(),
        id,
        chroma: 0,
        desc,
        pitch,
        data: Mutex::new(data),
        backbuffer: AtomicBool::new(false),
        dxgi_usage: AtomicU32::new(0),
        gdi: Mutex::new(None),
        private: Private::default(),
        shared,
        km_held: AtomicBool::new(false),
        _mem: mem,
    });
    if let Some(s) = &data.shared {
        s.set_creator(&data);
    }
    Ok(Texture2D::com(data))
}

/// Per-subresource initial data of a texture as volumes (`None` from the first
/// subresource without data on).
///
/// # Safety
/// `init`, when non-null, points to one D3D11_SUBRESOURCE_DATA per subresource whose
/// memory covers that subresource at its pitches, valid during `'a`.
unsafe fn init_volumes<'a>(
    shape: &Shape,
    init: *const D3D11_SUBRESOURCE_DATA,
) -> Vec<(Volume<'a>, gc::Box3)> {
    let mut out = Vec::new();
    if init.is_null() {
        return out;
    }
    for sub in 0..shape.subresources() {
        // SAFETY: caller contract.
        let sd = unsafe { &*init.add(sub as usize) };
        if sd.pSysMem.is_null() {
            break;
        }
        let g = shape.sub(sub);
        let pitch = match sd.SysMemPitch {
            0 => g.row_bytes,
            p => p as usize,
        };
        let slice_pitch = match sd.SysMemSlicePitch {
            0 => pitch * g.rows,
            p => p as usize,
        };
        // SAFETY: caller contract.
        let v = unsafe { app_volume(sd.pSysMem, pitch, slice_pitch, &g, g.rows, g.slices) };
        debug_assert!(
            v.slice.src.len()
                <= crate::format::tight_footprint(
                    shape.format.0 as u32,
                    g.extent.right,
                    g.extent.bottom,
                    g.extent.back,
                    pitch,
                    slice_pitch,
                )
        );
        out.push((v, g.extent));
    }
    out
}

/// Whether a new resource of this device keeps its CPU shadow (`crate::retire2::keeps_shadow`).
fn keeps_shadow(device: &ID3D11Device, usage: D3D11_USAGE, cpu: u32, misc: u32) -> bool {
    let executor = device_gpu(device).is_ok_and(|(_, e)| e);
    crate::retire2::keeps_shadow(crate::retire2::on(), executor, usage.0 as u32, cpu, misc)
}

/// A new resource's share of the memory ledger: `bytes` of `kind` (texture or buffer) and
/// its shadow of `shadow` bytes, or the shadow it did not get (`kept` false).
fn ledger_share(
    kind: crate::retire2::Kind,
    bytes: impl FnOnce() -> u64,
    shadow: usize,
    kept: bool,
) -> crate::retire2::Held {
    use crate::retire2::{Held, Kind};
    if !crate::retire2::counting() {
        return Held::none();
    }
    let shadow_kind = match (kept, kind) {
        (false, _) => Kind::Elided,
        (true, Kind::Buf) => Kind::BufShadow,
        (true, _) => Kind::TexShadow,
    };
    Held::new(&[(kind, bytes()), (shadow_kind, shadow as u64)])
}

/// Subresource 0 of `init` packed tightly (rows `row_bytes` apart, slices `rows *
/// row_bytes` apart): the CPU shadow's initial contents (zeros without data).
fn shadow_of(init: &[(Volume<'_>, gc::Box3)], g: &SubGeo) -> Vec<u8> {
    let mut data = vec![0u8; g.row_bytes * g.rows * g.slices];
    if let Some((v, _)) = init.first() {
        let s = &v.slice;
        for z in 0..v.slices.min(g.slices) {
            for r in 0..s.rows.min(g.rows) {
                let from = z * v.depth_pitch + r * s.src_pitch;
                let to = (z * g.rows + r) * g.row_bytes;
                if let Some(row) = s.src.get(from..from + g.row_bytes) {
                    data[to..to + g.row_bytes].copy_from_slice(row);
                }
            }
        }
    }
    data
}

fn new_texture1d(
    device: ID3D11Device,
    gpu: &Gpu,
    mut desc: D3D11_TEXTURE1D_DESC,
    init: *const D3D11_SUBRESOURCE_DATA,
) -> Result<ID3D11Texture1D> {
    if desc.Width == 0 || desc.Width > 16384 {
        return Err(E_INVALIDARG.into());
    }
    desc.MipLevels = mip_count(desc.MipLevels, desc.Width);
    desc.ArraySize = desc.ArraySize.max(1);
    let shape = Shape::tex1d(&desc);
    // SAFETY: D3D11 contract for pInitialData.
    let vols = unsafe { init_volumes(&shape, init) };
    let keep = keeps_shadow(&device, desc.Usage, desc.CPUAccessFlags, desc.MiscFlags);
    let data = if keep {
        shadow_of(&vols, &shape.sub(0))
    } else {
        Vec::new()
    };
    let g0 = shape.sub(0);
    let mem = ledger_share(
        crate::retire2::Kind::Tex,
        || shape.bytes(),
        g0.row_bytes * g0.rows * g0.slices,
        keep,
    );
    let ups: Vec<(Upload, gc::Box3)> = vols.iter().map(|(v, e)| (v.slice, *e)).collect();
    let res = reserve_on(&device, gpu);
    let heap = crate::recorder::heap_need(ups.iter().filter_map(|(u, _)| u.total()));
    let id = rec_staged(gpu, res.as_deref(), 0, heap, |r| {
        let t = crate::recorder::A8Texture {
            bind: desc.BindFlags,
            width: desc.Width,
            height: 1,
            depth: 0,
            mips: desc.MipLevels,
            array: desc.ArraySize,
            misc: desc.MiscFlags,
        };
        note_a8_texture(gpu, r, desc.Format, t);
        r.create_texture1d(wire_texture1d_desc(&desc), &ups)
    })
    .unwrap_or(0);
    Ok(Texture1D::com(Arc::new(Texture1DData {
        device: WeakDev::new(&device),
        gpu: gpu.clone(),
        id,
        desc,
        data: Mutex::new(data),
        private: Private::default(),
        _mem: mem,
    })))
}

fn new_texture3d(
    device: ID3D11Device,
    gpu: &Gpu,
    mut desc: D3D11_TEXTURE3D_DESC,
    init: *const D3D11_SUBRESOURCE_DATA,
) -> Result<ID3D11Texture3D> {
    let max = desc.Width.max(desc.Height).max(desc.Depth);
    if desc.Width == 0 || desc.Height == 0 || desc.Depth == 0 || max > 2048 {
        return Err(E_INVALIDARG.into());
    }
    desc.MipLevels = mip_count(desc.MipLevels, max);
    let shape = Shape::tex3d(&desc);
    // SAFETY: D3D11 contract for pInitialData.
    let vols = unsafe { init_volumes(&shape, init) };
    let g = shape.sub(0);
    let keep = keeps_shadow(&device, desc.Usage, desc.CPUAccessFlags, desc.MiscFlags);
    let data = if keep {
        shadow_of(&vols, &g)
    } else {
        Vec::new()
    };
    let mem = ledger_share(
        crate::retire2::Kind::Tex,
        || shape.bytes(),
        g.row_bytes * g.rows * g.slices,
        keep,
    );
    let res = reserve_on(&device, gpu);
    let heap = crate::recorder::heap_need(vols.iter().filter_map(|(v, _)| v.total()));
    let id = rec_staged(gpu, res.as_deref(), 0, heap, |r| {
        let t = crate::recorder::A8Texture {
            bind: desc.BindFlags,
            width: desc.Width,
            height: desc.Height,
            depth: desc.Depth,
            mips: desc.MipLevels,
            array: 1,
            misc: desc.MiscFlags,
        };
        note_a8_texture(gpu, r, desc.Format, t);
        r.create_texture3d(wire_texture3d_desc(&desc), &vols)
    })
    .unwrap_or(0);
    Ok(Texture3D::com(Arc::new(Texture3DData {
        device: WeakDev::new(&device),
        gpu: gpu.clone(),
        id,
        desc,
        pitch: g.row_bytes as u32,
        data: Mutex::new(data),
        private: Private::default(),
        _mem: mem,
    })))
}

/// What views, copies and maps need to know about a resource.
#[derive(Clone, Copy)]
struct ResInfo {
    id: u32,
    /// A planar texture's chroma plane texture (0: not planar, or a view already mapped to
    /// one plane by `resolve_view`).
    chroma: u32,
    dim: D3D11_RESOURCE_DIMENSION,
    format: DXGI_FORMAT,
    samples: u32,
    mips: u32,
    /// Array size (depth for 3D textures).
    slices: u32,
    /// CPU_ACCESS_READ: Map(READ) reads back from the GPU.
    cpu_read: bool,
    /// Any CPU access (staging/dynamic): its CPU shadow is what a Map(WRITE) starts from.
    mappable: bool,
    shape: Option<Shape>,
    /// D3D11_BIND_* and D3D11_RESOURCE_MISC_* flags; buffers' size and structure stride.
    bind: u32,
    misc: u32,
    byte_width: u32,
    stride: u32,
    /// D3D11_USAGE and CPU access flags (Map rules).
    usage: u32,
    cpu: u32,
    /// A swap chain buffer (render-target views may cast its sRGB-ness).
    backbuffer: bool,
}

/// Two render target views (or none) that render the same subresources: the same view, or
/// views of one resource with equal descriptions (D3D12 apps create a new view per pass;
/// the D3D12 replay's resolve hints look past such a re-bind).
pub(crate) fn same_rtv(
    a: Option<&ID3D11RenderTargetView>,
    b: Option<&ID3D11RenderTargetView>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) if a.as_raw() == b.as_raw() => true,
        (Some(a), Some(b)) => match (a.cast_object_ref::<Rtv>(), b.cast_object_ref::<Rtv>()) {
            (Ok(x), Ok(y)) => {
                x.resource.same(&y.resource)
                    && rtv_view(&x.desc).is_some_and(|v| Some(v) == rtv_view(&y.desc))
            }
            _ => false,
        },
        _ => false,
    }
}

/// [`same_rtv`] for depth/stencil views; the read-only flags may differ (the same depth
/// attachment, bound read-only for a later subpass).
pub(crate) fn same_dsv(
    a: Option<&ID3D11DepthStencilView>,
    b: Option<&ID3D11DepthStencilView>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) if a.as_raw() == b.as_raw() => true,
        (Some(a), Some(b)) => match (a.cast_object_ref::<Dsv>(), b.cast_object_ref::<Dsv>()) {
            (Ok(x), Ok(y)) => {
                let rw = |d: &D3D11_DEPTH_STENCIL_VIEW_DESC| {
                    dsv_view(d).map(|mut v| {
                        v.flags = 0;
                        v
                    })
                };
                x.resource.same(&y.resource) && rw(&x.desc).is_some_and(|v| Some(v) == rw(&y.desc))
            }
            _ => false,
        },
        _ => false,
    }
}

/// Why two bindings differ (resolve-hint diagnostics): `same`, `resource` (another resource)
/// or `view` (the same resource, another view).
pub(crate) fn rtv_diff(
    a: Option<&ID3D11RenderTargetView>,
    b: Option<&ID3D11RenderTargetView>,
) -> String {
    if same_rtv(a, b) {
        return "same".into();
    }
    match (
        a.map(|v| v.cast_object_ref::<Rtv>()),
        b.map(|v| v.cast_object_ref::<Rtv>()),
    ) {
        (Some(Ok(x)), Some(Ok(y))) if x.resource.same(&y.resource) => {
            format!("view {:?} vs {:?}", rtv_view(&x.desc), rtv_view(&y.desc))
        }
        (Some(_), Some(_)) => "resource".into(),
        _ => "bound vs unbound".into(),
    }
}

/// [`rtv_diff`] for depth/stencil views.
pub(crate) fn dsv_diff(
    a: Option<&ID3D11DepthStencilView>,
    b: Option<&ID3D11DepthStencilView>,
) -> String {
    if same_dsv(a, b) {
        return "same".into();
    }
    match (
        a.map(|v| v.cast_object_ref::<Dsv>()),
        b.map(|v| v.cast_object_ref::<Dsv>()),
    ) {
        (Some(Ok(x)), Some(Ok(y))) if x.resource.same(&y.resource) => {
            format!("view {:?} vs {:?}", dsv_view(&x.desc), dsv_view(&y.desc))
        }
        (Some(_), Some(_)) => "resource".into(),
        _ => "bound vs unbound".into(),
    }
}

/// The texture behind a multisampled 2D render target view (`TEXTURE2DMS`: the whole
/// single-slice texture), for the D3D12 replay's resolve hints; None for other views.
pub(crate) fn rtv_ms_texture(v: &ID3D11RenderTargetView) -> Option<u32> {
    let r = v.cast_object_ref::<Rtv>().ok()?;
    if r.desc.ViewDimension != D3D11_RTV_DIMENSION_TEXTURE2DMS {
        return None;
    }
    // SAFETY: a COM call on a live view.
    let res = unsafe { v.GetResource() }.ok()?;
    Some(texture_id(&res)).filter(|&id| id != 0)
}

/// The executor id of a texture (1D, 2D or 3D, not planar), else 0.
pub(crate) fn texture_id(res: &ID3D11Resource) -> u32 {
    let i = resource_info(res);
    if i.chroma != 0 || i.dim == D3D11_RESOURCE_DIMENSION_BUFFER {
        return 0;
    }
    i.id
}

/// The executor id of a buffer or a non-planar texture, else 0 (D3D12 native lists).
pub(crate) fn resource_id(res: &ID3D11Resource) -> u32 {
    let i = resource_info(res);
    if i.chroma != 0 { 0 } else { i.id }
}

/// The executor id of a render target, depth-stencil or unordered-access view, else 0.
pub(crate) fn view_id(v: &ID3D11View) -> u32 {
    if let Ok(r) = v.cast::<ID3D11RenderTargetView>()
        && let Ok(r) = r.cast_object_ref::<Rtv>()
    {
        return r.id;
    }
    if let Ok(d) = v.cast::<ID3D11DepthStencilView>()
        && let Ok(d) = d.cast_object_ref::<Dsv>()
    {
        return d.id;
    }
    if let Ok(u) = v.cast::<ID3D11UnorderedAccessView>()
        && let Ok(u) = u.cast_object_ref::<Uav>()
    {
        return u.id;
    }
    0
}

/// A default texture with CPU access (MapOnDefaultTextures; created only under
/// `VMMATE_D3D11_CAPS=next`).
fn default_texture(i: &ResInfo) -> bool {
    i.usage == D3D11_USAGE_DEFAULT.0 as u32
        && i.dim != D3D11_RESOURCE_DIMENSION_BUFFER
        && i.shape.is_some()
        && i.mappable
}

fn resource_info(res: &ID3D11Resource) -> ResInfo {
    let read = |flags: u32| flags & D3D11_CPU_ACCESS_READ.0 as u32 != 0;
    let mut i = ResInfo {
        id: 0,
        chroma: 0,
        dim: D3D11_RESOURCE_DIMENSION_UNKNOWN,
        format: DXGI_FORMAT_UNKNOWN,
        samples: 1,
        mips: 1,
        slices: 1,
        cpu_read: false,
        mappable: false,
        shape: None,
        bind: 0,
        misc: 0,
        byte_width: 0,
        stride: 0,
        usage: 0,
        cpu: 0,
        backbuffer: false,
    };
    if let Some(t) = fastcast::of::<Texture2D, _>(res) {
        let d = &t.desc;
        i = ResInfo {
            id: t.id,
            chroma: t.chroma,
            dim: D3D11_RESOURCE_DIMENSION_TEXTURE2D,
            format: d.Format,
            samples: d.SampleDesc.Count.max(1),
            mips: d.MipLevels,
            slices: d.ArraySize,
            cpu_read: read(d.CPUAccessFlags),
            mappable: d.CPUAccessFlags != 0,
            shape: Some(Shape::tex2d(d)),
            bind: d.BindFlags,
            misc: d.MiscFlags,
            byte_width: 0,
            stride: 0,
            usage: d.Usage.0 as u32,
            cpu: d.CPUAccessFlags,
            backbuffer: t.backbuffer.load(Ordering::Relaxed),
        };
    } else if let Some(b) = fastcast::of::<Buffer, _>(res) {
        i.id = b.id;
        i.dim = D3D11_RESOURCE_DIMENSION_BUFFER;
        i.cpu_read = read(b.desc.CPUAccessFlags);
        i.mappable = b.desc.CPUAccessFlags != 0;
        i.bind = b.desc.BindFlags;
        i.misc = b.desc.MiscFlags;
        i.byte_width = b.desc.ByteWidth;
        i.stride = b.desc.StructureByteStride;
        i.usage = b.desc.Usage.0 as u32;
        i.cpu = b.desc.CPUAccessFlags;
    } else if let Some(t) = fastcast::of::<Texture1D, _>(res) {
        let d = &t.desc;
        i = ResInfo {
            id: t.id,
            dim: D3D11_RESOURCE_DIMENSION_TEXTURE1D,
            format: d.Format,
            mips: d.MipLevels,
            slices: d.ArraySize,
            cpu_read: read(d.CPUAccessFlags),
            mappable: d.CPUAccessFlags != 0,
            shape: Some(Shape::tex1d(d)),
            bind: d.BindFlags,
            misc: d.MiscFlags,
            usage: d.Usage.0 as u32,
            cpu: d.CPUAccessFlags,
            ..i
        };
    } else if let Some(t) = fastcast::of::<Texture3D, _>(res) {
        let d = &t.desc;
        i = ResInfo {
            id: t.id,
            dim: D3D11_RESOURCE_DIMENSION_TEXTURE3D,
            format: d.Format,
            mips: d.MipLevels,
            slices: d.Depth,
            cpu_read: read(d.CPUAccessFlags),
            mappable: d.CPUAccessFlags != 0,
            shape: Some(Shape::tex3d(d)),
            bind: d.BindFlags,
            misc: d.MiscFlags,
            usage: d.Usage.0 as u32,
            cpu: d.CPUAccessFlags,
            ..i
        };
    }
    i
}

fn view_desc(resource: u32, format: DXGI_FORMAT, dimension: i32) -> gc::ViewDesc {
    gc::ViewDesc {
        resource,
        format: format.0 as u32,
        dimension: dimension as u32,
        mip: 0,
        mip_levels: 1,
        first_slice: 0,
        slices: 1,
    }
}

/// (initial data given, given with a null pSysMem) of a creation's D3D11_SUBRESOURCE_DATA.
fn init_data(init: *const D3D11_SUBRESOURCE_DATA) -> (bool, bool) {
    // SAFETY: optional pointer per API.
    match unsafe { init.as_ref() } {
        None => (false, false),
        Some(i) => (!i.pSysMem.is_null(), i.pSysMem.is_null()),
    }
}

// ---- view descriptions <-> crate::viewdesc

use crate::viewdesc::{Dim as VDim, Kind as VKind, View as VView};

fn view_res(i: &ResInfo) -> crate::viewdesc::Res {
    crate::viewdesc::Res {
        dim: i.dim.0 as u32,
        format: i.format.0 as u32,
        mips: i.mips,
        size: i.slices,
        samples: i.samples,
        bind: i.bind,
        misc: i.misc,
        byte_width: i.byte_width,
        stride: i.stride,
        backbuffer: i.backbuffer,
    }
}

/// `v` with the fields of a dimension (mip, mips, first, count) set.
fn vview(format: DXGI_FORMAT, dim: VDim, f: [u32; 4]) -> VView {
    VView {
        format: format.0 as u32,
        dim,
        mip: f[0],
        mips: f[1],
        first: f[2],
        count: f[3],
        flags: 0,
    }
}

fn rtv_view(d: &D3D11_RENDER_TARGET_VIEW_DESC) -> Option<VView> {
    // SAFETY: the union member the dimension names.
    unsafe {
        let a = &d.Anonymous;
        Some(match d.ViewDimension {
            D3D11_RTV_DIMENSION_BUFFER => vview(
                d.Format,
                VDim::Buffer,
                [
                    0,
                    0,
                    a.Buffer.Anonymous1.FirstElement,
                    a.Buffer.Anonymous2.NumElements,
                ],
            ),
            D3D11_RTV_DIMENSION_TEXTURE1D => {
                vview(d.Format, VDim::Tex1D, [a.Texture1D.MipSlice, 0, 0, 0])
            }
            D3D11_RTV_DIMENSION_TEXTURE1DARRAY => {
                let t = a.Texture1DArray;
                vview(
                    d.Format,
                    VDim::Tex1DArray,
                    [t.MipSlice, 0, t.FirstArraySlice, t.ArraySize],
                )
            }
            D3D11_RTV_DIMENSION_TEXTURE2D => {
                vview(d.Format, VDim::Tex2D, [a.Texture2D.MipSlice, 0, 0, 0])
            }
            D3D11_RTV_DIMENSION_TEXTURE2DARRAY => {
                let t = a.Texture2DArray;
                vview(
                    d.Format,
                    VDim::Tex2DArray,
                    [t.MipSlice, 0, t.FirstArraySlice, t.ArraySize],
                )
            }
            D3D11_RTV_DIMENSION_TEXTURE2DMS => vview(d.Format, VDim::Tex2DMS, [0; 4]),
            D3D11_RTV_DIMENSION_TEXTURE2DMSARRAY => {
                let t = a.Texture2DMSArray;
                vview(
                    d.Format,
                    VDim::Tex2DMSArray,
                    [0, 0, t.FirstArraySlice, t.ArraySize],
                )
            }
            D3D11_RTV_DIMENSION_TEXTURE3D => {
                let t = a.Texture3D;
                vview(
                    d.Format,
                    VDim::Tex3D,
                    [t.MipSlice, 0, t.FirstWSlice, t.WSize],
                )
            }
            _ => return None,
        })
    }
}

fn rtv_desc(v: &VView) -> D3D11_RENDER_TARGET_VIEW_DESC {
    let mut d = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: DXGI_FORMAT(v.format as i32),
        ..Default::default()
    };
    let a = &mut d.Anonymous;
    d.ViewDimension = match v.dim {
        VDim::Buffer | VDim::BufferEx => {
            a.Buffer = D3D11_BUFFER_RTV {
                Anonymous1: D3D11_BUFFER_RTV_0 {
                    FirstElement: v.first,
                },
                Anonymous2: D3D11_BUFFER_RTV_1 {
                    NumElements: v.count,
                },
            };
            D3D11_RTV_DIMENSION_BUFFER
        }
        VDim::Tex1D => {
            a.Texture1D = D3D11_TEX1D_RTV { MipSlice: v.mip };
            D3D11_RTV_DIMENSION_TEXTURE1D
        }
        VDim::Tex1DArray => {
            a.Texture1DArray = D3D11_TEX1D_ARRAY_RTV {
                MipSlice: v.mip,
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D11_RTV_DIMENSION_TEXTURE1DARRAY
        }
        VDim::Tex2D | VDim::Cube => {
            a.Texture2D = D3D11_TEX2D_RTV { MipSlice: v.mip };
            D3D11_RTV_DIMENSION_TEXTURE2D
        }
        VDim::Tex2DArray | VDim::CubeArray => {
            a.Texture2DArray = D3D11_TEX2D_ARRAY_RTV {
                MipSlice: v.mip,
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D11_RTV_DIMENSION_TEXTURE2DARRAY
        }
        VDim::Tex2DMS => D3D11_RTV_DIMENSION_TEXTURE2DMS,
        VDim::Tex2DMSArray => {
            a.Texture2DMSArray = D3D11_TEX2DMS_ARRAY_RTV {
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D11_RTV_DIMENSION_TEXTURE2DMSARRAY
        }
        VDim::Tex3D => {
            a.Texture3D = D3D11_TEX3D_RTV {
                MipSlice: v.mip,
                FirstWSlice: v.first,
                WSize: v.count,
            };
            D3D11_RTV_DIMENSION_TEXTURE3D
        }
    };
    d
}

fn dsv_view(d: &D3D11_DEPTH_STENCIL_VIEW_DESC) -> Option<VView> {
    // SAFETY: the union member the dimension names.
    let mut v = unsafe {
        let a = &d.Anonymous;
        match d.ViewDimension {
            D3D11_DSV_DIMENSION_TEXTURE1D => {
                vview(d.Format, VDim::Tex1D, [a.Texture1D.MipSlice, 0, 0, 0])
            }
            D3D11_DSV_DIMENSION_TEXTURE1DARRAY => {
                let t = a.Texture1DArray;
                vview(
                    d.Format,
                    VDim::Tex1DArray,
                    [t.MipSlice, 0, t.FirstArraySlice, t.ArraySize],
                )
            }
            D3D11_DSV_DIMENSION_TEXTURE2D => {
                vview(d.Format, VDim::Tex2D, [a.Texture2D.MipSlice, 0, 0, 0])
            }
            D3D11_DSV_DIMENSION_TEXTURE2DARRAY => {
                let t = a.Texture2DArray;
                vview(
                    d.Format,
                    VDim::Tex2DArray,
                    [t.MipSlice, 0, t.FirstArraySlice, t.ArraySize],
                )
            }
            D3D11_DSV_DIMENSION_TEXTURE2DMS => vview(d.Format, VDim::Tex2DMS, [0; 4]),
            D3D11_DSV_DIMENSION_TEXTURE2DMSARRAY => {
                let t = a.Texture2DMSArray;
                vview(
                    d.Format,
                    VDim::Tex2DMSArray,
                    [0, 0, t.FirstArraySlice, t.ArraySize],
                )
            }
            _ => return None,
        }
    };
    v.flags = d.Flags;
    Some(v)
}

fn dsv_desc(v: &VView) -> D3D11_DEPTH_STENCIL_VIEW_DESC {
    let mut d = D3D11_DEPTH_STENCIL_VIEW_DESC {
        Format: DXGI_FORMAT(v.format as i32),
        Flags: v.flags,
        ..Default::default()
    };
    let a = &mut d.Anonymous;
    d.ViewDimension = match v.dim {
        VDim::Tex1D => {
            a.Texture1D = D3D11_TEX1D_DSV { MipSlice: v.mip };
            D3D11_DSV_DIMENSION_TEXTURE1D
        }
        VDim::Tex1DArray => {
            a.Texture1DArray = D3D11_TEX1D_ARRAY_DSV {
                MipSlice: v.mip,
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D11_DSV_DIMENSION_TEXTURE1DARRAY
        }
        VDim::Tex2DArray => {
            a.Texture2DArray = D3D11_TEX2D_ARRAY_DSV {
                MipSlice: v.mip,
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D11_DSV_DIMENSION_TEXTURE2DARRAY
        }
        VDim::Tex2DMS => D3D11_DSV_DIMENSION_TEXTURE2DMS,
        VDim::Tex2DMSArray => {
            a.Texture2DMSArray = D3D11_TEX2DMS_ARRAY_DSV {
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D11_DSV_DIMENSION_TEXTURE2DMSARRAY
        }
        _ => {
            a.Texture2D = D3D11_TEX2D_DSV { MipSlice: v.mip };
            D3D11_DSV_DIMENSION_TEXTURE2D
        }
    };
    d
}

fn srv_view(d: &D3D11_SHADER_RESOURCE_VIEW_DESC) -> Option<VView> {
    // SAFETY: the union member the dimension names.
    unsafe {
        let a = &d.Anonymous;
        Some(match d.ViewDimension {
            D3D_SRV_DIMENSION_BUFFER => vview(
                d.Format,
                VDim::Buffer,
                [
                    0,
                    0,
                    a.Buffer.Anonymous1.FirstElement,
                    a.Buffer.Anonymous2.NumElements,
                ],
            ),
            D3D_SRV_DIMENSION_BUFFEREX => {
                let b = a.BufferEx;
                let mut v = vview(
                    d.Format,
                    VDim::BufferEx,
                    [0, 0, b.FirstElement, b.NumElements],
                );
                v.flags = b.Flags;
                v
            }
            D3D_SRV_DIMENSION_TEXTURE1D => {
                let t = a.Texture1D;
                vview(
                    d.Format,
                    VDim::Tex1D,
                    [t.MostDetailedMip, t.MipLevels, 0, 0],
                )
            }
            D3D_SRV_DIMENSION_TEXTURE1DARRAY => {
                let t = a.Texture1DArray;
                vview(
                    d.Format,
                    VDim::Tex1DArray,
                    [
                        t.MostDetailedMip,
                        t.MipLevels,
                        t.FirstArraySlice,
                        t.ArraySize,
                    ],
                )
            }
            D3D_SRV_DIMENSION_TEXTURE2D => {
                let t = a.Texture2D;
                vview(
                    d.Format,
                    VDim::Tex2D,
                    [t.MostDetailedMip, t.MipLevels, 0, 0],
                )
            }
            D3D_SRV_DIMENSION_TEXTURE2DARRAY => {
                let t = a.Texture2DArray;
                vview(
                    d.Format,
                    VDim::Tex2DArray,
                    [
                        t.MostDetailedMip,
                        t.MipLevels,
                        t.FirstArraySlice,
                        t.ArraySize,
                    ],
                )
            }
            D3D_SRV_DIMENSION_TEXTURE2DMS => vview(d.Format, VDim::Tex2DMS, [0; 4]),
            D3D_SRV_DIMENSION_TEXTURE2DMSARRAY => {
                let t = a.Texture2DMSArray;
                vview(
                    d.Format,
                    VDim::Tex2DMSArray,
                    [0, 0, t.FirstArraySlice, t.ArraySize],
                )
            }
            D3D_SRV_DIMENSION_TEXTURE3D => {
                let t = a.Texture3D;
                vview(
                    d.Format,
                    VDim::Tex3D,
                    [t.MostDetailedMip, t.MipLevels, 0, 0],
                )
            }
            D3D_SRV_DIMENSION_TEXTURECUBE => {
                let t = a.TextureCube;
                vview(d.Format, VDim::Cube, [t.MostDetailedMip, t.MipLevels, 0, 0])
            }
            D3D_SRV_DIMENSION_TEXTURECUBEARRAY => {
                let t = a.TextureCubeArray;
                vview(
                    d.Format,
                    VDim::CubeArray,
                    [
                        t.MostDetailedMip,
                        t.MipLevels,
                        t.First2DArrayFace,
                        t.NumCubes,
                    ],
                )
            }
            _ => return None,
        })
    }
}

fn srv_desc(v: &VView) -> D3D11_SHADER_RESOURCE_VIEW_DESC {
    let mut d = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT(v.format as i32),
        ..Default::default()
    };
    let a = &mut d.Anonymous;
    d.ViewDimension = match v.dim {
        VDim::Buffer => {
            a.Buffer = D3D11_BUFFER_SRV {
                Anonymous1: D3D11_BUFFER_SRV_0 {
                    FirstElement: v.first,
                },
                Anonymous2: D3D11_BUFFER_SRV_1 {
                    NumElements: v.count,
                },
            };
            D3D_SRV_DIMENSION_BUFFER
        }
        VDim::BufferEx => {
            a.BufferEx = D3D11_BUFFEREX_SRV {
                FirstElement: v.first,
                NumElements: v.count,
                Flags: v.flags,
            };
            D3D_SRV_DIMENSION_BUFFEREX
        }
        VDim::Tex1D => {
            a.Texture1D = D3D11_TEX1D_SRV {
                MostDetailedMip: v.mip,
                MipLevels: v.mips,
            };
            D3D_SRV_DIMENSION_TEXTURE1D
        }
        VDim::Tex1DArray => {
            a.Texture1DArray = D3D11_TEX1D_ARRAY_SRV {
                MostDetailedMip: v.mip,
                MipLevels: v.mips,
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D_SRV_DIMENSION_TEXTURE1DARRAY
        }
        VDim::Tex2D => {
            a.Texture2D = D3D11_TEX2D_SRV {
                MostDetailedMip: v.mip,
                MipLevels: v.mips,
            };
            D3D_SRV_DIMENSION_TEXTURE2D
        }
        VDim::Tex2DArray => {
            a.Texture2DArray = D3D11_TEX2D_ARRAY_SRV {
                MostDetailedMip: v.mip,
                MipLevels: v.mips,
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D_SRV_DIMENSION_TEXTURE2DARRAY
        }
        VDim::Tex2DMS => D3D_SRV_DIMENSION_TEXTURE2DMS,
        VDim::Tex2DMSArray => {
            a.Texture2DMSArray = D3D11_TEX2DMS_ARRAY_SRV {
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D_SRV_DIMENSION_TEXTURE2DMSARRAY
        }
        VDim::Tex3D => {
            a.Texture3D = D3D11_TEX3D_SRV {
                MostDetailedMip: v.mip,
                MipLevels: v.mips,
            };
            D3D_SRV_DIMENSION_TEXTURE3D
        }
        VDim::Cube => {
            a.TextureCube = D3D11_TEXCUBE_SRV {
                MostDetailedMip: v.mip,
                MipLevels: v.mips,
            };
            D3D_SRV_DIMENSION_TEXTURECUBE
        }
        VDim::CubeArray => {
            a.TextureCubeArray = D3D11_TEXCUBE_ARRAY_SRV {
                MostDetailedMip: v.mip,
                MipLevels: v.mips,
                First2DArrayFace: v.first,
                NumCubes: v.count,
            };
            D3D_SRV_DIMENSION_TEXTURECUBEARRAY
        }
    };
    d
}

fn uav_view(d: &D3D11_UNORDERED_ACCESS_VIEW_DESC) -> Option<VView> {
    // SAFETY: the union member the dimension names.
    unsafe {
        let a = &d.Anonymous;
        Some(match d.ViewDimension {
            D3D11_UAV_DIMENSION_BUFFER => {
                let b = a.Buffer;
                let mut v = vview(
                    d.Format,
                    VDim::Buffer,
                    [0, 0, b.FirstElement, b.NumElements],
                );
                v.flags = b.Flags;
                v
            }
            D3D11_UAV_DIMENSION_TEXTURE1D => {
                vview(d.Format, VDim::Tex1D, [a.Texture1D.MipSlice, 0, 0, 0])
            }
            D3D11_UAV_DIMENSION_TEXTURE1DARRAY => {
                let t = a.Texture1DArray;
                vview(
                    d.Format,
                    VDim::Tex1DArray,
                    [t.MipSlice, 0, t.FirstArraySlice, t.ArraySize],
                )
            }
            D3D11_UAV_DIMENSION_TEXTURE2D => {
                vview(d.Format, VDim::Tex2D, [a.Texture2D.MipSlice, 0, 0, 0])
            }
            D3D11_UAV_DIMENSION_TEXTURE2DARRAY => {
                let t = a.Texture2DArray;
                vview(
                    d.Format,
                    VDim::Tex2DArray,
                    [t.MipSlice, 0, t.FirstArraySlice, t.ArraySize],
                )
            }
            D3D11_UAV_DIMENSION_TEXTURE3D => {
                let t = a.Texture3D;
                vview(
                    d.Format,
                    VDim::Tex3D,
                    [t.MipSlice, 0, t.FirstWSlice, t.WSize],
                )
            }
            _ => return None,
        })
    }
}

fn uav_desc(v: &VView) -> D3D11_UNORDERED_ACCESS_VIEW_DESC {
    let mut d = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT(v.format as i32),
        ..Default::default()
    };
    let a = &mut d.Anonymous;
    d.ViewDimension = match v.dim {
        VDim::Tex1D => {
            a.Texture1D = D3D11_TEX1D_UAV { MipSlice: v.mip };
            D3D11_UAV_DIMENSION_TEXTURE1D
        }
        VDim::Tex1DArray => {
            a.Texture1DArray = D3D11_TEX1D_ARRAY_UAV {
                MipSlice: v.mip,
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D11_UAV_DIMENSION_TEXTURE1DARRAY
        }
        VDim::Tex2D => {
            a.Texture2D = D3D11_TEX2D_UAV { MipSlice: v.mip };
            D3D11_UAV_DIMENSION_TEXTURE2D
        }
        VDim::Tex2DArray => {
            a.Texture2DArray = D3D11_TEX2D_ARRAY_UAV {
                MipSlice: v.mip,
                FirstArraySlice: v.first,
                ArraySize: v.count,
            };
            D3D11_UAV_DIMENSION_TEXTURE2DARRAY
        }
        VDim::Tex3D => {
            a.Texture3D = D3D11_TEX3D_UAV {
                MipSlice: v.mip,
                FirstWSlice: v.first,
                WSize: v.count,
            };
            D3D11_UAV_DIMENSION_TEXTURE3D
        }
        _ => {
            a.Buffer = D3D11_BUFFER_UAV {
                FirstElement: v.first,
                NumElements: v.count,
                Flags: v.flags,
            };
            D3D11_UAV_DIMENSION_BUFFER
        }
    };
    d
}

/// Resolves a view description against its resource (crate::viewdesc); on failure the
/// out pointer is cleared and E_INVALIDARG returned.
fn resolve_view<T: Interface>(
    kind: VKind,
    res: Ref<ID3D11Resource>,
    given: Option<Option<VView>>,
    out: &OutRef<T>,
    held: bool,
) -> Result<(ResKeep, ResInfo, VView)> {
    let fail = |out: &OutRef<T>| {
        if !out.is_null() {
            // SAFETY: a bitwise copy of the app's non-null out pointer (OutRef is a plain
            // pointer, no drop), used once to clear the slot, as D3D11 does on failure.
            let _ = unsafe { std::ptr::read(out) }.write(None);
        }
        Err(Error::from(E_INVALIDARG))
    };
    let Some(resource) = res.as_ref().cloned() else {
        return fail(out);
    };
    let info = resource_info(&resource);
    let given = match given {
        None => None,
        Some(None) => return fail(out), // a dimension this kind does not have
        Some(Some(v)) => Some(v),
    };
    let Some(keep) = ResKeep::of(&resource, held) else {
        return fail(out);
    };
    match crate::viewdesc::resolve(kind, &view_res(&info), given) {
        // a view of a planar texture is a view of its plane's texture (crate::planar)
        Some(v) if info.chroma != 0 => match planar_tex::view_target(&info, v.format) {
            Some((id, format, shape)) => {
                let info = ResInfo {
                    id,
                    chroma: 0,
                    format,
                    shape: Some(shape),
                    ..info
                };
                Ok((keep, info, v))
            }
            None => fail(out),
        },
        Some(v) => Ok((keep, info, v)),
        None => fail(out),
    }
}

/// A render target or unordered access view of an A8_UNORM texture stored as R8
/// (`crate::format::a8_as_r8`): its wire format becomes R8_UNORM (buffer views, dimension 1 or
/// BUFFEREX 11, keep A8; shader resource views stay A8, `create_shader_resource_view`).
fn a8_view(format: &mut u32, dimension: u32) {
    if matches!(dimension, 1 | 11) || !a8_stored_as_r8(DXGI_FORMAT(*format as i32)) {
        return;
    }
    *format = crate::format::R8_UNORM;
}

/// Whether views of `f` write an R8 texture that holds A8_UNORM (`crate::format::a8_as_r8`).
fn a8_stored_as_r8(f: DXGI_FORMAT) -> bool {
    f.0 as u32 == crate::format::A8_UNORM && crate::format::a8_as_r8()
}

/// A UAV clear's view id, and whether it clears A8_UNORM stored as R8 (the alpha value then).
fn uav_clear_target(v: Option<&ID3D11UnorderedAccessView>) -> (u32, bool) {
    let uav = v.and_then(|v| v.cast_object_ref::<Uav>().ok());
    (
        uav.map_or(0, |u| u.id),
        uav.is_some_and(|u| {
            u.desc.ViewDimension != D3D11_UAV_DIMENSION_BUFFER && a8_stored_as_r8(u.desc.Format)
        }),
    )
}

fn rtv_wire(d: &D3D11_RENDER_TARGET_VIEW_DESC, resource: u32) -> gc::ViewDesc {
    let mut v = view_desc(resource, d.Format, d.ViewDimension.0);
    // SAFETY: the union member read is the one ViewDimension selects (all plain u32s).
    unsafe {
        match d.ViewDimension {
            D3D11_RTV_DIMENSION_TEXTURE2D => v.mip = d.Anonymous.Texture2D.MipSlice,
            D3D11_RTV_DIMENSION_TEXTURE2DARRAY => {
                let a = d.Anonymous.Texture2DArray;
                (v.mip, v.first_slice, v.slices) = (a.MipSlice, a.FirstArraySlice, a.ArraySize);
            }
            D3D11_RTV_DIMENSION_TEXTURE2DMSARRAY => {
                let a = d.Anonymous.Texture2DMSArray;
                (v.first_slice, v.slices) = (a.FirstArraySlice, a.ArraySize);
            }
            D3D11_RTV_DIMENSION_TEXTURE1D => v.mip = d.Anonymous.Texture1D.MipSlice,
            D3D11_RTV_DIMENSION_TEXTURE1DARRAY => {
                let a = d.Anonymous.Texture1DArray;
                (v.mip, v.first_slice, v.slices) = (a.MipSlice, a.FirstArraySlice, a.ArraySize);
            }
            D3D11_RTV_DIMENSION_TEXTURE3D => {
                let a = d.Anonymous.Texture3D;
                (v.mip, v.first_slice, v.slices) = (a.MipSlice, a.FirstWSlice, a.WSize);
            }
            _ => {}
        }
    }
    v
}

fn dsv_wire(d: &D3D11_DEPTH_STENCIL_VIEW_DESC, resource: u32) -> gc::ViewDesc {
    let mut v = view_desc(resource, d.Format, d.ViewDimension.0);
    // SAFETY: as rtv_wire.
    unsafe {
        match d.ViewDimension {
            D3D11_DSV_DIMENSION_TEXTURE2D => v.mip = d.Anonymous.Texture2D.MipSlice,
            D3D11_DSV_DIMENSION_TEXTURE2DARRAY => {
                let a = d.Anonymous.Texture2DArray;
                (v.mip, v.first_slice, v.slices) = (a.MipSlice, a.FirstArraySlice, a.ArraySize);
            }
            D3D11_DSV_DIMENSION_TEXTURE2DMSARRAY => {
                let a = d.Anonymous.Texture2DMSArray;
                (v.first_slice, v.slices) = (a.FirstArraySlice, a.ArraySize);
            }
            D3D11_DSV_DIMENSION_TEXTURE1D => v.mip = d.Anonymous.Texture1D.MipSlice,
            D3D11_DSV_DIMENSION_TEXTURE1DARRAY => {
                let a = d.Anonymous.Texture1DArray;
                (v.mip, v.first_slice, v.slices) = (a.MipSlice, a.FirstArraySlice, a.ArraySize);
            }
            _ => {}
        }
    }
    v
}

/// SRV: `mip`/`mip_levels` = MostDetailedMip/MipLevels for textures, FirstElement/
/// NumElements for buffers.
fn srv_wire(d: &D3D11_SHADER_RESOURCE_VIEW_DESC, resource: u32) -> gc::ViewDesc {
    let mut v = view_desc(resource, d.Format, d.ViewDimension.0);
    // SAFETY: as rtv_wire.
    unsafe {
        match d.ViewDimension {
            D3D_SRV_DIMENSION_BUFFER => {
                let b = d.Anonymous.Buffer;
                (v.mip, v.mip_levels) = (b.Anonymous1.FirstElement, b.Anonymous2.NumElements);
            }
            D3D_SRV_DIMENSION_BUFFEREX => {
                let b = d.Anonymous.BufferEx;
                (v.mip, v.mip_levels) = (b.FirstElement, b.NumElements);
            }
            D3D_SRV_DIMENSION_TEXTURE2D => {
                let t = d.Anonymous.Texture2D;
                (v.mip, v.mip_levels) = (t.MostDetailedMip, t.MipLevels);
            }
            D3D_SRV_DIMENSION_TEXTURE2DARRAY => {
                let t = d.Anonymous.Texture2DArray;
                (v.mip, v.mip_levels) = (t.MostDetailedMip, t.MipLevels);
                (v.first_slice, v.slices) = (t.FirstArraySlice, t.ArraySize);
            }
            D3D_SRV_DIMENSION_TEXTURECUBE => {
                let t = d.Anonymous.TextureCube;
                (v.mip, v.mip_levels, v.slices) = (t.MostDetailedMip, t.MipLevels, 6);
            }
            D3D_SRV_DIMENSION_TEXTURE2DMSARRAY => {
                let t = d.Anonymous.Texture2DMSArray;
                (v.first_slice, v.slices) = (t.FirstArraySlice, t.ArraySize);
            }
            D3D_SRV_DIMENSION_TEXTURE1D => {
                let t = d.Anonymous.Texture1D;
                (v.mip, v.mip_levels) = (t.MostDetailedMip, t.MipLevels);
            }
            D3D_SRV_DIMENSION_TEXTURE1DARRAY => {
                let t = d.Anonymous.Texture1DArray;
                (v.mip, v.mip_levels) = (t.MostDetailedMip, t.MipLevels);
                (v.first_slice, v.slices) = (t.FirstArraySlice, t.ArraySize);
            }
            D3D_SRV_DIMENSION_TEXTURE3D => {
                let t = d.Anonymous.Texture3D;
                (v.mip, v.mip_levels) = (t.MostDetailedMip, t.MipLevels);
            }
            D3D_SRV_DIMENSION_TEXTURECUBEARRAY => {
                let t = d.Anonymous.TextureCubeArray;
                (v.mip, v.mip_levels) = (t.MostDetailedMip, t.MipLevels);
                (v.first_slice, v.slices) = (t.First2DArrayFace, t.NumCubes.saturating_mul(6));
            }
            _ => {}
        }
    }
    v
}

/// Whether CopySubresourceRegion's box `b` is a nonempty box inside subresource `sub` of
/// the source (block-compressed sources: up to the block-aligned extent, as D3D allows
/// for mips smaller than a block).
fn box_in_source(si: &ResInfo, sub: u32, b: &D3D11_BOX) -> bool {
    if b.left >= b.right || b.top >= b.bottom || b.front >= b.back {
        return false;
    }
    if si.dim == D3D11_RESOURCE_DIMENSION_BUFFER {
        return b.right <= si.byte_width && b.bottom == 1 && b.back == 1;
    }
    let Some(shape) = si.shape else {
        return true; // not ours to judge: the executor checks it
    };
    if sub >= shape.subresources() {
        return false;
    }
    let g = shape.sub(sub);
    let block = g.block.max(1);
    let up = |v: u32| v.div_ceil(block) * block;
    b.right <= up(g.extent.right) && b.bottom <= up(g.extent.bottom) && b.back <= g.extent.back
}

/// The part of a resource a view covers, for D3D11's read/write hazards: a resource
/// bound for output (a render target, a writable depth or stencil plane) is not bound
/// for reading at the same time (the runtime binds a null SRV instead, and binding the
/// output unbinds such SRVs; d3d11 test_sample_attached_rtv).
#[derive(Clone, Copy, Debug)]
struct Sub {
    res: usize,
    mips: (u32, u32),
    slices: (u32, u32),
    /// 1: colour or depth, 2: stencil.
    planes: u8,
}

impl Sub {
    /// `v`: the view's wire description; `whole_slices`: a buffer or 3D view (its range
    /// is not array slices: taken whole); `whole_mips`: a buffer view.
    fn of(res: usize, v: &gc::ViewDesc, levels: u32, whole: (bool, bool), planes: u8) -> Sub {
        let (whole_mips, whole_slices) = whole;
        let span = |a: u32, n: u32| (a, a.saturating_add(n));
        Sub {
            res,
            mips: if whole_mips {
                (0, u32::MAX)
            } else {
                span(v.mip, levels)
            },
            slices: if whole_slices {
                (0, u32::MAX)
            } else {
                span(v.first_slice, v.slices.max(1))
            },
            planes,
        }
    }

    fn overlaps(&self, o: &Sub) -> bool {
        self.res == o.res
            && self.planes & o.planes != 0
            && self.mips.0 < o.mips.1
            && o.mips.0 < self.mips.1
            && self.slices.0 < o.slices.1
            && o.slices.0 < self.slices.1
    }
}

impl Srv {
    fn sub(&self) -> Sub {
        let v = srv_wire(&self.desc, 0);
        let d = self.desc.ViewDimension;
        let buffer = d == D3D_SRV_DIMENSION_BUFFER || d == D3D_SRV_DIMENSION_BUFFEREX;
        // MipLevels -1 (u32::MAX): to the last level
        let levels = v.mip_levels;
        // the stencil plane of a depth-stencil resource
        let stencil = matches!(
            self.desc.Format,
            DXGI_FORMAT_X24_TYPELESS_G8_UINT | DXGI_FORMAT_X32_TYPELESS_G8X24_UINT
        );
        Sub::of(
            self.resource.key(),
            &v,
            levels,
            (buffer, buffer || d == D3D_SRV_DIMENSION_TEXTURE3D),
            if stencil { 2 } else { 1 },
        )
    }
}

impl Rtv {
    fn sub(&self) -> Sub {
        let v = rtv_wire(&self.desc, 0);
        let d = self.desc.ViewDimension;
        let buffer = d == D3D11_RTV_DIMENSION_BUFFER;
        Sub::of(
            self.resource.key(),
            &v,
            1,
            (buffer, buffer || d == D3D11_RTV_DIMENSION_TEXTURE3D),
            1,
        )
    }
}

impl Dsv {
    /// The planes it writes (none when both are read-only).
    fn sub(&self) -> Sub {
        let v = dsv_wire(&self.desc, 0);
        let mut planes = 0;
        if self.desc.Flags & D3D11_DSV_READ_ONLY_DEPTH.0 as u32 == 0 {
            planes |= 1;
        }
        if self.desc.Flags & D3D11_DSV_READ_ONLY_STENCIL.0 as u32 == 0 {
            planes |= 2;
        }
        Sub::of(self.resource.key(), &v, 1, (false, false), planes)
    }
}

/// The render targets and depth-stencil view `ctx` has bound, unbound, when one of `srvs`
/// reads what they write; None when none does (or `ctx` is not one of ours).
///
/// For the D3D12 replay (`d3d12::list`): D3D12 has no read/write binding hazards (the app's
/// barriers order the work) and keeps its render targets across dispatches, so a compute
/// shader may read what the last render pass wrote while that pass's targets are still
/// bound. D3D11's rule would bind those views as null (`set_shader_resources`; UE5's TSR
/// reads the scene colour that way). The caller binds the targets again before its next draw.
pub(crate) fn park_outputs_read_by(
    ctx: &ID3D11DeviceContext1,
    srvs: &[Option<ID3D11ShaderResourceView>],
) -> Option<(
    Vec<Option<ID3D11RenderTargetView>>,
    Option<ID3D11DepthStencilView>,
)> {
    let c = ctx.cast_object_ref::<Context>().ok()?;
    let hit = c.outputs.lock().is_ok_and(|outputs| {
        !outputs.is_empty()
            && srvs
                .iter()
                .flatten()
                .filter_map(fastcast::of::<Srv, _>)
                .any(|s| {
                    let sub = s.sub();
                    outputs.iter().any(|o| o.overlaps(&sub))
                })
    });
    if !hit {
        return None;
    }
    let rtvs = c.rtvs.lock().ok()?.clone();
    let mut dsv = None;
    // SAFETY: COM calls on our own context with a valid out pointer.
    unsafe {
        ctx.OMGetRenderTargets(None, Some(&mut dsv));
        ctx.OMSetRenderTargets(None, None);
    }
    Some((rtvs, dsv))
}

/// UAV: buffers carry FirstElement/NumElements/Flags in first/count/flags, textures
/// MipSlice in `mip` and their array (or W) range in first/count.
fn uav_wire(d: &D3D11_UNORDERED_ACCESS_VIEW_DESC, resource: u32) -> gc::UavDesc {
    let mut v = gc::UavDesc {
        resource,
        format: d.Format.0 as u32,
        dimension: d.ViewDimension.0 as u32,
        count: 1,
        ..Default::default()
    };
    // SAFETY: the union member read is the one ViewDimension selects (all plain u32s).
    unsafe {
        match d.ViewDimension {
            D3D11_UAV_DIMENSION_BUFFER => {
                let b = d.Anonymous.Buffer;
                (v.first, v.count, v.flags) = (b.FirstElement, b.NumElements, b.Flags);
            }
            D3D11_UAV_DIMENSION_TEXTURE1D => v.mip = d.Anonymous.Texture1D.MipSlice,
            D3D11_UAV_DIMENSION_TEXTURE1DARRAY => {
                let a = d.Anonymous.Texture1DArray;
                (v.mip, v.first, v.count) = (a.MipSlice, a.FirstArraySlice, a.ArraySize);
            }
            D3D11_UAV_DIMENSION_TEXTURE2D => v.mip = d.Anonymous.Texture2D.MipSlice,
            D3D11_UAV_DIMENSION_TEXTURE2DARRAY => {
                let a = d.Anonymous.Texture2DArray;
                (v.mip, v.first, v.count) = (a.MipSlice, a.FirstArraySlice, a.ArraySize);
            }
            D3D11_UAV_DIMENSION_TEXTURE3D => {
                let a = d.Anonymous.Texture3D;
                (v.mip, v.first, v.count) = (a.MipSlice, a.FirstWSlice, a.WSize);
            }
            _ => {}
        }
    }
    v
}

fn wire_blend(d: &D3D11_BLEND_DESC) -> gc::BlendDesc {
    let mut b = gc::BlendDesc {
        alpha_to_coverage: d.AlphaToCoverageEnable.as_bool(),
        independent_blend: d.IndependentBlendEnable.as_bool(),
        targets: Default::default(),
    };
    for (t, s) in b.targets.iter_mut().zip(&d.RenderTarget) {
        *t = gc::RtBlend {
            enable: s.BlendEnable.as_bool(),
            src: s.SrcBlend.0 as u8,
            dst: s.DestBlend.0 as u8,
            op: s.BlendOp.0 as u8,
            src_alpha: s.SrcBlendAlpha.0 as u8,
            dst_alpha: s.DestBlendAlpha.0 as u8,
            op_alpha: s.BlendOpAlpha.0 as u8,
            write_mask: s.RenderTargetWriteMask,
        };
    }
    b
}

fn wire_rasterizer(d: &D3D11_RASTERIZER_DESC) -> gc::RasterizerDesc {
    gc::RasterizerDesc {
        fill: d.FillMode.0 as u32,
        cull: d.CullMode.0 as u32,
        front_ccw: d.FrontCounterClockwise.as_bool(),
        depth_bias: d.DepthBias,
        depth_bias_clamp: d.DepthBiasClamp,
        slope_scaled_depth_bias: d.SlopeScaledDepthBias,
        depth_clip: d.DepthClipEnable.as_bool(),
        scissor: d.ScissorEnable.as_bool(),
        multisample: d.MultisampleEnable.as_bool(),
        antialiased_line: d.AntialiasedLineEnable.as_bool(),
    }
}

fn wire_depth_stencil(d: &D3D11_DEPTH_STENCIL_DESC) -> gc::DepthStencilDesc {
    let face = |f: &D3D11_DEPTH_STENCILOP_DESC| gc::StencilFace {
        fail: f.StencilFailOp.0 as u8,
        depth_fail: f.StencilDepthFailOp.0 as u8,
        pass: f.StencilPassOp.0 as u8,
        func: f.StencilFunc.0 as u8,
    };
    gc::DepthStencilDesc {
        depth_enable: d.DepthEnable.as_bool(),
        depth_write: d.DepthWriteMask == D3D11_DEPTH_WRITE_MASK_ALL,
        depth_func: d.DepthFunc.0 as u8,
        stencil_enable: d.StencilEnable.as_bool(),
        stencil_read_mask: d.StencilReadMask,
        stencil_write_mask: d.StencilWriteMask,
        front: face(&d.FrontFace),
        back: face(&d.BackFace),
    }
}

fn wire_sampler(d: &D3D11_SAMPLER_DESC) -> gc::SamplerDesc {
    gc::SamplerDesc {
        filter: d.Filter.0 as u32,
        address: [
            d.AddressU.0 as u32,
            d.AddressV.0 as u32,
            d.AddressW.0 as u32,
        ],
        mip_lod_bias: d.MipLODBias,
        max_anisotropy: d.MaxAnisotropy,
        comparison: d.ComparisonFunc.0 as u32,
        border: d.BorderColor,
        min_lod: d.MinLOD,
        max_lod: d.MaxLOD,
    }
}

impl Device {
    /// The executor removed the device: it latched a GPU watchdog kill
    /// (`VMMATE_GPU_REMOVE_LATCH`) and runs no more draws or dispatches.
    pub(crate) fn removed(&self) -> bool {
        self.progress
            .as_ref()
            .is_some_and(vmmate_gpucmd::ProgressCell::gpu_removed)
    }
}

impl Device_Impl {
    fn me(&self) -> ID3D11Device {
        self.to_interface::<ID3D11Device5>().into()
    }
    /// Its views keep their resource object with a hidden reference
    /// (`VMMATE_D3D11_VIEW_REFS`, on by default), except a D3D12 device's own views
    /// (`d3d12/objects.rs` make_srv/make_uav): the app never sees those, and the D3D12
    /// resource keeps the object.
    fn views_hold_resources(&self) -> bool {
        refs::view_refs_on() && !self.d3d12.load(Ordering::Relaxed)
    }
    fn get_parent(&self, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
        parent(&self.adapter, riid, pp)
    }
    fn get_adapter(&self) -> Result<IDXGIAdapter> {
        self.adapter.cast()
    }
    fn set_gpu_thread_priority(&self, _p: i32) -> Result<()> {
        Ok(())
    }
    fn get_gpu_thread_priority(&self) -> Result<i32> {
        Ok(0)
    }
    fn set_maximum_frame_latency(&self, n: u32) -> Result<()> {
        if n > vblank::MAX_FRAME_LATENCY {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        self.max_latency.store(n, Ordering::Relaxed);
        Ok(())
    }
    fn get_maximum_frame_latency(&self) -> Result<u32> {
        Ok(self.frame_latency())
    }
    /// IDXGIDevice2: offered resources keep their contents here (memory is not reclaimed
    /// under pressure), so offering is a no-op and nothing is ever discarded.
    fn offer_resources(
        &self,
        _n: u32,
        _res: *const Option<IDXGIResource>,
        _priority: DXGI_OFFER_RESOURCE_PRIORITY,
    ) -> Result<()> {
        Ok(())
    }
    fn reclaim_resources(
        &self,
        n: u32,
        _res: *const Option<IDXGIResource>,
        discarded: *mut BOOL,
    ) -> Result<()> {
        if !discarded.is_null() {
            // SAFETY: the app passes `n` BOOLs when the pointer is not null.
            unsafe { std::ptr::write_bytes(discarded, 0, n as usize) };
        }
        Ok(())
    }
    /// IDXGIDevice4::OfferResources1: like OfferResources, nothing is given back to the system,
    /// so ReclaimResources1 always finds the contents intact. Paint.NET wraps every DXGI device
    /// as IDXGIDevice4 and refuses one without it.
    fn offer_resources1(
        &self,
        n: u32,
        res: *const Option<IDXGIResource>,
        priority: DXGI_OFFER_RESOURCE_PRIORITY,
        _flags: &DXGI_OFFER_RESOURCE_FLAGS,
    ) -> Result<()> {
        self.offer_resources(n, res, priority)
    }
    /// IDXGIDevice4::ReclaimResources1: every offered resource kept its contents (OK).
    fn reclaim_resources1(
        &self,
        n: u32,
        _res: *const Option<IDXGIResource>,
        results: *mut DXGI_RECLAIM_RESOURCE_RESULTS,
    ) -> Result<()> {
        if !results.is_null() {
            // SAFETY: the app passes `n` results when the pointer is not null; OK is 0.
            unsafe { std::ptr::write_bytes(results, 0, n as usize) };
        }
        Ok(())
    }
    /// Signals `event` once the work recorded so far is done on the GPU: submits it
    /// (Flush), then a per-device thread sets the event when the executor reports the
    /// fence (`magic_gpu_wait`, no polling). Without that wait (no executor, or an older
    /// winemagic) completion is reported at submission.
    fn enqueue_set_event(&self, event: HANDLE) -> Result<()> {
        // Flush (the immediate context records into this recorder, so this is its Flush).
        let (target, done) = rec(&self.gpu, |r| {
            r.flush();
            (r.work_fence(), r.completed_fence())
        })
        .unwrap_or((0, u64::MAX));
        let Some(wait) = self.fence_wait else {
            // SAFETY: the app passes an event handle.
            return unsafe { SetEvent(event) };
        };
        if done >= target {
            // SAFETY: as above.
            return unsafe { SetEvent(event) };
        }
        // Our own reference: the app may close its handle before the GPU finishes.
        let mut dup = HANDLE::default();
        // SAFETY: duplicating the app's handle within this process into a local.
        unsafe {
            let me = GetCurrentProcess();
            DuplicateHandle(me, event, me, &mut dup, 0, false, DUPLICATE_SAME_ACCESS)
        }?;
        self.events.push(wait, target, dup);
        Ok(())
    }
    /// Whether event queries complete when the GPU is done (else at submission).
    fn fence_wait(&self) -> bool {
        self.fence_wait.is_some()
    }
    /// IDXGIDevice3::Trim: driver-internal allocations are already released on destroy.
    fn trim(&self) {}
    /// The frame latency of this device's swap chains without a waitable object.
    fn frame_latency(&self) -> u32 {
        match self.max_latency.load(Ordering::Relaxed) {
            0 => vblank::DEFAULT_MAX_LATENCY,
            n => n,
        }
    }
    fn create_buffer(
        &self,
        desc: *const D3D11_BUFFER_DESC,
        init: *const D3D11_SUBRESOURCE_DATA,
        out: OutRef<ID3D11Buffer>,
    ) -> Result<()> {
        // SAFETY: desc per API contract.
        let desc = *unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let (data, bad_data) = init_data(init);
        let check = crate::resdesc::Buf {
            size: desc.ByteWidth,
            usage: desc.Usage.0 as u32,
            bind: desc.BindFlags,
            cpu: desc.CPUAccessFlags,
            misc: desc.MiscFlags,
            stride: desc.StructureByteStride,
            data,
            bad_data,
        };
        // mappable default buffers (D3D11.2 MapOnDefaultBuffers) from feature level 11_0 on
        let mapped_default =
            crate::resdesc::default_buffer_cpu_ok(check.usage, check.bind, check.cpu);
        if !crate::resdesc::buffer_ok(&check)
            || (mapped_default && self.level.0 < D3D_FEATURE_LEVEL_11_0.0)
        {
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: init, when given, points to ByteWidth readable bytes.
        let init = unsafe { init.as_ref() }
            .filter(|i| !i.pSysMem.is_null())
            .map(|i| unsafe {
                std::slice::from_raw_parts(i.pSysMem as *const u8, desc.ByteWidth as usize)
            });
        if out.is_null() {
            return Err(S_FALSE.into()); // validation-only call
        }
        let keep = crate::retire2::keeps_shadow(
            crate::retire2::on(),
            self.executor,
            desc.Usage.0 as u32,
            desc.CPUAccessFlags,
            desc.MiscFlags,
        );
        let data = match (keep, init) {
            (false, _) => Vec::new(),
            (true, Some(i)) => i.to_vec(),
            (true, None) => vec![0u8; desc.ByteWidth as usize],
        };
        let mem = ledger_share(
            crate::retire2::Kind::Buf,
            || u64::from(desc.ByteWidth),
            desc.ByteWidth as usize,
            keep,
        );
        // the stride only counts for structured buffers (GetDesc reports 0 otherwise)
        let mut desc = desc;
        if desc.MiscFlags & D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32 == 0 {
            desc.StructureByteStride = 0;
        }
        let wire = gc::BufferDesc {
            size: desc.ByteWidth,
            bind_flags: desc.BindFlags,
            usage: desc.Usage.0 as u32,
            cpu_access: desc.CPUAccessFlags,
            misc_flags: desc.MiscFlags,
            structure_stride: desc.StructureByteStride,
        };
        let heap = crate::recorder::heap_need(init.map(<[u8]>::len));
        let inline = init.map_or(0, |i| if heap == 0 { i.len() } else { 0 });
        let (id, in_place) = rec_staged(&self.gpu, self.reserve.as_deref(), inline, heap, |r| {
            let id = r.create_buffer(wire, init);
            // An inline or DynCbRing constant buffer takes its contents through the recorder:
            // no per-buffer DynMem for it.
            (
                id,
                r.supports_buffer_memory() && !r.is_inline(id) && !r.is_dyncb(id),
            )
        })
        .unwrap_or((0, false));
        // Dynamic, CPU-written buffers of at least a page are mapped in place (DynMem).
        let dynamic = (in_place
            && desc.Usage == D3D11_USAGE_DYNAMIC
            && desc.CPUAccessFlags & D3D11_CPU_ACCESS_WRITE.0 as u32 != 0
            && desc.ByteWidth >= DYN_MIN)
            .then(|| {
                let len = (desc.ByteWidth as usize)
                    .next_multiple_of(vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize);
                // under the recorder, as every other pool call (one lock order)
                let pooled = self.dynpool.as_ref().and_then(|dp| {
                    rec(&self.gpu, |_| {
                        let pb = crate::dynpool::PoolBuf::new(&mut *dp.pool.lock().ok()?, id, len);
                        Some((dp.clone(), pb))
                    })
                    .flatten()
                });
                Mutex::new(DynMem {
                    gpu: self.gpu.clone(),
                    id,
                    len,
                    versions: Vec::new(),
                    cur: None,
                    sent: None,
                    pooled,
                })
            });
        out.write(Some(Buffer::com(Arc::new(BufferData {
            device: WeakDev::new(&self.me()),
            gpu: self.gpu.clone(),
            id,
            desc,
            data: Mutex::new(data),
            dynamic,
            private: Private::default(),
            _mem: mem,
        }))))
    }
    fn create_texture2_d(
        &self,
        desc: *const D3D11_TEXTURE2D_DESC,
        init: *const D3D11_SUBRESOURCE_DATA,
        out: OutRef<ID3D11Texture2D>,
    ) -> Result<()> {
        // SAFETY: desc per API contract.
        let desc = *unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let (data, bad_data) = init_data(init);
        let check = crate::resdesc::Tex {
            dims: 2,
            width: desc.Width,
            height: desc.Height,
            depth: 1,
            mips: desc.MipLevels,
            array: desc.ArraySize,
            format: desc.Format.0 as u32,
            samples: desc.SampleDesc.Count,
            quality: desc.SampleDesc.Quality,
            usage: desc.Usage.0 as u32,
            bind: desc.BindFlags,
            cpu: desc.CPUAccessFlags,
            misc: desc.MiscFlags,
            data,
            bad_data,
        };
        calltrace::detail(|| format!("CreateTexture2D {check:?}"));
        let check = self.default_texture_cpu(check);
        if !crate::resdesc::texture_ok(&check) {
            log_rejected("ID3D11Device::CreateTexture2D", &check);
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        out.write(Some(new_texture(self.me(), &self.gpu, desc, init)?))
    }
    fn create_texture1_d(
        &self,
        desc: *const D3D11_TEXTURE1D_DESC,
        init: *const D3D11_SUBRESOURCE_DATA,
        out: OutRef<ID3D11Texture1D>,
    ) -> Result<()> {
        // SAFETY: desc per API contract.
        let desc = *unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let (data, bad_data) = init_data(init);
        let check = crate::resdesc::Tex {
            dims: 1,
            width: desc.Width,
            height: 1,
            depth: 1,
            mips: desc.MipLevels,
            array: desc.ArraySize,
            format: desc.Format.0 as u32,
            samples: 1,
            quality: 0,
            usage: desc.Usage.0 as u32,
            bind: desc.BindFlags,
            cpu: desc.CPUAccessFlags,
            misc: desc.MiscFlags,
            data,
            bad_data,
        };
        let check = self.default_texture_cpu(check);
        if !crate::resdesc::texture_ok(&check) {
            log_rejected("ID3D11Device::CreateTexture1D", &check);
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        out.write(Some(new_texture1d(self.me(), &self.gpu, desc, init)?))
    }
    fn create_texture3_d(
        &self,
        desc: *const D3D11_TEXTURE3D_DESC,
        init: *const D3D11_SUBRESOURCE_DATA,
        out: OutRef<ID3D11Texture3D>,
    ) -> Result<()> {
        // SAFETY: desc per API contract.
        let desc = *unsafe { desc.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let (data, bad_data) = init_data(init);
        let check = crate::resdesc::Tex {
            dims: 3,
            width: desc.Width,
            height: desc.Height,
            depth: desc.Depth,
            mips: desc.MipLevels,
            array: 1,
            format: desc.Format.0 as u32,
            samples: 1,
            quality: 0,
            usage: desc.Usage.0 as u32,
            bind: desc.BindFlags,
            cpu: desc.CPUAccessFlags,
            misc: desc.MiscFlags,
            data,
            bad_data,
        };
        let check = self.default_texture_cpu(check);
        if !crate::resdesc::texture_ok(&check) {
            log_rejected("ID3D11Device::CreateTexture3D", &check);
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        out.write(Some(new_texture3d(self.me(), &self.gpu, desc, init)?))
    }
    fn create_render_target_view(
        &self,
        res: Ref<ID3D11Resource>,
        desc: *const D3D11_RENDER_TARGET_VIEW_DESC,
        out: OutRef<ID3D11RenderTargetView>,
    ) -> Result<()> {
        // SAFETY: optional desc per API contract.
        let given = unsafe { desc.as_ref() }.map(rtv_view);
        let (resource, info, v) = resolve_view(
            VKind::RenderTarget,
            res,
            given,
            &out,
            self.views_hold_resources(),
        )?;
        let (rid, samples) = (info.id, info.samples);
        let desc = rtv_desc(&v);
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        let mut wire = rtv_wire(&desc, rid);
        a8_view(&mut wire.format, wire.dimension);
        let id = rec(&self.gpu, |r| {
            r.create_view(gc::ViewKind::RenderTarget, wire)
        })
        .unwrap_or(0);
        out.write(Some(
            Rtv {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                samples,
                resource,
                desc,
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn create_shader_resource_view(
        &self,
        res: Ref<ID3D11Resource>,
        desc: *const D3D11_SHADER_RESOURCE_VIEW_DESC,
        out: OutRef<ID3D11ShaderResourceView>,
    ) -> Result<()> {
        // (a D3D12 view's component mapping, set around this call on this thread)
        let swizzle = SRV_SWIZZLE.with(|c| c.replace(vmmate_gpucmd::cmd::swizzle::IDENTITY));
        // SAFETY: optional desc per API contract.
        let given = unsafe { desc.as_ref() }.map(srv_view);
        let (resource, info, v) = resolve_view(
            VKind::ShaderResource,
            res,
            given,
            &out,
            self.views_hold_resources(),
        )?;
        let rid = info.id;
        let desc = srv_desc(&v);
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        // an A8_UNORM view of a texture stored as R8 stays A8: the executor makes an A8Unorm view
        // of the R8 texture, which samples (0, 0, 0, a) and border colours as a native A8
        // texture does (a red swizzle would take a border's red for its alpha)
        let wire = srv_wire(&desc, rid);
        let swizzle = if crate::format::a8_ablate()
            && wire.format == crate::format::A8_UNORM
            && !matches!(wire.dimension, 1 | 11)
        {
            crate::format::a8_ablated_swizzle(swizzle)
        } else {
            swizzle
        };
        let id = rec(&self.gpu, |r| r.create_view_swizzled(wire, swizzle)).unwrap_or(0);
        out.write(Some(
            Srv {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                cpu_range: std::sync::OnceLock::new(),
                resource,
                desc,
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn create_depth_stencil_view(
        &self,
        res: Ref<ID3D11Resource>,
        desc: *const D3D11_DEPTH_STENCIL_VIEW_DESC,
        out: OutRef<ID3D11DepthStencilView>,
    ) -> Result<()> {
        // SAFETY: optional desc per API contract.
        let given = unsafe { desc.as_ref() }.map(dsv_view);
        let (resource, info, v) = resolve_view(
            VKind::DepthStencil,
            res,
            given,
            &out,
            self.views_hold_resources(),
        )?;
        let (rid, samples) = (info.id, info.samples);
        let desc = dsv_desc(&v);
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        let wire = dsv_wire(&desc, rid);
        let id = rec(&self.gpu, |r| {
            r.create_view(gc::ViewKind::DepthStencil, wire)
        })
        .unwrap_or(0);
        out.write(Some(
            Dsv {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                samples,
                resource,
                desc,
                private: Private::default(),
            }
            .into(),
        ))
    }
    /// Whether this device (its feature level) creates a `stage` shader from `code`.
    fn shader_ok(&self, code: &[u8], stage: crate::shaderck::Stage) -> bool {
        crate::shaderck::shader_ok(code, stage, self.level.0 as u32)
            || (self.d3d12.load(Ordering::Relaxed) && crate::shaderck::dxil_ok(code, stage))
    }
    /// The app's bytecode (dumped when `VMMATE_D3D_DUMP` is set).
    ///
    /// # Safety
    /// `code` must be readable for `len` bytes during `'a` (or null).
    unsafe fn bytecode<'a>(code: *const c_void, len: usize, kind: &str) -> &'a [u8] {
        if code.is_null() || len == 0 {
            return &[];
        }
        // SAFETY: caller contract.
        let bytes = unsafe { std::slice::from_raw_parts(code as *const u8, len) };
        dump_shader(kind, bytes);
        bytes
    }
    fn create_input_layout(
        &self,
        e: *const D3D11_INPUT_ELEMENT_DESC,
        n: u32,
        code: *const c_void,
        len: usize,
        out: OutRef<ID3D11InputLayout>,
    ) -> Result<()> {
        // D3D11 takes at most D3D11_IA_VERTEX_INPUT_STRUCTURE_ELEMENT_COUNT (32) elements: a
        // larger count is E_INVALIDARG, never a read past the app's array
        if n > 32 {
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        let descs = if e.is_null() || n == 0 {
            &[][..]
        } else {
            // SAFETY: the app passes `n` (<= 32) element descs.
            unsafe { std::slice::from_raw_parts(e, n as usize) }
        };
        let mut offs: Vec<(u32, u32, u32)> = descs
            .iter()
            .map(|d| (d.InputSlot, d.Format.0 as u32, d.AlignedByteOffset))
            .collect();
        crate::format::resolve_input_offsets(&mut offs);
        // D3D11: vertex formats only, slots below 32, offsets aligned to the format's
        // component size (at most 4)
        let bad = descs.iter().zip(&offs).any(|(d, o)| {
            let f = d.Format.0 as u32;
            d.InputSlot >= 32
                || crate::format::format_support(f) & 0x2 == 0 // IA_VERTEX_BUFFER
                || !o.2.is_multiple_of(crate::format::component_bytes(f).clamp(1, 4))
        });
        if bad {
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        let elems: Vec<gc::InputElement> = descs
            .iter()
            .zip(&offs)
            .map(|(d, o)| {
                let name = if d.SemanticName.is_null() {
                    &[][..]
                } else {
                    // SAFETY: NUL-terminated semantic name from the app, valid for the call.
                    unsafe { d.SemanticName.as_bytes() }
                };
                gc::InputElement {
                    semantic: &name[..name.len().min(gc::limits::SEMANTIC_NAME as usize)],
                    semantic_index: d.SemanticIndex,
                    format: d.Format.0 as u32,
                    input_slot: d.InputSlot,
                    aligned_byte_offset: o.2,
                    per_instance: d.InputSlotClass == D3D11_INPUT_PER_INSTANCE_DATA,
                    instance_step_rate: d.InstanceDataStepRate,
                }
            })
            .collect();
        // SAFETY: the app passes `len` bytes of DXBC.
        let sig = unsafe { Self::bytecode(code, len, "layout") };
        let id = rec(&self.gpu, |r| r.create_input_layout(&elems, sig)).unwrap_or(0);
        out.write(Some(
            InputLayout {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn create_vertex_shader(
        &self,
        code: *const c_void,
        len: usize,
        _l: Ref<ID3D11ClassLinkage>,
        out: OutRef<ID3D11VertexShader>,
    ) -> Result<()> {
        // SAFETY: the app passes `len` bytes of DXBC.
        let dxbc = unsafe { Self::bytecode(code, len, "vs") };
        if !self.shader_ok(dxbc, crate::shaderck::Stage::Vertex) {
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        let id = rec_staged(&self.gpu, self.reserve.as_deref(), dxbc.len(), 0, |r| {
            r.create_shader(ShaderStage::Vertex, dxbc)
        })
        .unwrap_or(0);
        out.write(Some(
            VertexShader {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn create_pixel_shader(
        &self,
        code: *const c_void,
        len: usize,
        _l: Ref<ID3D11ClassLinkage>,
        out: OutRef<ID3D11PixelShader>,
    ) -> Result<()> {
        // SAFETY: the app passes `len` bytes of DXBC.
        let dxbc = unsafe { Self::bytecode(code, len, "ps") };
        if !self.shader_ok(dxbc, crate::shaderck::Stage::Pixel) {
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        let id = rec_staged(&self.gpu, self.reserve.as_deref(), dxbc.len(), 0, |r| {
            r.create_shader(ShaderStage::Pixel, dxbc)
        })
        .unwrap_or(0);
        out.write(Some(
            PixelShader {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn create_compute_shader(
        &self,
        code: *const c_void,
        len: usize,
        _l: Ref<ID3D11ClassLinkage>,
        out: OutRef<ID3D11ComputeShader>,
    ) -> Result<()> {
        // SAFETY: the app passes `len` bytes of DXBC.
        let dxbc = unsafe { Self::bytecode(code, len, "cs") };
        if !self.shader_ok(dxbc, crate::shaderck::Stage::Compute) {
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        // parsed before the lock (VMMATE_D3D11_QUERIES only: None, no parse, otherwise)
        let shape = crate::pipestats::shape_of(dxbc);
        let id = rec_staged(&self.gpu, self.reserve.as_deref(), dxbc.len(), 0, |r| {
            let id = r.create_shader(ShaderStage::Compute, dxbc);
            r.note_shape(id, shape);
            id
        })
        .unwrap_or(0);
        out.write(Some(
            ComputeShader {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn create_class_linkage(&self) -> Result<ID3D11ClassLinkage> {
        Ok(ClassLinkage::create(self.me()))
    }
    /// CreateGeometryShader: succeeds (see [`GeometryShader`]); logged once per process.
    fn create_hull_shader(
        &self,
        code: *const c_void,
        len: usize,
        _l: Ref<ID3D11ClassLinkage>,
        out: OutRef<ID3D11HullShader>,
    ) -> Result<()> {
        // SAFETY: the app passes `len` readable bytes (checked by dxbc_ok first).
        let ok = dxbc_ok(code, len)
            && self.shader_ok(
                unsafe { std::slice::from_raw_parts(code as *const u8, len) },
                crate::shaderck::Stage::Hull,
            );
        if !ok {
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        // SAFETY: as above (`len` readable bytes, checked).
        let code = unsafe { Self::bytecode(code, len, "hs") };
        let id = tess_shader(&self.gpu, ShaderStage::Hull, code);
        out.write(Some(
            HullShader {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn create_domain_shader(
        &self,
        code: *const c_void,
        len: usize,
        _l: Ref<ID3D11ClassLinkage>,
        out: OutRef<ID3D11DomainShader>,
    ) -> Result<()> {
        // SAFETY: the app passes `len` readable bytes (checked by dxbc_ok first).
        let ok = dxbc_ok(code, len)
            && self.shader_ok(
                unsafe { std::slice::from_raw_parts(code as *const u8, len) },
                crate::shaderck::Stage::Domain,
            );
        if !ok {
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        // SAFETY: as above (`len` readable bytes, checked).
        let code = unsafe { Self::bytecode(code, len, "ds") };
        let id = tess_shader(&self.gpu, ShaderStage::Domain, code);
        out.write(Some(
            DomainShader {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn create_geometry_shader(
        &self,
        code: *const c_void,
        len: usize,
        _l: Ref<ID3D11ClassLinkage>,
        out: OutRef<ID3D11GeometryShader>,
    ) -> Result<()> {
        self.geometry_shader(code, len, "gs", true, out)
    }
    /// CreateGeometryShaderWithStreamOutput: the declaration is validated as D3D11 does and
    /// resolved against the shader's outputs (`sodecl`); the executor (protocol 1.7) then
    /// writes stream 0 to the SOSetTargets buffers from the geometry shader's mesh draw
    /// (or, for a vertex shader, from a pass-through one). Without a declaration it is a
    /// plain geometry shader (Unigine creates every geometry shader this way); with an
    /// older executor the writes are missing (logged) and stream 0 still rasterizes.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors ID3D11Device::CreateGeometryShaderWithStreamOutput's parameter list"
    )]
    fn create_geometry_shader_with_stream_output(
        &self,
        code: *const c_void,
        len: usize,
        decl: *const D3D11_SO_DECLARATION_ENTRY,
        n: u32,
        strides: *const u32,
        n_strides: u32,
        rasterized: u32,
        _l: Ref<ID3D11ClassLinkage>,
        out: OutRef<ID3D11GeometryShader>,
    ) -> Result<()> {
        // SAFETY: the app passes `len` bytes of DXBC.
        let dxbc = unsafe { Self::bytecode(code, len, "gsso") };
        // (Direct3D 12 pipelines pass DXIL geometry shaders: crate::so12)
        let geometry = vmmate_dxbc::Container::parse(dxbc)
            .ok()
            .and_then(|c| c.program().and_then(vmmate_dxbc::program_header))
            .is_some_and(|h| h.kind == vmmate_dxbc::ShaderKind::Geometry)
            || (self.d3d12.load(Ordering::Relaxed)
                && crate::shaderck::dxil_ok(dxbc, crate::shaderck::Stage::Geometry));
        let code_ok = if geometry {
            self.shader_ok(dxbc, crate::shaderck::Stage::Geometry)
        } else {
            self.shader_ok(dxbc, crate::shaderck::Stage::Vertex) && self.level.0 >= 0xa000
        };
        let invalid = |out: OutRef<ID3D11GeometryShader>| -> Result<()> {
            let _ = out.write(None);
            Err(E_INVALIDARG.into())
        };
        if !code_ok || n > 512 || n_strides > 4 {
            return invalid(out);
        }
        let mut entries = Vec::new();
        if !decl.is_null() {
            // SAFETY: the app passes `n` entries.
            for e in unsafe { std::slice::from_raw_parts(decl, n as usize) } {
                let semantic = if e.SemanticName.is_null() {
                    None
                } else {
                    // SAFETY: a NUL-terminated string per API.
                    Some(String::from_utf8_lossy(unsafe { e.SemanticName.as_bytes() }).into_owned())
                };
                entries.push(crate::sodecl::Entry {
                    stream: e.Stream,
                    semantic,
                    index: e.SemanticIndex,
                    start: e.StartComponent,
                    count: e.ComponentCount,
                    slot: e.OutputSlot,
                });
            }
        }
        let strides: &[u32] = if strides.is_null() {
            &[]
        } else {
            // SAFETY: the app passes `n_strides` strides.
            unsafe { std::slice::from_raw_parts(strides, n_strides as usize) }
        };
        let outputs = vmmate_dxbc::Container::parse(dxbc)
            .ok()
            .and_then(|c| c.output_signature().ok())
            .unwrap_or_default();
        let request = crate::sodecl::Request {
            declared: !decl.is_null(),
            entries: &entries,
            strides,
            rasterized,
            level: self.level.0 as u32,
            geometry,
        };
        let resolved = match crate::sodecl::resolve(&request, &outputs) {
            Ok(r) => r,
            Err(why) => {
                static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if LOGGED.fetch_add(1, Ordering::Relaxed) < 8 {
                    log_line(&format!(
                        "CreateGeometryShaderWithStreamOutput: E_INVALIDARG ({why})"
                    ));
                }
                return invalid(out);
            }
        };
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        if resolved.entries.is_empty() {
            return self.geometry_shader(code, len, "gsso", rasterized == 0, out);
        }
        let shape = crate::pipestats::shape_of(dxbc);
        let id = rec(&self.gpu, |r| {
            if !r.executes_stream_output() {
                return 0;
            }
            let stage = if geometry {
                ShaderStage::Geometry
            } else {
                ShaderStage::Vertex
            };
            let shader = r.create_shader(stage, dxbc);
            r.note_shape(shader, shape);
            let so = r.create_stream_output(
                shader,
                resolved.rasterize,
                resolved.strides,
                &resolved.entries,
                so_info(dxbc, geometry, &resolved),
            );
            // the stream-output object keeps the shader
            r.destroy(shader);
            so
        })
        .unwrap_or(0);
        if id == 0 {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                log_line(&format!(
                    "stream output ({n} entries, rasterized stream {rasterized:#x}) is not executed by this executor"
                ));
            }
            return self.geometry_shader(code, len, "gsso", rasterized == 0, out);
        }
        out.write(Some(
            GeometryShader {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn geometry_shader(
        &self,
        code: *const c_void,
        len: usize,
        kind: &str,
        rasterize: bool,
        out: OutRef<ID3D11GeometryShader>,
    ) -> Result<()> {
        // SAFETY: the app passes `len` bytes of DXBC.
        let dxbc = unsafe { Self::bytecode(code, len, kind) };
        // stream output may come from a vertex shader (no geometry stage)
        let ok = self.shader_ok(dxbc, crate::shaderck::Stage::Geometry)
            || (kind == "gsso"
                && self.shader_ok(dxbc, crate::shaderck::Stage::Vertex)
                && self.level.0 >= 0xa000);
        if !ok {
            let _ = out.write(None);
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        // A vertex shader passed for stream output (no geometry stage) or nothing
        // rasterized: id 0, draws with it bound are skipped. Direct3D 12 pipelines pass
        // DXIL geometry shaders (the executor runs them as mesh draws too, vmmate-dxil gs.rs)
        let geometry = vmmate_dxbc::Container::parse(dxbc)
            .ok()
            .and_then(|c| c.program().and_then(vmmate_dxbc::program_header))
            .is_some_and(|h| h.kind == vmmate_dxbc::ShaderKind::Geometry)
            || (kind == "gs"
                && self.d3d12.load(Ordering::Relaxed)
                && crate::shaderck::dxil_ok(dxbc, crate::shaderck::Stage::Geometry));
        let shape = crate::pipestats::shape_of(dxbc);
        let id = rec(&self.gpu, |r| {
            if rasterize && geometry && r.executes_geometry() {
                let id = r.create_shader(ShaderStage::Geometry, dxbc);
                r.note_shape(id, shape);
                id
            } else {
                0
            }
        })
        .unwrap_or(0);
        if id == 0 {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                log_line(&format!(
                    "geometry shader ({kind}) not executed: draws with it bound are skipped"
                ));
            }
        }
        out.write(Some(
            GeometryShader {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                private: Private::default(),
            }
            .into(),
        ))
    }
    /// CreateUnorderedAccessView. A null desc views the whole resource in its format
    /// (buffers: all structures of a structured buffer).
    fn create_unordered_access_view(
        &self,
        res: Ref<ID3D11Resource>,
        desc: *const D3D11_UNORDERED_ACCESS_VIEW_DESC,
        out: OutRef<ID3D11UnorderedAccessView>,
    ) -> Result<()> {
        // SAFETY: optional desc per API contract.
        let given = unsafe { desc.as_ref() }.map(uav_view);
        let (resource, info, v) = resolve_view(
            VKind::UnorderedAccess,
            res,
            given,
            &out,
            self.views_hold_resources(),
        )?;
        let desc = uav_desc(&v);
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        let mut wire = uav_wire(&desc, info.id);
        let app_format = wire.format;
        a8_view(&mut wire.format, wire.dimension);
        // an A8_UNORM texture stored as R8 (a8_view changed the format): its dispatches log
        // which compute shader writes it (`a8-r8 dispatch`)
        let a8 =
            info.shape
                .filter(|_| wire.format != app_format)
                .map(|s| crate::recorder::A8Texture {
                    bind: info.bind,
                    width: s.w,
                    height: s.h,
                    depth: if info.dim == D3D11_RESOURCE_DIMENSION_TEXTURE3D {
                        s.d
                    } else {
                        0
                    },
                    mips: s.mips,
                    array: s.array,
                    misc: info.misc,
                });
        let id = rec(&self.gpu, |r| {
            let id = r.create_uav(wire);
            if let Some(t) = a8 {
                r.note_a8_uav(id, info.id, t);
            }
            id
        })
        .unwrap_or(0);
        out.write(Some(
            Uav {
                device: self.me(),
                gpu: self.gpu.clone(),
                id,
                cpu_range: std::sync::OnceLock::new(),
                resource,
                desc,
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn create_blend_state(
        &self,
        d: *const D3D11_BLEND_DESC,
        out: OutRef<ID3D11BlendState>,
    ) -> Result<()> {
        // SAFETY: desc per API.
        let desc = blend_desc1(unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?);
        let s = self.blend_state(&desc, out.is_null())?;
        out.write(s.map(|s| s.into()))
    }
    fn create_blend_state1(
        &self,
        d: *const D3D11_BLEND_DESC1,
        out: OutRef<ID3D11BlendState1>,
    ) -> Result<()> {
        // SAFETY: desc per API.
        let desc = *unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let s = self.blend_state(&desc, out.is_null())?;
        out.write(s)
    }
    /// A blend state for `desc` (an existing one for the same normalised description);
    /// None when only validating.
    fn blend_state(
        &self,
        desc: &D3D11_BLEND_DESC1,
        check: bool,
    ) -> Result<Option<ID3D11BlendState1>> {
        let desc = norm_blend(desc);
        if !blend_ok(&desc) {
            return Err(E_INVALIDARG.into());
        }
        if check {
            return Ok(None);
        }
        let key = format!("blend{desc:?}");
        if let Some(s) = self.states.get(&key) {
            return Ok(Some(s));
        }
        let logic_op = desc.RenderTarget.iter().any(|t| t.LogicOpEnable.as_bool());
        let id = rec(&self.gpu, |r| {
            let id = r.create_blend_state(wire_blend(&blend_desc0(&desc)));
            if logic_op && crate::format::a8_as_r8() {
                r.blend_has_logic_op(id);
            }
            id
        })
        .unwrap_or(0);
        let s: ID3D11BlendState1 = BlendState {
            device: self.me(),
            gpu: self.gpu.clone(),
            id,
            desc,
            private: Private::default(),
        }
        .into();
        let s = self.states.put(key, s);
        Ok(Some(s))
    }

    fn create_depth_stencil_state(
        &self,
        d: *const D3D11_DEPTH_STENCIL_DESC,
        out: OutRef<ID3D11DepthStencilState>,
    ) -> Result<()> {
        // SAFETY: desc per API.
        let desc = norm_depth(unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?);
        let op = |o: D3D11_STENCIL_OP| (1..=8).contains(&o.0);
        let cmp = |c: D3D11_COMPARISON_FUNC| (1..=8).contains(&c.0);
        let face = |f: &D3D11_DEPTH_STENCILOP_DESC| {
            op(f.StencilFailOp)
                && op(f.StencilDepthFailOp)
                && op(f.StencilPassOp)
                && cmp(f.StencilFunc)
        };
        if !(desc.DepthWriteMask.0 == 0 || desc.DepthWriteMask.0 == 1)
            || !cmp(desc.DepthFunc)
            || !face(&desc.FrontFace)
            || !face(&desc.BackFace)
        {
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Ok(());
        }
        let key = format!("depth{desc:?}");
        if let Some(s) = self.states.get::<ID3D11DepthStencilState>(&key) {
            return out.write(Some(s));
        }
        let id = rec(&self.gpu, |r| {
            r.create_depth_stencil_state(wire_depth_stencil(&desc))
        })
        .unwrap_or(0);
        let s: ID3D11DepthStencilState = DepthStencilState {
            device: self.me(),
            gpu: self.gpu.clone(),
            id,
            desc,
            private: Private::default(),
        }
        .into();
        let s = self.states.put(key, s);
        out.write(Some(s))
    }

    fn create_rasterizer_state(
        &self,
        d: *const D3D11_RASTERIZER_DESC,
        out: OutRef<ID3D11RasterizerState>,
    ) -> Result<()> {
        // SAFETY: desc per API.
        let s = unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let desc = D3D11_RASTERIZER_DESC1 {
            FillMode: s.FillMode,
            CullMode: s.CullMode,
            FrontCounterClockwise: s.FrontCounterClockwise,
            DepthBias: s.DepthBias,
            DepthBiasClamp: s.DepthBiasClamp,
            SlopeScaledDepthBias: s.SlopeScaledDepthBias,
            DepthClipEnable: s.DepthClipEnable,
            ScissorEnable: s.ScissorEnable,
            MultisampleEnable: s.MultisampleEnable,
            AntialiasedLineEnable: s.AntialiasedLineEnable,
            ForcedSampleCount: 0,
        };
        let r = self.rasterizer_state(&desc, out.is_null())?;
        out.write(r.map(|r| r.into()))
    }
    fn create_rasterizer_state1(
        &self,
        d: *const D3D11_RASTERIZER_DESC1,
        out: OutRef<ID3D11RasterizerState1>,
    ) -> Result<()> {
        // SAFETY: desc per API.
        let desc = *unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        let r = self.rasterizer_state(&desc, out.is_null())?;
        out.write(r)
    }
    fn rasterizer_state(
        &self,
        desc: &D3D11_RASTERIZER_DESC1,
        check: bool,
    ) -> Result<Option<ID3D11RasterizerState1>> {
        let desc = *desc;
        if !(2..=3).contains(&desc.FillMode.0) || !(1..=3).contains(&desc.CullMode.0) {
            return Err(E_INVALIDARG.into());
        }
        if check {
            return Ok(None);
        }
        let key = format!("rast{desc:?}");
        if let Some(s) = self.states.get(&key) {
            return Ok(Some(s));
        }
        let wire = wire_rasterizer(&D3D11_RASTERIZER_DESC {
            FillMode: desc.FillMode,
            CullMode: desc.CullMode,
            FrontCounterClockwise: desc.FrontCounterClockwise,
            DepthBias: desc.DepthBias,
            DepthBiasClamp: desc.DepthBiasClamp,
            SlopeScaledDepthBias: desc.SlopeScaledDepthBias,
            DepthClipEnable: desc.DepthClipEnable,
            ScissorEnable: desc.ScissorEnable,
            MultisampleEnable: desc.MultisampleEnable,
            AntialiasedLineEnable: desc.AntialiasedLineEnable,
        });
        let id = rec(&self.gpu, |r| r.create_rasterizer_state(wire)).unwrap_or(0);
        let s: ID3D11RasterizerState1 = RasterizerState {
            device: self.me(),
            gpu: self.gpu.clone(),
            id,
            desc,
            private: Private::default(),
        }
        .into();
        let s = self.states.put(key, s);
        Ok(Some(s))
    }

    fn create_sampler_state(
        &self,
        d: *const D3D11_SAMPLER_DESC,
        out: OutRef<ID3D11SamplerState>,
    ) -> Result<()> {
        // SAFETY: desc per API.
        let desc = norm_sampler(unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?);
        if !sampler_ok(&desc) {
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Ok(());
        }
        let key = format!("sampler{desc:?}");
        if let Some(s) = self.states.get::<ID3D11SamplerState>(&key) {
            return out.write(Some(s));
        }
        let id = rec(&self.gpu, |r| r.create_sampler(wire_sampler(&desc))).unwrap_or(0);
        let s: ID3D11SamplerState = SamplerState {
            device: self.me(),
            gpu: self.gpu.clone(),
            id,
            desc,
            private: Private::default(),
        }
        .into();
        let s = self.states.put(key, s);
        out.write(Some(s))
    }

    fn create_query(&self, d: *const D3D11_QUERY_DESC, out: OutRef<ID3D11Query>) -> Result<()> {
        // SAFETY: desc per API.
        let desc = *unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        if !(0..=15).contains(&desc.Query.0) || desc.MiscFlags & !1 != 0 {
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into()); // validation only
        }
        if matches!(
            desc.Query,
            D3D11_QUERY_TIMESTAMP | D3D11_QUERY_TIMESTAMP_DISJOINT
        ) && self.fence_wait()
        {
            // the clock handshake starts now (at load), so End never waits for it
            tsq::start(&self.gpu);
        }
        if matches!(
            desc.Query,
            D3D11_QUERY_OCCLUSION_PREDICATE | D3D11_QUERY_SO_OVERFLOW_PREDICATE
        ) || (desc.Query.0 >= 9 && desc.Query.0 % 2 == 1)
        {
            // predicate types: the object is an ID3D11Predicate (an ID3D11Query as well)
            let p: ID3D11Predicate = Predicate {
                device: self.me(),
                core: QueryCore::new(desc),
                private: Private::default(),
            }
            .into();
            return out.write(Some(p.into()));
        }
        out.write(Some(
            Query {
                device: self.me(),
                core: QueryCore::new(desc),
                private: Private::default(),
            }
            .into(),
        ))
    }
    /// A context state object starting from the cleared state. The feature levels must
    /// include one this device supports (the device's own is chosen); the emulated
    /// interface is not enforced.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors ID3D11Device1::CreateDeviceContextState's parameter list"
    )]
    fn create_device_context_state(
        &self,
        _flags: u32,
        levels: *const D3D_FEATURE_LEVEL,
        n: u32,
        _sdk: u32,
        iface: *const GUID,
        chosen: *mut D3D_FEATURE_LEVEL,
        out: OutRef<ID3DDeviceContextState>,
    ) -> Result<()> {
        let fail = |chosen: *mut D3D_FEATURE_LEVEL, out: OutRef<ID3DDeviceContextState>| {
            if !chosen.is_null() {
                // SAFETY: optional out pointer.
                unsafe { *chosen = D3D_FEATURE_LEVEL(0) };
            }
            let _ = out.write(None);
            Err(E_INVALIDARG.into())
        };
        if levels.is_null() || n == 0 {
            return fail(chosen, out);
        }
        // SAFETY: the app passes `n` levels.
        let list = unsafe { std::slice::from_raw_parts(levels, n as usize) };
        let Some(&level) = list
            .iter()
            .find(|l| l.0 <= self.level.0 && l.0 >= D3D_FEATURE_LEVEL_9_1.0)
        else {
            return fail(chosen, out);
        };
        if !chosen.is_null() {
            // SAFETY: optional out pointer.
            unsafe { *chosen = level };
        }
        // a D3D10 state makes the device a D3D10 device as well (QueryInterface)
        // SAFETY: the app passes a GUID or null.
        if let Some(g) = unsafe { iface.as_ref() }
            && (*g == windows::Win32::Graphics::Direct3D10::ID3D10Device::IID
                || *g == ID3D10Device1::IID)
        {
            self.d3d10.store(true, Ordering::Relaxed);
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        // Direct2D's render target state (Wine's d2d1: feature level 10_0, emulating
        // ID3D11Device1); a probe without an out pointer does not count. Sticky.
        // SAFETY: the app passes a GUID or null.
        if unsafe { iface.as_ref() }.is_some_and(|g| *g == ID3D11Device1::IID)
            && level == D3D_FEATURE_LEVEL_10_0
        {
            self.d2d.store(true, Ordering::Relaxed);
        }
        out.write(Some(
            ContextState {
                device: self.me(),
                parked: Mutex::new(None),
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn create_deferred_context(&self, flags: u32, out: OutRef<ID3D11DeviceContext>) -> Result<()> {
        let c = self.new_deferred(flags)?;
        out.write(Some(c.into()))
    }
    fn create_deferred_context1(
        &self,
        flags: u32,
        out: OutRef<ID3D11DeviceContext1>,
    ) -> Result<()> {
        let c = self.new_deferred(flags)?;
        out.write(Some(c))
    }
    fn new_deferred(&self, flags: u32) -> Result<ID3D11DeviceContext1> {
        if flags != 0 {
            return Err(E_INVALIDARG.into());
        }
        if let Some(l) = crate::deferred_use::context_made(deferred::par::mode()) {
            log_line(&l);
        }
        let device = self.me();
        Ok(Deferred {
            par: deferred::par::Par::new(&device),
            device,
            state: Mutex::new(DeferredState::new()),
            private: Private::default(),
        }
        .into())
    }
    fn create_predicate(
        &self,
        d: *const D3D11_QUERY_DESC,
        out: OutRef<ID3D11Predicate>,
    ) -> Result<()> {
        // SAFETY: desc per API.
        let desc = *unsafe { d.as_ref() }.ok_or(Error::from(E_INVALIDARG))?;
        if !matches!(
            desc.Query,
            D3D11_QUERY_OCCLUSION_PREDICATE | D3D11_QUERY_SO_OVERFLOW_PREDICATE
        ) || desc.MiscFlags & !1 != 0
        {
            return Err(E_INVALIDARG.into());
        }
        if out.is_null() {
            return Err(S_FALSE.into());
        }
        out.write(Some(
            Predicate {
                device: self.me(),
                core: QueryCore::new(desc),
                private: Private::default(),
            }
            .into(),
        ))
    }
    fn check_format_support(&self, f: DXGI_FORMAT) -> Result<u32> {
        // What the executor really creates and draws with (format.rs); E_FAIL otherwise,
        // as Windows answers for formats a device does not support.
        let s = crate::format::format_support_at(f.0 as u32, self.level.0 as u32);
        calltrace::detail(|| format!("CheckFormatSupport({}) = {s:#x}", f.0));
        match s {
            0 => Err(E_FAIL.into()),
            s => Ok(s),
        }
    }
    fn check_multisample_quality_levels(&self, f: DXGI_FORMAT, count: u32) -> Result<u32> {
        Ok(crate::format::msaa_quality_levels_at(
            f.0 as u32,
            count,
            self.level.0 as u32,
        ))
    }
    fn check_feature_support(&self, f: D3D11_FEATURE, data: *mut c_void, size: u32) -> Result<()> {
        calltrace::detail(|| format!("CheckFeatureSupport({}, size {size})", f.0));
        if data.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let fits = |n: usize| size as usize == n;
        match f {
            // In/out: InFormat stays, the support bits are ours.
            D3D11_FEATURE_FORMAT_SUPPORT => {
                if !fits(size_of::<D3D11_FEATURE_DATA_FORMAT_SUPPORT>()) {
                    return Err(E_INVALIDARG.into());
                }
                // SAFETY: size checked; the app passes the struct.
                let d = unsafe { &mut *(data as *mut D3D11_FEATURE_DATA_FORMAT_SUPPORT) };
                d.OutFormatSupport = self.check_format_support(d.InFormat).unwrap_or(0);
                if d.OutFormatSupport == 0 {
                    return Err(E_FAIL.into());
                }
            }
            D3D11_FEATURE_FORMAT_SUPPORT2 => {
                if !fits(size_of::<D3D11_FEATURE_DATA_FORMAT_SUPPORT2>()) {
                    return Err(E_INVALIDARG.into());
                }
                // SAFETY: as above.
                let d = unsafe { &mut *(data as *mut D3D11_FEATURE_DATA_FORMAT_SUPPORT2) };
                let f = d.InFormat.0 as u32;
                let today = crate::format::format_support2(f);
                d.OutFormatSupport2 = crate::d3d11caps::format_support2(f, today, &self.caps11());
            }
            // D3D11.1 options. Qt's RHI refuses a device without constant buffer
            // offsetting; the ring carries offset/size per binding and partial
            // UpdateSubresource(1) of constant buffers is a boxed buffer update.
            D3D11_FEATURE_D3D11_OPTIONS => {
                if !fits(size_of::<D3D11_FEATURE_DATA_D3D11_OPTIONS>()) {
                    return Err(E_INVALIDARG.into());
                }
                // VMMATE_D3D11_CAPS=next: the rows d3d11caps.rs raises (Wine 11.18's floor and
                // the methods behind the others)
                let a = self.caps11();
                let o = D3D11_FEATURE_DATA_D3D11_OPTIONS {
                    ConstantBufferOffsetting: TRUE,
                    ConstantBufferPartialUpdate: TRUE,
                    MapNoOverwriteOnDynamicConstantBuffer: a.map_no_overwrite_cb.into(),
                    MapNoOverwriteOnDynamicBufferSRV: a.map_no_overwrite_srv.into(),
                    DiscardAPIsSeenByDriver: a.discard_apis.into(),
                    ClearView: a.clear_view.into(),
                    CopyWithOverlap: a.copy_with_overlap.into(),
                    ..Default::default()
                };
                // SAFETY: size checked.
                unsafe { (data as *mut D3D11_FEATURE_DATA_D3D11_OPTIONS).write_unaligned(o) };
            }
            // Compute shaders (cs_4_x included) with raw and structured buffers run on
            // the executor (protocol 1.3).
            D3D11_FEATURE_D3D10_X_HARDWARE_OPTIONS => {
                if !fits(size_of::<D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS>()) {
                    return Err(E_INVALIDARG.into());
                }
                let o = D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS {
                    ComputeShaders_Plus_RawAndStructuredBuffers_Via_Shader_4_x: TRUE,
                };
                // SAFETY: size checked.
                unsafe {
                    (data as *mut D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS).write_unaligned(o)
                };
            }
            D3D11_FEATURE_THREADING => {
                if !fits(size_of::<D3D11_FEATURE_DATA_THREADING>()) {
                    return Err(E_INVALIDARG.into());
                }
                // creation is free-threaded; command lists: TRUE under next (deferred contexts
                // record and replay in order, as Wine answers) and while they record on the
                // calling thread (VMMATE_D3D11_DEFERRED_PAR), else FALSE (replayed by us)
                let lists = crate::deferred_use::command_lists(
                    self.caps11().driver_command_lists,
                    deferred::par::env_mode() != 0,
                );
                crate::deferred_use::answered(lists);
                let o = D3D11_FEATURE_DATA_THREADING {
                    DriverConcurrentCreates: TRUE,
                    DriverCommandLists: lists.into(),
                };
                // SAFETY: size checked.
                unsafe { (data as *mut D3D11_FEATURE_DATA_THREADING).write_unaligned(o) };
            }
            // Apple GPUs are tile-based deferred renderers.
            D3D11_FEATURE_ARCHITECTURE_INFO => {
                if !fits(size_of::<D3D11_FEATURE_DATA_ARCHITECTURE_INFO>()) {
                    return Err(E_INVALIDARG.into());
                }
                let o = D3D11_FEATURE_DATA_ARCHITECTURE_INFO {
                    TileBasedDeferredRenderer: TRUE,
                };
                // SAFETY: size checked.
                unsafe { (data as *mut D3D11_FEATURE_DATA_ARCHITECTURE_INFO).write_unaligned(o) };
            }
            D3D11_FEATURE_D3D9_OPTIONS => {
                if !fits(size_of::<D3D11_FEATURE_DATA_D3D9_OPTIONS>()) {
                    return Err(E_INVALIDARG.into());
                }
                let o = D3D11_FEATURE_DATA_D3D9_OPTIONS {
                    FullNonPow2TextureSupport: TRUE,
                };
                // SAFETY: size checked.
                unsafe { (data as *mut D3D11_FEATURE_DATA_D3D9_OPTIONS).write_unaligned(o) };
            }
            D3D11_FEATURE_D3D9_SHADOW_SUPPORT => {
                if !fits(size_of::<D3D11_FEATURE_DATA_D3D9_SHADOW_SUPPORT>()) {
                    return Err(E_INVALIDARG.into());
                }
                let o = D3D11_FEATURE_DATA_D3D9_SHADOW_SUPPORT {
                    SupportsDepthAsTextureWithLessEqualComparisonFilter: TRUE,
                };
                // SAFETY: size checked.
                unsafe { (data as *mut D3D11_FEATURE_DATA_D3D9_SHADOW_SUPPORT).write_unaligned(o) };
            }
            D3D11_FEATURE_D3D9_SIMPLE_INSTANCING_SUPPORT => {
                if !fits(size_of::<D3D11_FEATURE_DATA_D3D9_SIMPLE_INSTANCING_SUPPORT>()) {
                    return Err(E_INVALIDARG.into());
                }
                let o = D3D11_FEATURE_DATA_D3D9_SIMPLE_INSTANCING_SUPPORT {
                    SimpleInstancingSupported: TRUE,
                };
                // SAFETY: size checked.
                unsafe {
                    (data as *mut D3D11_FEATURE_DATA_D3D9_SIMPLE_INSTANCING_SUPPORT)
                        .write_unaligned(o)
                };
            }
            // Known features this device answers "not supported" (all zero): doubles,
            // min precision, markers, the later option sets, GPU virtual addresses,
            // shader cache. Their sizes are checked like the others'.
            D3D11_FEATURE_DOUBLES => self.zero_feature::<D3D11_FEATURE_DATA_DOUBLES>(data, size)?,
            D3D11_FEATURE_SHADER_MIN_PRECISION_SUPPORT => {
                self.zero_feature::<D3D11_FEATURE_DATA_SHADER_MIN_PRECISION_SUPPORT>(data, size)?
            }
            D3D11_FEATURE_D3D11_OPTIONS1 => {
                self.zero_feature::<D3D11_FEATURE_DATA_D3D11_OPTIONS1>(data, size)?;
                // D3D11.2 (the device answers ID3D11Device2): default buffers bound as SRV/UAV
                // take CPU access and Map (resdesc::default_buffer_cpu_ok) at 11_0
                // SAFETY: zero_feature checked the size; the app passes the struct.
                let d = unsafe { &mut *(data as *mut D3D11_FEATURE_DATA_D3D11_OPTIONS1) };
                d.MapOnDefaultBuffers = (self.level.0 >= D3D_FEATURE_LEVEL_11_0.0).into();
            }
            D3D11_FEATURE_MARKER_SUPPORT => {
                self.zero_feature::<D3D11_FEATURE_DATA_MARKER_SUPPORT>(data, size)?
            }
            D3D11_FEATURE_D3D9_OPTIONS1 => {
                self.zero_feature::<D3D11_FEATURE_DATA_D3D9_OPTIONS1>(data, size)?
            }
            // VMMATE_D3D12_CAPS=next with VMMATE_D3D12_RASTER=1 (d3d12-raster.md): what
            // vmmate-dxbc emits, [[stencil]] and the vertex / domain shader's
            // [[render_target_array_index]] / [[viewport_array_index]]; not ROVs (the DXBC
            // translator ignores the rasterizer-ordered UAV flag)
            D3D11_FEATURE_D3D11_OPTIONS2 => {
                self.zero_feature::<D3D11_FEATURE_DATA_D3D11_OPTIONS2>(data, size)?;
                // SAFETY: zero_feature checked the size; the app passes the struct.
                let d = unsafe { &mut *(data as *mut D3D11_FEATURE_DATA_D3D11_OPTIONS2) };
                d.PSSpecifiedStencilRefSupported = hostcaps::d3d11_raster().into();
                let a = self.caps11();
                d.TypedUAVLoadAdditionalFormats = a.typed_uav_load_additional.into();
                d.MapOnDefaultTextures = a.map_on_default_textures.into();
            }
            D3D11_FEATURE_D3D11_OPTIONS3 => {
                self.zero_feature::<D3D11_FEATURE_DATA_D3D11_OPTIONS3>(data, size)?;
                // SAFETY: as above.
                let d = unsafe { &mut *(data as *mut D3D11_FEATURE_DATA_D3D11_OPTIONS3) };
                let hello = rec(&self.gpu, |r| r.gpu_hello()).flatten();
                d.VPAndRTArrayIndexFromAnyShaderFeedingRasterizer =
                    hostcaps::d3d11_vp_rt_index(hello).into();
            }
            D3D11_FEATURE_GPU_VIRTUAL_ADDRESS_SUPPORT => {
                self.zero_feature::<D3D11_FEATURE_DATA_GPU_VIRTUAL_ADDRESS_SUPPORT>(data, size)?
            }
            D3D11_FEATURE_D3D11_OPTIONS4 => {
                self.zero_feature::<D3D11_FEATURE_DATA_D3D11_OPTIONS4>(data, size)?
            }
            D3D11_FEATURE_SHADER_CACHE => {
                self.zero_feature::<D3D11_FEATURE_DATA_SHADER_CACHE>(data, size)?
            }
            D3D11_FEATURE_D3D11_OPTIONS5 => {
                self.zero_feature::<D3D11_FEATURE_DATA_D3D11_OPTIONS5>(data, size)?
            }
            _ => return Err(E_INVALIDARG.into()),
        }
        Ok(())
    }
    /// The D3D11 answers of `VMMATE_D3D11_CAPS` (d3d11caps.rs) at this device's feature level,
    /// from the executor's hello.
    fn caps11(&self) -> crate::d3d11caps::Answers {
        use crate::d3d11caps::{Host, Mode, answers};
        let level = self.level.0 as u32;
        if !self.caps11_next.load(Ordering::Relaxed) {
            return answers(Mode::Current, level, None);
        }
        let hello = rec(&self.gpu, |r| r.gpu_hello()).flatten();
        answers(
            Mode::Next,
            level,
            Some(&Host::from_hello(hello.map(|h| h.flags))),
        )
    }
    /// A default texture with CPU access (MapOnDefaultTextures, [`crate::resdesc::default_texture_cpu_ok`])
    /// is checked as one without (it keeps its flags).
    fn default_texture_cpu(&self, mut t: crate::resdesc::Tex) -> crate::resdesc::Tex {
        if crate::resdesc::default_texture_cpu_ok(&t) && self.caps11().map_on_default_textures {
            t.cpu = 0;
        }
        t
    }
    /// WriteToSubresource (`VMMATE_D3D11_CAPS=next`, else not implemented as before): into a
    /// default texture's subresource the immediate context mapped with a null pointer.
    fn write_to_subresource(
        &self,
        dst: Ref<ID3D11Resource>,
        sub: u32,
        b: *const D3D11_BOX,
        src: *const c_void,
        row: u32,
        depth: u32,
    ) {
        if !self.caps11_next.load(Ordering::Relaxed) {
            nyi("ID3D11Device3::WriteToSubresource");
            return;
        }
        self.mapped_copy(dst, sub, b, src as *mut u8, (row, depth), true);
    }
    /// ReadFromSubresource (`VMMATE_D3D11_CAPS=next`): from a subresource mapped with a null
    /// pointer, which Map read back when it was mapped (the only GPU wait, at Map).
    fn read_from_subresource(
        &self,
        dst: *mut c_void,
        row: u32,
        depth: u32,
        src: Ref<ID3D11Resource>,
        sub: u32,
        b: *const D3D11_BOX,
    ) {
        if !self.caps11_next.load(Ordering::Relaxed) {
            nyi("ID3D11Device3::ReadFromSubresource");
            return;
        }
        self.mapped_copy(src, sub, b, dst.cast(), (row, depth), false);
    }
    fn mapped_copy(
        &self,
        res: Ref<ID3D11Resource>,
        sub: u32,
        b: *const D3D11_BOX,
        app: *mut u8,
        pitches: (u32, u32),
        write: bool,
    ) {
        let (Ok(res), false) = (res.ok(), app.is_null()) else {
            return;
        };
        let Some(c) = self.immediate() else { return };
        let Ok(cx) = c.cast_object_ref::<Context>() else {
            return;
        };
        // SAFETY: an optional box per API.
        let b = unsafe { b.as_ref() }.copied();
        // Not mapped with a null pointer: an implicit map, copy and unmap, as Wine does
        // (WRITE uploads the box alone; READ reads the subresource back).
        let implicit = !cx.null_mapped(resource_info(res).id, sub);
        let ty = if write {
            D3D11_MAP_WRITE
        } else {
            D3D11_MAP_READ
        };
        if implicit && cx.map_null(Ref::from(res), sub, ty, 0).is_err() {
            calltrace::detail(|| format!("Write/ReadFromSubresource sub {sub}: cannot map it"));
            return;
        }
        // SAFETY: `app` holds the box's rows at the app's pitches (the API's contract).
        let done = unsafe { cx.mapped_copy(res, sub, b, app, pitches, write) };
        if implicit {
            cx.unmap(Ref::from(res), sub);
        }
        if !done {
            calltrace::detail(|| {
                format!("Write/ReadFromSubresource sub {sub}: not mapped for it, or a bad box")
            });
        }
    }
    /// A known feature answered "not supported": zeroes the app's struct of type `T`.
    fn zero_feature<T>(&self, data: *mut c_void, size: u32) -> Result<()> {
        if size as usize != size_of::<T>() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: the app passes `size` writable bytes (checked against the struct).
        unsafe { std::ptr::write_bytes(data as *mut u8, 0, size as usize) };
        Ok(())
    }
    fn get_feature_level(&self) -> D3D_FEATURE_LEVEL {
        self.level
    }
    fn get_creation_flags(&self) -> u32 {
        self.flags
    }
    /// DXGI_ERROR_DEVICE_HUNG once the executor removed the device (a GPU watchdog kill,
    /// `VMMATE_GPU_REMOVE_LATCH`), as after a Windows TDR.
    fn get_device_removed_reason(&self) -> Result<()> {
        if self.removed() {
            Err(DXGI_ERROR_DEVICE_HUNG.into())
        } else {
            Ok(())
        }
    }
    fn set_exception_mode(&self, _f: u32) -> Result<()> {
        Ok(())
    }
    fn get_exception_mode(&self) -> u32 {
        0
    }
    /// The immediate context, created on first use.
    fn immediate(&self) -> Option<ID3D11DeviceContext> {
        if let Some(c) = self.context.lock().ok()?.as_ref() {
            return Some(c.clone());
        }
        // made outside the device's context lock: hooking its Release slots releases
        // references, and a context Release takes that lock
        let fresh: ID3D11DeviceContext = {
            let c1: ID3D11DeviceContext1 = Context {
                device: self.me(),
                mt: self.mt.clone(),
                gpu: self.gpu.clone(),
                reserve: self.reserve.clone(),
                poll: queries::EventPoll::new(&self.gpu, self.fence_wait.is_some()),
                rtvs: Mutex::new(Vec::new()),
                outputs: Mutex::new(Vec::new()),
                maps: Mutex::new(Vec::new()),
                predication: Mutex::new((None, false.into())),
                predicated: AtomicBool::new(false),
                state_object: Mutex::new(None),
                restoring: Mutex::new(Vec::new()),
                ahead: Mutex::new(ReadAhead {
                    off: std::env::var("VMMATE_D3D_READAHEAD").is_ok_and(|v| v == "0"),
                    ..Default::default()
                }),
                private: Private::default(),
            }
            .into();
            hook_context_release(&c1);
            c1.into()
        };
        let mut c = self.context.lock().ok()?;
        // another thread may have made one meanwhile: the first stays (and `fresh` goes
        // after the lock: its Release takes it)
        if c.is_none() {
            *c = Some(fresh.clone());
        }
        let ctx = c.as_ref().cloned();
        drop(c);
        drop(fresh);
        ctx
    }
    fn get_immediate_context(&self, out: OutRef<ID3D11DeviceContext>) {
        if let Some(ctx) = self.immediate() {
            let _ = out.write(Some(ctx));
        }
    }
    /// ID3D11Device1::GetImmediateContext1: the same context (it is a context 1).
    fn get_immediate_context1(&self, out: OutRef<ID3D11DeviceContext1>) {
        if let Some(ctx) = self
            .immediate()
            .and_then(|c| c.cast::<ID3D11DeviceContext1>().ok())
        {
            let _ = out.write(Some(ctx));
        }
    }
}

/// The CPU shadow (subresource 0) behind a resource interface: (data, row pitch, width
/// bytes, rows per slice); 3D shadows hold `depth` such slices back to back.
fn with_resource<R>(
    res: &ID3D11Resource,
    f: impl FnOnce(&mut Vec<u8>, usize, usize, usize) -> R,
) -> Option<R> {
    if let Some(t) = fastcast::of::<Texture2D, _>(res) {
        let p = t.pitch as usize;
        let rows = if t.chroma != 0 {
            (t.desc.Height + t.desc.Height / 2) as usize // both planes (crate::planar)
        } else {
            row_count(t.desc.Format, t.desc.Height) as usize
        };
        return t.data.lock().ok().map(|mut d| f(&mut d, p, p, rows));
    }
    if let Some(b) = fastcast::of::<Buffer, _>(res) {
        let n = b.desc.ByteWidth as usize;
        return b.data.lock().ok().map(|mut d| f(&mut d, n, n, 1));
    }
    if let Some(t) = fastcast::of::<Texture1D, _>(res) {
        return t.data.lock().ok().map(|mut d| {
            let n = d.len();
            f(&mut d, n, n, 1)
        });
    }
    if let Some(t) = fastcast::of::<Texture3D, _>(res) {
        let p = t.pitch as usize;
        let rows = row_count(t.desc.Format, t.desc.Height) as usize;
        return t.data.lock().ok().map(|mut d| f(&mut d, p, p, rows));
    }
    None
}

/// A bound object's COM pointer (no reference taken), for [`Context_Impl::bind`].
fn raw<I: Interface>(i: Option<&I>) -> usize {
    i.map_or(0, |i| i.as_raw() as usize)
}

/// Gives back references the context kept outside its holds (render targets, predicate).
fn drop_context_refs<I: Interface>(refs: Vec<Option<I>>) {
    refs::internal_release(|| {
        for r in refs.into_iter().flatten() {
            refs::release_context_ref(r.into_raw() as usize);
        }
    });
}

/// A context of `device` over the recorder `gpu` for one D3D12 list replayed on a worker
/// (`d3d12::parallel`): no multithread lock (only its worker uses it), no event poll and
/// no read-ahead (readbacks spoil a chunk). Its holds go to the caller before it is dropped.
pub(crate) fn replay_context(device: ID3D11Device, gpu: Gpu) -> ID3D11DeviceContext1 {
    Context {
        device,
        mt: Arc::new(mt::MtLock::new(false)),
        gpu,
        reserve: None,
        poll: None,
        rtvs: Mutex::new(Vec::new()),
        outputs: Mutex::new(Vec::new()),
        maps: Mutex::new(Vec::new()),
        predication: Mutex::new((None, false.into())),
        predicated: AtomicBool::new(false),
        state_object: Mutex::new(None),
        restoring: Mutex::new(Vec::new()),
        ahead: Mutex::new(ReadAhead {
            off: true,
            ..Default::default()
        }),
        private: Private::default(),
    }
    .into()
}

/// Releases references taken out of the holds (outside the recorder lock: a release may
/// emit `Destroy`).
fn release_held(old: impl IntoIterator<Item = usize>) {
    if refs::batch_on() {
        refs::release_context_refs(old);
        return;
    }
    // with the casts cached, `release_context_ref` marks only its last-reference release,
    // the one that can reach a hooked Release
    if fastcast::on() {
        for p in old {
            refs::release_context_ref(p);
        }
        return;
    }
    refs::internal_release(|| {
        for p in old {
            // each nonzero hold owns one reference, AddRef'd in `bind`
            refs::release_context_ref(p);
        }
    });
}

impl Context_Impl {
    fn get_device(&self, out: OutRef<ID3D11Device>) {
        let _ = out.write(Some(self.device.clone()));
    }
    fn get_type(&self) -> D3D11_DEVICE_CONTEXT_TYPE {
        D3D11_DEVICE_CONTEXT_IMMEDIATE
    }
    fn get_context_flags(&self) -> u32 {
        0
    }
    fn record<R>(&self, f: impl FnOnce(&mut Recorder) -> R) -> Option<R> {
        rec(&self.gpu, f)
    }
    /// [`Self::record`] for a call that pushes commands (draws, dispatches, clears, copies,
    /// updates): with `VMMATE_RING_SPACE_WAIT=1` it first waits for ring room with no lock held
    /// ([`ring_room`]), at least the constants the next draw pushes
    /// ([`RingReserve::draw_need`]); with the switch off it is `record`.
    fn record_pushing<R>(&self, f: impl FnOnce(&mut Recorder) -> R) -> Option<R> {
        let need = self.reserve.as_deref().map_or(0, RingReserve::draw_need);
        ring_room(&self.gpu, self.reserve.as_deref(), need as usize);
        self.record(f)
    }
    /// [`Self::record_pushing`] for an update that stages `heap` bytes in the upload heap: with
    /// `VMMATE_RING_SPACE_WAIT=1` a full heap is also waited for with the lock released
    /// ([`rec_staged`]); with the switch off it is `record`.
    fn record_staged<R>(&self, heap: u64, f: impl FnOnce(&mut Recorder) -> R) -> Option<R> {
        rec_staged(&self.gpu, self.reserve.as_deref(), 0, heap, f)
    }
    /// Submits through fence `value` and waits for it, with the recorder unlocked when F3 is
    /// on (else under the lock, as `Recorder::wait_completed_for`). False: timed out, or the
    /// stream or the lock is broken.
    fn wait_fence(&self, value: u64, cause: usize) -> bool {
        match self.record(|r| {
            r.fence_ticket(value, cause)
                .ok_or_else(|| r.wait_completed_for(value, cause))
        }) {
            Some(Ok(t)) => wait_ticket(&self.gpu, &t),
            Some(Err(ok)) => ok,
            None => false,
        }
    }
    /// Map(READ)'s readback of `rg` into `d` (rows `pitch` apart, slices `slice` apart; a buffer:
    /// its first `d.len()` bytes). F3: into memory of its own, waited for with the recorder
    /// unlocked, when the executor and the switch allow; else under the lock as on main.
    fn readback_into(&self, rg: &Region, buffer: bool, d: &mut [u8], pitch: usize, slice: usize) {
        if self
            .readback_unlocked(rg, buffer, d, pitch, slice)
            .is_some()
        {
            return;
        }
        if buffer {
            self.record(|r| r.readback_buffer(rg.resource, d));
        } else {
            self.record(|r| r.readback(rg, d, pitch, slice));
        }
    }
    /// [`Self::readback_into`] with the recorder unlocked during the wait (F3). None: not
    /// possible here (switch off, older executor, a chunk, no memory); nothing was recorded.
    fn readback_unlocked(
        &self,
        rg: &Region,
        buffer: bool,
        d: &mut [u8],
        pitch: usize,
        slice: usize,
    ) -> Option<bool> {
        if !crate::unlocked_wait::on() || rg.resource == 0 {
            return None;
        }
        let len = rg.row_bytes.checked_mul(rg.rows)?.checked_mul(rg.slices)?;
        if len == 0 {
            return None;
        }
        let mem = rb_memory(len)?;
        let mut _prof = crate::prof::Scope::new(crate::prof::Ev::Readback);
        _prof.bytes = len;
        let t = match self.record(|r| r.readback_ticket(rg, buffer, &mem)) {
            Some(Ok(t)) => t,
            Some(Err(true)) => {
                // recorded, but no ticket: the GPU may still write it
                self.record(|r| r.retire_memory(mem));
                return None;
            }
            Some(Err(false)) | None => {
                rb_keep(mem);
                return None;
            }
        };
        let _rb = crate::bstats::Readback::start(if buffer {
            crate::bstats::col::RB_BUF
        } else {
            crate::bstats::col::RB_MAP
        });
        if !wait_ticket(&self.gpu, &t) {
            // the GPU may still write it: freed once a later fence completes
            self.record(|r| r.retire_memory(mem));
            return Some(false);
        }
        let row = rg.row_bytes;
        let src = &mem.as_slice()[..len];
        for z in 0..rg.slices {
            for y in 0..rg.rows {
                let s = (z * rg.rows + y) * row;
                let o = z * slice + y * pitch;
                if let (Some(out), Some(from)) = (d.get_mut(o..o + row), src.get(s..s + row)) {
                    out.copy_from_slice(from);
                }
            }
        }
        rb_keep(mem);
        Some(true)
    }
    /// Records `f` and replaces the held references from slot `start` on with `items`
    /// (COM pointers from [`raw`]) under one lock: an unchanged slot costs no AddRef and
    /// Release, a changed one is AddRef'd here and the old one released after the lock (a
    /// release may emit `Destroy`).
    fn bind<R>(
        &self,
        start: usize,
        items: impl IntoIterator<Item = usize>,
        f: impl FnOnce(&mut Recorder) -> R,
    ) -> Option<R> {
        let mut prof = crate::prof::Scope::new(crate::prof::Ev::Bind);
        let mut old = [0usize; 8];
        let mut spill = Vec::new();
        let mut n = 0;
        let batch = refs::batch_on();
        let guard = viewguard::on();
        let one_cast = crate::recorder::lean_calls() && fastcast::on();
        let mut dropped = (0, 0);
        let out = rec(&self.gpu, |r| {
            let out = f(r);
            let mut ups = refs::Few::default();
            for (i, v) in items.into_iter().enumerate() {
                let at = start + i;
                if at >= hold::COUNT {
                    break;
                }
                if r.holds.get(at) == v {
                    continue;
                }
                prof.bytes += 1;
                // a pointer that is no COM object is held as an empty slot (its id is 0 too:
                // the cast that named it found no object), never AddRef'd through
                let v = if v != 0 && guard && !viewguard::plausible(v) {
                    if dropped.1 == 0 {
                        dropped = (at, v);
                    }
                    0
                } else {
                    v
                };
                let mut id = 0;
                if v != 0 {
                    // `v` is a live COM pointer the app passed in this call (its reference
                    // lasts the call); the hold's AddRef, released when the slot changes, and
                    // its tally are taken while the slot is published under this lock:
                    // `hidden_refs` reads slots, their identity set and tally consistently
                    // (nothing here frees an object)
                    // one cast table lookup for both (`lean_calls`)
                    let hit = if one_cast { fastcast::lookup(v) } else { None };
                    refs::on_bind_hit(v, hit);
                    id = if batch {
                        // a bindable object's AddRef and tally below, in one hold of the
                        // tally's lock, still under this one (`refs::context_hold`)
                        let (id, bindable) = refs::hold_id_hit(v, hit);
                        if !bindable {
                            refs::add_ref(v);
                        }
                        ups.push((if bindable { v } else { 0 }, id));
                        id
                    } else {
                        refs::context_hold(v)
                    };
                }
                let o = r.holds.replace(at, hold::COUNT, v, id);
                if o != 0 {
                    if n < old.len() {
                        old[n] = o;
                        n += 1;
                    } else {
                        spill.push(o);
                    }
                }
            }
            if batch && !ups.is_empty() {
                refs::tally_up(ups.iter());
            }
            if r.is_chunk() && r.chunk_defer(old.iter().take(n).copied().chain(spill.drain(..))) {
                n = 0;
            }
            out
        });
        if !(batch && n == 0) {
            release_held(old.into_iter().take(n).chain(spill));
        }
        if dropped.1 != 0 {
            viewguard::report("bound object", dropped.0, dropped.1);
        }
        if prof.bytes == 0 {
            crate::prof::add(crate::prof::Ev::BindSame, 1, 0, 0);
        }
        out
    }
    /// [`Self::bind`] with nothing to record.
    fn hold(&self, start: usize, items: impl IntoIterator<Item = usize>) {
        self.bind(start, items, |_| ());
    }
    /// ID3D11DeviceContext::Flush: a hint (see [`Recorder::flush_hint`]).
    fn flush(&self) {
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Flush);
        self.record(|r| r.app_flush());
        if d3d12::on12::on()
            && self
                .device
                .cast_object_ref::<Device>()
                .is_ok_and(|d| d.on12.load(Ordering::Relaxed))
        {
            d3d12::on12::app_flush();
        }
    }
    fn clear_state(&self) {
        let old = self
            .rtvs
            .lock()
            .map(|mut r| std::mem::take(&mut *r))
            .unwrap_or_default();
        drop_context_refs(old);
        if let Ok(mut o) = self.outputs.lock() {
            o.clear();
        }
        self.bind(0, std::iter::repeat_n(0, hold::COUNT), |r| r.clear_state());
        // ClearState unsets the predicate too
        let pred = self
            .predication
            .lock()
            .ok()
            .and_then(|mut g| std::mem::replace(&mut *g, (None, false.into())).0);
        drop_context_refs(vec![pred]);
        self.predicated.store(false, Ordering::Relaxed);
    }
    fn begin(&self, a: Ref<ID3D11Asynchronous>) {
        if let Some(q) = a.as_ref().and_then(query_core)
            && q.has_begin()
        {
            if let Some(s) = &q.stats {
                // held across the recorder's lock (the order End and Drop take too), so two
                // Begins on one query open it once
                if let Ok(mut s) = s.lock() {
                    let open = s.2.take();
                    let now = rec(&self.gpu, |r| {
                        if open.is_none() {
                            r.stats_query_opened();
                        }
                        r.pipe_stats()
                    })
                    .unwrap_or_default();
                    *s = (now, now, Some(open.unwrap_or_else(|| self.gpu.clone())));
                }
            }
            let (w, n) = if q.is_so() {
                rec(&self.gpu, |r| r.so_totals()).unwrap_or((0, 0))
            } else {
                (0, 0)
            };
            if q.desc.Query == D3D11_QUERY_TIMESTAMP_DISJOINT && crate::recorder::ts::switch_on() {
                let _ = self.ts_mode();
                let (u, e) = rec(&self.gpu, |r| (r.ts_mixed(), r.ts_ends())).unwrap_or((0, 0));
                q.unslotted.store(u, Ordering::Relaxed);
                q.ends_from.store(e, Ordering::Relaxed);
            }
            q.so_begin[0].store(w, Ordering::Relaxed);
            q.so_begin[1].store(n, Ordering::Relaxed);
            q.so_end[0].store(w, Ordering::Relaxed);
            q.so_end[1].store(n, Ordering::Relaxed);
            q.state.store(1, Ordering::Relaxed);
            if q.is_occlusion() {
                q.occl
                    .begin(&self.gpu, q.desc.Query == D3D11_QUERY_OCCLUSION_PREDICATE);
            }
        }
    }
    /// End issues the query: it completes with the work recorded before it (the fence
    /// after that work).
    fn end(&self, a: Ref<ID3D11Asynchronous>) {
        let Some(q) = a.as_ref().and_then(query_core) else {
            return;
        };
        let timed = matches!(
            q.desc.Query,
            D3D11_QUERY_TIMESTAMP | D3D11_QUERY_TIMESTAMP_DISJOINT
        );
        let mode = timed.then(|| self.ts_mode());
        let cal = match mode {
            Some(crate::recorder::ts::Mode::Gpu(c)) => Some(c),
            _ => None,
        };
        // not decided yet (the executor's answer is on its way): CPU times, the bracket disjoint
        let undecided = mode == Some(crate::recorder::ts::Mode::Undecided);
        let mut slot = (cal.is_some() && q.desc.Query == D3D11_QUERY_TIMESTAMP)
            .then(|| q.slot.lock().ok())
            .flatten();
        let bracket_from = (q.desc.Query == D3D11_QUERY_TIMESTAMP_DISJOINT
            && crate::recorder::ts::switch_on())
        .then(|| q.ends_from.load(Ordering::Relaxed));
        let (f, w, n, u, bracket, stats_now) = rec(&self.gpu, |r| {
            let (w, n) = if q.is_so() { r.so_totals() } else { (0, 0) };
            if let Some(s) = slot.as_deref_mut() {
                if s.is_none() {
                    *s = r.ts_slot(tsq::pool_memory);
                }
                match s.as_ref() {
                    Some(s) => r.ts_end(s),
                    None => r.ts_note_mixed(),
                }
            }
            if undecided {
                r.ts_note_mixed();
            }
            let bracket = bracket_from.map(|from| r.ts_bracket(from));
            // (the End before the fence: the fence covers its sum)
            if q.is_occlusion() {
                q.occl.end(r);
            }
            let stats = q.stats.is_some().then(|| r.pipe_stats());
            (r.work_fence(), w, n, r.ts_mixed(), bracket, stats)
        })
        .unwrap_or((0, 0, 0, 0, None, None));
        if let Ok(mut b) = q.bracket.lock() {
            *b = bracket;
        }
        drop(slot);
        q.disjoint
            .store(u != q.unslotted.load(Ordering::Relaxed), Ordering::Relaxed);
        q.fence.store(f, Ordering::Relaxed);
        q.so_end[0].store(w, Ordering::Relaxed);
        q.so_end[1].store(n, Ordering::Relaxed);
        let (stamp, freq) = match cal {
            Some(c) => (c.gpu_at(tsq::qpc()), c.freq),
            None => (query_clock_ns(), 0),
        };
        q.stamp.store(stamp, Ordering::Relaxed);
        q.freq.store(freq, Ordering::Relaxed);
        if let Some(s) = &q.stats {
            let now = stats_now.unwrap_or_default();
            if let Ok(mut s) = s.lock() {
                let open = s.2.take();
                // End without a Begin issues an empty interval
                *s = (if open.is_some() { s.0 } else { now }, now, None);
                if let Some(g) = open {
                    rec(&g, |r| r.stats_query_closed());
                }
            }
        }
        q.unflushed_since.store(0, Ordering::Relaxed);
        if self.poll.is_some() {
            // SAFETY: no arguments; returns the calling thread's id.
            q.end_thread.store(
                unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
                Ordering::Relaxed,
            );
        }
        // last, Release: a poller on another thread that sees the issue (Acquire in GetData)
        // sees its fence and result fields
        q.state.store(2, Ordering::Release);
    }
    /// D3D11's GetData: DXGI_ERROR_INVALID_CALL before the query was issued or while it
    /// is being built; E_INVALIDARG unless the size is 0 or exactly the data size (and
    /// data is given then); S_FALSE until the work before End has completed (submitted
    /// on the first poll that finds it unsubmitted, even with DONOTFLUSH, so a poller can
    /// never wait forever; with VMMATE_D3D11_QUERIES=1 every poll is lock-free and honours
    /// DONOTFLUSH from other threads for 0.2 ms, com/queries.rs); then the result. Event queries report TRUE;
    /// timestamps a nanosecond clock (GPU ticks in GPU timestamp mode); occlusion the GPU's count with
    /// VMMATE_GPU_OCCLUSION, else "visible"; pipeline statistics the recorder's counts with
    /// VMMATE_D3D11_QUERIES=1, else zero.
    fn get_data(
        &self,
        a: Ref<ID3D11Asynchronous>,
        data: *mut c_void,
        size: u32,
        flags: u32,
    ) -> Result<()> {
        let Some(q) = a.as_ref().and_then(query_core) else {
            return Err(E_INVALIDARG.into());
        };
        if q.state.load(Ordering::Acquire) != 2 {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        if size != 0 && (data.is_null() || size != q.data_size()) {
            return Err(E_INVALIDARG.into());
        }
        crate::bstats::add(crate::bstats::col::GD_POLLS, 1);
        // VMMATE_D3D11_QUERIES=1: every query type reads the completed fence without the
        // recorder's lock (com/queries.rs); DONOTFLUSH is honoured. The poll exists only
        // with fence waits, where the locked path below waits for the same fence.
        if let Some(p) = self.poll.as_deref() {
            let done = p.ready(&self.gpu, q, flags);
            let counted = q.is_occlusion() && q.occl.counted();
            if !done && !(counted && q.occl.spent()) {
                if self.device_removed() {
                    return Err(DXGI_ERROR_DEVICE_REMOVED.into());
                }
                return Err(S_FALSE.into());
            }
            if !data.is_null() && size > 0 {
                // SAFETY: the app passes `size` writable bytes.
                let out = unsafe { std::slice::from_raw_parts_mut(data as *mut u8, size as usize) };
                if counted {
                    q.write_occlusion(out, if done { q.occl.value() } else { None });
                } else {
                    q.write_result(out);
                }
            }
            return Ok(());
        }
        let target = q.fence.load(Ordering::Relaxed);
        let counted = q.is_occlusion() && q.occl.counted();
        // a counted occlusion query: its count once the fence passed; "visible" when this
        // device has no fence model (nothing to wait for) or the caller spun past the budget
        let mut count = None;
        // a GPU timestamp is read from its slot only after the fence covering it completed
        if self.fence_wait() || q.freq.load(Ordering::Relaxed) != 0 {
            let done = rec(&self.gpu, |r| {
                if r.completed_fence() < target
                    && r.submit_through_for(target, crate::bstats::col::SUBMIT_GD)
                {
                    crate::bstats::add(crate::bstats::col::GD_FLUSHES, 1);
                }
                r.completed_fence() >= target
            })
            .unwrap_or(true);
            if !done && !(counted && q.occl.spent()) {
                if self.device_removed() {
                    return Err(DXGI_ERROR_DEVICE_REMOVED.into());
                }
                return Err(S_FALSE.into());
            }
            if done && counted {
                count = q.occl.value();
            }
        }
        if counted && !data.is_null() && size > 0 {
            // SAFETY: the app passes `size` writable bytes.
            q.write_occlusion(
                unsafe { std::slice::from_raw_parts_mut(data as *mut u8, size as usize) },
                count,
            );
            return Ok(());
        }
        if !data.is_null() && size > 0 {
            // SAFETY: the app passes `size` writable bytes.
            q.write_result(unsafe {
                std::slice::from_raw_parts_mut(data as *mut u8, size as usize)
            });
        }
        Ok(())
    }
    /// ID3D11DeviceContext1::SwapDeviceContextState: activates `state`, exchanging the
    /// context's state with the one it parked (the cleared state if it was never active),
    /// and parks the outgoing state in the previously active object (created on the first
    /// swap for the state the context started with), which `prev` receives. The exchange
    /// is by pointer under the recorder's lock, with the render-target list, the hazard
    /// outputs and the predicate (lock order of `hidden_refs`: recorder, render targets,
    /// predicate): no Get*/Set*, no AddRef/Release, and the next draw re-sends only what
    /// differs (`Recorder::exchange_state`). A null `state` has no effect (D3D11); neither has
    /// another device's or a foreign object (no previous state either). Reactivating the
    /// active object changes nothing and returns it.
    fn swap_device_context_state(
        &self,
        state: Ref<ID3DDeviceContextState>,
        prev: OutRef<ID3DDeviceContextState>,
    ) {
        let Some(new) = state.as_ref() else {
            let _ = prev.write(None);
            return;
        };
        let Some(n) = new
            .cast_object_ref::<ContextState>()
            .ok()
            .filter(|n| n.device.as_raw() == self.device.as_raw())
        else {
            let _ = prev.write(None);
            return;
        };
        // the active object is a context reference (tallied: invisible in its app count,
        // and its device reference hidden in the device's while only the context keeps it):
        // its type's Release slots are patched once (on_bind casts per unpatched type: 4 %
        // of a d2d raster thread when called on every swap)
        static STATE_HOOKED: AtomicBool = AtomicBool::new(false);
        if !STATE_HOOKED.load(Ordering::Acquire) {
            refs::on_bind(new.as_raw() as usize);
            STATE_HOOKED.store(true, Ordering::Release);
        }
        let mut active = self.state_object.lock().unwrap_or_else(|e| e.into_inner());
        if active.as_ref().is_some_and(|a| a.as_raw() == new.as_raw()) {
            drop(active);
            let _ = prev.write(Some(new.clone()));
            return;
        }
        let mut p = n
            .parked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(Parked::cleared);
        if !self.exchange_parked(&mut p) {
            // no recorder (poisoned): nothing moved, the incoming state stays parked
            *n.parked.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
            drop(active);
            let _ = prev.write(None);
            return;
        }
        let incoming = refs::context_hold_of(new);
        let old = match active.replace(incoming) {
            Some(o) => {
                // the context's reference becomes the caller's (`prev`), not given back
                refs::context_ref(o.as_raw() as usize, false);
                o
            }
            None => ContextState {
                device: self.device.clone(),
                parked: Mutex::new(None),
                private: Private::default(),
            }
            .into(),
        };
        drop(active);
        if let Ok(o) = old.cast_object_ref::<ContextState>() {
            *o.parked.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
        }
        // a state object nobody else holds goes here, its references after every lock
        let _ = prev.write(Some(old));
    }
    /// Exchanges the context's whole state with `p` (SwapDeviceContextState's move, also
    /// ExecuteCommandList's save and restore): the recorder's binding block, the holds,
    /// render targets, outputs and predicate change owner under the recorder lock (lock
    /// order of `hidden_refs`: recorder, render targets, predicate). False when there is
    /// no recorder (poisoned): nothing moved.
    fn exchange_parked(&self, p: &mut Parked) -> bool {
        rec(&self.gpu, |r| self.exchange_locked(r, p)).is_some()
    }
    /// [`Self::exchange_parked`] under the recorder lock (`r`).
    fn exchange_locked(&self, r: &mut Recorder, p: &mut Parked) {
        r.exchange_state(&mut p.rec);
        std::mem::swap(&mut r.holds, &mut p.holds);
        let mut rtvs = self.rtvs.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::swap(&mut *rtvs, &mut p.rtvs);
        let mut outputs = self.outputs.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::swap(&mut *outputs, &mut p.outputs);
        let mut pred = self.predication.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::swap(&mut *pred, &mut p.predication);
        self.predicated.store(
            predicate_skips(pred.0.as_ref(), pred.1, r.completed_fence()),
            Ordering::Relaxed,
        );
    }
    /// Runs a command list's operations here: from the cleared state, then this
    /// context's own state again (restore) or the cleared state. Restore parks the state
    /// by exchange (as SwapDeviceContextState: no Get*/Set* copies, no AddRef/Release of
    /// the bound objects) and gives back what the list left bound afterwards.
    ///
    /// The immediate context is single-threaded in D3D11: two threads running restore
    /// lists on it at once is app misuse. It stays memory-safe here (every step under the
    /// recorder lock, `restoring` a stack), but the states a racing pair parks and takes
    /// back may interleave, so either thread may end with the other's state bound.
    fn execute_command_list(&self, l: Ref<ID3D11CommandList>, restore: BOOL) {
        let Some(list) = l
            .as_ref()
            .and_then(|l| l.cast_object_ref::<CommandList>().ok())
        else {
            return;
        };
        let me: ID3D11DeviceContext1 = self.to_interface();
        if let Some(l) = crate::deferred_use::executed(deferred::par::mode()) {
            log_line(&l);
        }
        if deferred::par::mode() != 0 {
            // a predicate set here would skip the list's Op steps (run on this context), not
            // its spliced draws: such an Execute replays
            let predicated = self.predication.lock().map_or(true, |g| g.0.is_some());
            if let Some(p) = &list.par
                && !predicated
                && deferred::par::execute(&self.gpu, &me, list, p, restore.as_bool())
            {
                return;
            }
        }
        deferred::par::executed_serially();
        if restore.as_bool() {
            // the context's own state is parked in `restoring` while the list runs (its
            // objects still the context's for `hidden_refs`), in the same recorder lock
            // hold as the exchange
            let parked = rec(&self.gpu, |r| {
                let mut saved = Parked::cleared();
                self.exchange_locked(r, &mut saved);
                self.restoring
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(saved);
            })
            .is_some();
            if parked {
                for op in &list.ops.0 {
                    op(&me);
                }
                // the context gets its own state again, the parked box the list's (with
                // no recorder any more the box keeps the context's own: either way its
                // references are context references, given back here outside every lock)
                let back = rec(&self.gpu, |r| {
                    let mut saved = self
                        .restoring
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pop();
                    if let Some(s) = saved.as_mut() {
                        self.exchange_locked(r, s);
                    }
                    saved
                })
                .unwrap_or_else(|| {
                    self.restoring
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pop()
                });
                if let Some(saved) = back {
                    saved.release();
                }
                return;
            }
        }
        // SAFETY: this context, live; the operations call its methods.
        unsafe {
            let saved = restore.as_bool().then(|| Snapshot::capture(&me));
            me.ClearState();
            for op in &list.ops.0 {
                op(&me);
            }
            match saved {
                Some(s) => s.apply(&me),
                None => me.ClearState(),
            }
        }
    }
    /// Only deferred contexts finish command lists.
    fn finish_command_list(&self, _restore: BOOL, out: OutRef<ID3D11CommandList>) -> Result<()> {
        let _ = out.write(None);
        Err(DXGI_ERROR_INVALID_CALL.into())
    }
    fn set_predication(&self, p: Ref<ID3D11Predicate>, value: BOOL) {
        let new = p.as_ref().map(|q| {
            // the predicate's Release reports the app's count from now on
            refs::on_bind(q.as_raw() as usize);
            refs::context_hold_of(q)
        });
        let old = self
            .predication
            .lock()
            .ok()
            .and_then(|mut g| std::mem::replace(&mut *g, (new, value)).0);
        drop_context_refs(vec![old]);
        // D3D11: with a predicate set, rendering is skipped while the predicate's result
        // equals `value`. The result is taken now (occlusion predicates read "visible" until
        // samples are counted; stream-output overflow as of this call). Skipped here: draws,
        // dispatches and clears. Copies and updates are not predicated (DXGI and GDI
        // interop run their copies through these entry points too).
        let completed = rec(&self.gpu, |r| r.completed_fence()).unwrap_or(0);
        let skip = predicate_skips(p.as_ref(), value, completed);
        self.predicated.store(skip, Ordering::Relaxed);
        if skip {
            static LOGGED: std::sync::Once = std::sync::Once::new();
            LOGGED.call_once(|| {
                log_line("SetPredication: rendering skipped while the predicate's result equals its value")
            });
        }
    }
    /// SetPredication's result equals its value: this draw, dispatch or clear is skipped.
    fn skip_predicated(&self) -> bool {
        self.predicated.load(Ordering::Relaxed)
    }
    fn get_predication(&self, p: OutRef<ID3D11Predicate>, value: *mut BOOL) {
        let (pr, v) = self
            .predication
            .lock()
            .map(|g| g.clone())
            .unwrap_or((None, false.into()));
        let _ = p.write(pr);
        if !value.is_null() {
            // SAFETY: optional out pointer.
            unsafe { *value = v };
        }
    }
    /// UAV slots the D3D11 entry points take: the shader registers u0-u15 for D3D11 apps,
    /// all 32 wire slots for the device a Direct3D 12 device executes on (its compact layout
    /// binds typed UAVs at 16-31, protocol 1.14).
    fn uav_slots(&self) -> u32 {
        let d3d12 = self
            .device
            .cast_object_ref::<Device>()
            .is_ok_and(|d| d.d3d12.load(Ordering::Relaxed));
        if d3d12 {
            gc::limits::UAVS
        } else {
            gc::limits::REGISTER_UAVS
        }
    }

    /// Whether the device's event queries complete when the GPU is done.
    fn fence_wait(&self) -> bool {
        #[cfg(test)]
        if FORCE_FENCE_WAIT.load(Ordering::Relaxed) {
            return true;
        }
        self.device
            .cast_object_ref::<Device>()
            .is_ok_and(|d| d.fence_wait())
    }

    /// The device's timestamp mode: GPU times need fence waits (a slot is read after its fence).
    fn ts_mode(&self) -> crate::recorder::ts::Mode {
        if !self.fence_wait() {
            return crate::recorder::ts::Mode::Cpu;
        }
        tsq::mode(&self.gpu)
    }

    // ---- input assembler

    fn ia_set_input_layout(&self, l: Ref<ID3D11InputLayout>) {
        let id = id_of!(InputLayout, l.as_ref());
        self.bind(hold::LAYOUT, [raw(l.as_ref())], |r| r.set_input_layout(id));
    }
    fn ia_set_vertex_buffers(
        &self,
        start: u32,
        n: u32,
        bufs: *const Option<ID3D11Buffer>,
        strides: *const u32,
        offsets: *const u32,
    ) {
        let n = n.min(gc::limits::VERTEX_BUFFERS.saturating_sub(start)) as usize;
        // SAFETY: the app passes `n` buffers, strides and offsets.
        let bufs = unsafe { com_slice(bufs, n as u32) };
        let at = |p: *const u32, i: usize| {
            if p.is_null() {
                0
            } else {
                // SAFETY: as above.
                unsafe { *p.add(i) }
            }
        };
        let mut vbs = [gc::VertexBuffer::default(); gc::limits::VERTEX_BUFFERS as usize];
        for (i, v) in vbs.iter_mut().enumerate().take(n) {
            *v = gc::VertexBuffer {
                buffer: id_of!(Buffer, bufs.get(i).and_then(Option::as_ref)),
                stride: at(strides, i),
                offset: at(offsets, i),
            };
        }
        self.bind(
            hold::VB + start as usize,
            (0..n).map(|i| raw(bufs.get(i).and_then(Option::as_ref))),
            |r| r.set_vertex_buffers(start, &vbs[..n]),
        );
    }
    fn ia_set_index_buffer(&self, b: Ref<ID3D11Buffer>, format: DXGI_FORMAT, offset: u32) {
        let id = id_of!(Buffer, b.as_ref());
        self.bind(hold::IB, [raw(b.as_ref())], |r| {
            r.set_index_buffer(id, format.0 as u32, offset)
        });
    }
    fn ia_set_primitive_topology(&self, t: D3D_PRIMITIVE_TOPOLOGY) {
        self.record(|r| r.set_topology(t.0 as u32));
    }

    // ---- shader stages

    fn vs_set_shader(
        &self,
        s: Ref<ID3D11VertexShader>,
        _ci: *const Option<ID3D11ClassInstance>,
        _n: u32,
    ) {
        let id = id_of!(VertexShader, s.as_ref());
        self.bind(hold::SHADER, [raw(s.as_ref())], |r| {
            r.set_shader(ShaderStage::Vertex, id)
        });
    }
    fn ps_set_shader(
        &self,
        s: Ref<ID3D11PixelShader>,
        _ci: *const Option<ID3D11ClassInstance>,
        _n: u32,
    ) {
        let id = id_of!(PixelShader, s.as_ref());
        self.bind(
            hold::SHADER + stage_slot(ShaderStage::Pixel),
            [raw(s.as_ref())],
            |r| r.set_shader(ShaderStage::Pixel, id),
        );
    }
    fn set_constant_buffers(
        &self,
        stage: ShaderStage,
        start: u32,
        n: u32,
        p: *const Option<ID3D11Buffer>,
    ) {
        let n = n.min(gc::limits::CONSTANT_BUFFERS.saturating_sub(start));
        // SAFETY: the app passes `n` entries.
        let bufs = unsafe { com_slice(p, n) };
        let mut ids = [0u32; gc::limits::CONSTANT_BUFFERS as usize];
        for (id, b) in ids.iter_mut().zip(bufs) {
            *id = id_of!(Buffer, b.as_ref());
        }
        let base = hold::CB + stage_slot(stage) * gc::limits::CONSTANT_BUFFERS as usize;
        self.bind(
            base + start as usize,
            bufs.iter().map(|b| raw(b.as_ref())),
            |r| r.set_constant_buffers(stage, start, &ids[..bufs.len()]),
        );
    }
    fn set_shader_resources(
        &self,
        stage: ShaderStage,
        start: u32,
        n: u32,
        p: *const Option<ID3D11ShaderResourceView>,
    ) {
        let n = n.min(gc::limits::SHADER_RESOURCES.saturating_sub(start));
        // SAFETY: the app passes `n` entries.
        let given = unsafe { com_slice(p, n) };
        // a view of a resource bound for output is bound as null (D3D11's hazard rule);
        // the views are only copied when one is
        let mut hazards = 0u128;
        if let Ok(outputs) = self.outputs.lock()
            && !outputs.is_empty()
        {
            for (i, v) in given.iter().enumerate() {
                let hit = v
                    .as_ref()
                    .and_then(fastcast::of::<Srv, _>)
                    .is_some_and(|s| {
                        let sub = s.sub();
                        outputs.iter().any(|o| o.overlaps(&sub))
                    });
                if hit {
                    hazards |= 1 << i;
                }
            }
        }
        let filtered;
        let views = if hazards == 0 {
            given
        } else {
            filtered = given
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    if hazards >> i & 1 != 0 {
                        None
                    } else {
                        v.clone()
                    }
                })
                .collect::<Vec<_>>();
            &filtered[..]
        };
        let ids: Vec<u32> = views.iter().map(|v| id_of!(Srv, v.as_ref())).collect();
        let base = hold::SRV + stage_slot(stage) * gc::limits::SHADER_RESOURCES as usize;
        self.bind(
            base + start as usize,
            views.iter().map(|v| raw(v.as_ref())),
            |r| r.set_shader_resources(stage, start, &ids),
        );
    }
    /// Unbinds the shader resource views (every stage) that read what is now bound for
    /// output (D3D11's hazard rule).
    fn unbind_hazards(&self) {
        let outputs = self.outputs.lock().map(|o| o.clone()).unwrap_or_default();
        if outputs.is_empty() {
            return;
        }
        let stages = [
            ShaderStage::Vertex,
            ShaderStage::Pixel,
            ShaderStage::Geometry,
            ShaderStage::Hull,
            ShaderStage::Domain,
            ShaderStage::Compute,
        ];
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Hazards);
        let lean = crate::recorder::lean_calls();
        let hit: Vec<(ShaderStage, u32)> = rec(&self.gpu, |r| {
            let mut hit = Vec::new();
            for stage in stages {
                let base = hold::SRV + stage_slot(stage) * gc::limits::SHADER_RESOURCES as usize;
                let end = base + gc::limits::SHADER_RESOURCES as usize;
                let every = (!lean).then_some(base..end).into_iter().flatten();
                let held = lean
                    .then(|| r.holds.held_in(base, end))
                    .into_iter()
                    .flatten();
                for at in every.chain(held) {
                    let i = at - base;
                    let p = r.holds.get(at) as *mut c_void;
                    // SAFETY: a nonzero hold owns a reference to the view: it is live while
                    // the recorder lock (held by this closure) keeps the hold.
                    let Some(u) = (unsafe { IUnknown::from_raw_borrowed(&p) }) else {
                        continue;
                    };
                    if let Some(v) = fastcast::of::<Srv, _>(u) {
                        let sub = v.sub();
                        if outputs.iter().any(|o| o.overlaps(&sub)) {
                            hit.push((stage, i as u32));
                        }
                    }
                }
            }
            hit
        })
        .unwrap_or_default();
        for (stage, slot) in hit {
            let none: [Option<ID3D11ShaderResourceView>; 1] = [None];
            self.set_shader_resources(stage, slot, 1, none.as_ptr());
        }
    }

    fn set_samplers(
        &self,
        stage: ShaderStage,
        start: u32,
        n: u32,
        p: *const Option<ID3D11SamplerState>,
    ) {
        let n = n.min(gc::limits::SAMPLERS.saturating_sub(start));
        // SAFETY: the app passes `n` entries.
        let samplers = unsafe { com_slice(p, n) };
        let mut ids = [0u32; gc::limits::SAMPLERS as usize];
        for (id, s) in ids.iter_mut().zip(samplers) {
            *id = id_of!(SamplerState, s.as_ref());
        }
        let base = hold::SAMPLER + stage_slot(stage) * gc::limits::SAMPLERS as usize;
        self.bind(
            base + start as usize,
            samplers.iter().map(|s| raw(s.as_ref())),
            |r| r.set_samplers(stage, start, &ids[..samplers.len()]),
        );
    }

    // ---- state queries (*Get*): AddRef'd references from the holds, values from the
    // recorder, exactly what the app last set.

    /// The held object in `slot`, as interface `I` (a new reference).
    fn held<I: Interface>(&self, slot: usize) -> Option<I> {
        // The new reference is taken under the lock (QueryInterface only AddRefs), so a
        // concurrent rebind cannot release the object in between.
        rec(&self.gpu, |r| {
            let p = r.holds.get(slot) as *mut std::ffi::c_void;
            // SAFETY: a nonzero hold owns a reference: the object is live while we hold
            // the lock.
            unsafe { IUnknown::from_raw_borrowed(&p) }?.cast().ok()
        })
        .flatten()
    }
    /// Writes `n` held references from `base + start` into the app's array.
    fn get_range<I: Interface>(
        &self,
        base: usize,
        limit: u32,
        start: u32,
        n: u32,
        out: *mut Option<I>,
    ) {
        if out.is_null() {
            return;
        }
        // one recorder lock for the whole range (SwapDeviceContextState's capture reads
        // 128 views per stage; a lock per slot was most of a Direct2D BeginDraw's cost).
        // The references are taken under the lock; the app's array is written after it
        // (a bad out pointer must not fault while the recorder is held).
        let live = limit.saturating_sub(start).min(n) as usize;
        let got: Vec<Option<I>> = rec(&self.gpu, |r| {
            (0..live)
                .map(|i| {
                    let p = r.holds.get(base + start as usize + i) as *mut std::ffi::c_void;
                    // SAFETY: a nonzero hold owns a reference: the object is live while we
                    // hold the lock (QueryInterface only AddRefs).
                    unsafe { IUnknown::from_raw_borrowed(&p) }.and_then(|u| u.cast().ok())
                })
                .collect()
        })
        .unwrap_or_default();
        let mut got = got.into_iter();
        for i in 0..n {
            // SAFETY: the app passes `n` writable slots; each is overwritten without
            // reading (D3D11 out-array semantics: the caller owns the new references).
            unsafe { out.add(i as usize).write(got.next().flatten()) };
        }
    }
    fn get_shader<I: Interface>(&self, stage: ShaderStage, out: OutRef<I>, count: *mut u32) {
        let _ = out.write(self.held(hold::SHADER + stage_slot(stage)));
        if !count.is_null() {
            // SAFETY: optional out pointer (class instances: none).
            unsafe { *count = 0 };
        }
    }
    fn get_constant_buffers(
        &self,
        stage: ShaderStage,
        start: u32,
        n: u32,
        out: *mut Option<ID3D11Buffer>,
    ) {
        let base = hold::CB + stage_slot(stage) * gc::limits::CONSTANT_BUFFERS as usize;
        self.get_range(base, gc::limits::CONSTANT_BUFFERS, start, n, out);
    }
    fn get_shader_resources(
        &self,
        stage: ShaderStage,
        start: u32,
        n: u32,
        out: *mut Option<ID3D11ShaderResourceView>,
    ) {
        let base = hold::SRV + stage_slot(stage) * gc::limits::SHADER_RESOURCES as usize;
        self.get_range(base, gc::limits::SHADER_RESOURCES, start, n, out);
    }
    fn get_samplers(
        &self,
        stage: ShaderStage,
        start: u32,
        n: u32,
        out: *mut Option<ID3D11SamplerState>,
    ) {
        let base = hold::SAMPLER + stage_slot(stage) * gc::limits::SAMPLERS as usize;
        self.get_range(base, gc::limits::SAMPLERS, start, n, out);
    }

    // ---- geometry, hull and domain stages: state is kept (for Get* and the references
    // D3D11 holds); the executor cannot run them yet, so while one is bound the recorder
    // skips draws (geometry shaders can be created; hull/domain cannot); compute
    // is recorded.

    fn gs_set_shader(
        &self,
        s: Ref<ID3D11GeometryShader>,
        _ci: *const Option<ID3D11ClassInstance>,
        _n: u32,
    ) {
        let bound = s.as_ref().is_some();
        let id = id_of!(GeometryShader, s.as_ref());
        self.bind(
            hold::SHADER + stage_slot(ShaderStage::Geometry),
            [raw(s.as_ref())],
            |r| {
                r.set_shader(ShaderStage::Geometry, id);
                r.set_unexecuted_stage(ShaderStage::Geometry, bound && id == 0);
            },
        );
    }
    fn hs_set_shader(
        &self,
        s: Ref<ID3D11HullShader>,
        _ci: *const Option<ID3D11ClassInstance>,
        _n: u32,
    ) {
        let bound = s.as_ref().is_some();
        let id = id_of!(HullShader, s.as_ref());
        self.bind(
            hold::SHADER + stage_slot(ShaderStage::Hull),
            [raw(s.as_ref())],
            |r| {
                r.set_shader(ShaderStage::Hull, id);
                r.set_unexecuted_stage(ShaderStage::Hull, bound && id == 0);
            },
        );
    }
    fn ds_set_shader(
        &self,
        s: Ref<ID3D11DomainShader>,
        _ci: *const Option<ID3D11ClassInstance>,
        _n: u32,
    ) {
        let bound = s.as_ref().is_some();
        let id = id_of!(DomainShader, s.as_ref());
        self.bind(
            hold::SHADER + stage_slot(ShaderStage::Domain),
            [raw(s.as_ref())],
            |r| {
                r.set_shader(ShaderStage::Domain, id);
                r.set_unexecuted_stage(ShaderStage::Domain, bound && id == 0);
            },
        );
    }
    fn cs_set_shader(
        &self,
        s: Ref<ID3D11ComputeShader>,
        _ci: *const Option<ID3D11ClassInstance>,
        _n: u32,
    ) {
        let id = id_of!(ComputeShader, s.as_ref());
        self.bind(
            hold::SHADER + stage_slot(ShaderStage::Compute),
            [raw(s.as_ref())],
            |r| r.set_shader(ShaderStage::Compute, id),
        );
    }

    // ---- compute and unordered access views (protocol 1.3)

    /// Records UAV bindings of `stage` from slot `start` and holds them at `base`.
    fn set_uavs(
        &self,
        stage: ShaderStage,
        base: usize,
        start: u32,
        views: &[Option<ID3D11UnorderedAccessView>],
        counts: *const u32,
    ) {
        let n = views
            .len()
            .min(self.uav_slots().saturating_sub(start) as usize);
        let views = &views[..n];
        let mut ids = [0u32; gc::limits::UAVS as usize];
        for (id, v) in ids.iter_mut().zip(views) {
            *id = id_of!(Uav, v.as_ref());
        }
        // SAFETY: when given, the app passes one initial count per view.
        let counts = (!counts.is_null()).then(|| unsafe { std::slice::from_raw_parts(counts, n) });
        self.bind(
            base + start as usize,
            views.iter().map(|v| raw(v.as_ref())),
            |r| r.set_uavs(stage, start, &ids[..n], counts),
        );
    }
    fn cs_set_unordered_access_views(
        &self,
        start: u32,
        n: u32,
        p: *const Option<ID3D11UnorderedAccessView>,
        counts: *const u32,
    ) {
        let n = n.min(self.uav_slots().saturating_sub(start));
        // SAFETY: the app passes `n` entries.
        let views = unsafe { com_slice(p, n) };
        self.set_uavs(ShaderStage::Compute, hold::CS_UAV, start, views, counts);
    }
    fn cs_get_unordered_access_views(
        &self,
        start: u32,
        n: u32,
        out: *mut Option<ID3D11UnorderedAccessView>,
    ) {
        self.get_range(hold::CS_UAV, gc::limits::UAVS, start, n, out);
    }
    /// OMSetRenderTargetsAndUnorderedAccessViews: render targets as OMSetRenderTargets
    /// (unless KEEP), then the pixel UAV table is replaced by `n` views from slot `start`
    /// (unless KEEP); slots below `start` are the render targets' and stay unbound.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors ID3D11DeviceContext::OMSetRenderTargetsAndUnorderedAccessViews's parameter list"
    )]
    fn om_set_render_targets_and_unordered_access_views(
        &self,
        nrtv: u32,
        rtvs: *const Option<ID3D11RenderTargetView>,
        dsv: Ref<ID3D11DepthStencilView>,
        start: u32,
        n: u32,
        uavs: *const Option<ID3D11UnorderedAccessView>,
        counts: *const u32,
    ) {
        if nrtv != D3D11_KEEP_RENDER_TARGETS_AND_DEPTH_STENCIL {
            self.om_set_render_targets(nrtv, rtvs, dsv);
        }
        if n == D3D11_KEEP_UNORDERED_ACCESS_VIEWS {
            return;
        }
        let max = self.uav_slots();
        let (start, n) = (start.min(max), n.min(max.saturating_sub(start.min(max))));
        // SAFETY: the app passes `n` entries.
        let given = unsafe { com_slice(uavs, n) };
        let mut table: [Option<ID3D11UnorderedAccessView>; gc::limits::UAVS as usize] =
            Default::default();
        for (slot, v) in table[start as usize..].iter_mut().zip(given) {
            *slot = v.clone();
        }
        let mut all_counts = [u32::MAX; gc::limits::UAVS as usize];
        if !counts.is_null() {
            for i in 0..n as usize {
                // SAFETY: the app passes one count per view.
                all_counts[start as usize + i] = unsafe { *counts.add(i) };
            }
        }
        self.set_uavs(
            ShaderStage::Pixel,
            hold::PS_UAV,
            0,
            &table,
            all_counts.as_ptr(),
        );
    }
    fn om_get_render_targets_and_unordered_access_views(
        &self,
        nrtv: u32,
        rtvs: *mut Option<ID3D11RenderTargetView>,
        dsv: OutRef<ID3D11DepthStencilView>,
        start: u32,
        n: u32,
        uavs: *mut Option<ID3D11UnorderedAccessView>,
    ) {
        if !rtvs.is_null() || !dsv.is_null() {
            self.om_get_render_targets(nrtv, rtvs, dsv);
        }
        self.get_range(hold::PS_UAV, gc::limits::UAVS, start, n, uavs);
    }
    fn dispatch(&self, x: u32, y: u32, z: u32) {
        if self.skip_predicated() {
            return;
        }
        let lines = self.record_pushing(|r| {
            r.dispatch(x, y, z);
            r.take_a8_lines()
        });
        log_a8_lines(lines);
    }
    fn dispatch_indirect(&self, args: Ref<ID3D11Buffer>, offset: u32) {
        use crate::indirect::{Kind, Route, count};
        if self.skip_predicated() {
            return;
        }
        // the executor reads the group counts where they are (and clamps them); a call whose
        // arguments are not inside the buffer runs nothing, as on D3D11
        if let Err(why) = indirect_range(&args, offset, crate::indirect::DISPATCH_LEN) {
            refused_indirect(Kind::Dispatch.method(), why);
            count(Kind::Dispatch, Route::Refused);
            return;
        }
        count(
            Kind::Dispatch,
            if self.executor() {
                Route::Gpu
            } else {
                Route::Shadow
            },
        );
        let id = id_of!(Buffer, args.as_ref());
        let lines = self.record_pushing(|r| {
            r.dispatch_indirect(id, offset);
            r.take_a8_lines()
        });
        log_a8_lines(lines);
    }
    /// DrawInstancedIndirect: with an executor the GPU reads the arguments (unless
    /// `VMMATE_D3D11_GPU_INDIRECT=0`); otherwise they are read back from the buffer (a wait for the GPU work
    /// before it) and drawn as DrawInstanced ([`Self::indirect_draw_args`]).
    pub(super) fn draw_instanced_indirect(&self, args: Ref<ID3D11Buffer>, offset: u32) {
        if self.skip_predicated() {
            return;
        }
        let Some(a) = self
            .indirect_draw_args(&args, offset, crate::indirect::Kind::Draw)
            .and_then(|b| crate::indirect::Draw::parse(&b))
            .filter(|a| !a.is_empty())
        else {
            return;
        };
        self.draw_instanced(a.vertices, a.instances, a.start_vertex, a.start_instance);
    }
    /// DrawIndexedInstancedIndirect: as [`Self::draw_instanced_indirect`], drawn as
    /// DrawIndexedInstanced.
    pub(super) fn draw_indexed_instanced_indirect(&self, args: Ref<ID3D11Buffer>, offset: u32) {
        if self.skip_predicated() {
            return;
        }
        let Some(a) = self
            .indirect_draw_args(&args, offset, crate::indirect::Kind::DrawIndexed)
            .and_then(|b| crate::indirect::DrawIndexed::parse(&b))
            .filter(|a| !a.is_empty())
        else {
            return;
        };
        self.draw_indexed_instanced(
            a.indices,
            a.instances,
            a.start_index,
            a.base_vertex,
            a.start_instance,
        );
    }
    /// An indirect draw's route, counted per call ([`crate::indirect::COUNTS`]). Some(bytes):
    /// the arguments to draw directly, from the buffer's CPU shadow without an executor, or
    /// read back just those bytes after the work recorded before (a wait for the GPU: the
    /// switch is off, or a [`crate::indirect::Fallback`] applies). None: nothing more to do,
    /// because the draw was recorded for the GPU to read its arguments
    /// (the default; `VMMATE_D3D11_GPU_INDIRECT=0` turns it off; protocol 1.24), or refused, or its readback failed
    /// ([`crate::indirect::ReadbackFailure`]: replayed, rescued on the GPU route, or dropped
    /// only when neither is possible; logged once per cause).
    fn indirect_draw_args(
        &self,
        args: &Ref<ID3D11Buffer>,
        offset: u32,
        kind: crate::indirect::Kind,
    ) -> Option<Vec<u8>> {
        use crate::indirect::{Kind, Route, count};
        let what = kind.method();
        let indexed = kind == Kind::DrawIndexed;
        let r = match indirect_range(args, offset, kind.args_len()) {
            Ok(r) => r,
            Err(why) => {
                refused_indirect(what, why);
                count(kind, Route::Refused);
                return None;
            }
        };
        let buf = args.as_ref()?.cast_object_ref::<Buffer>().ok()?;
        #[cfg(test)]
        {
            executor_switch("VMMATE_D3D11_GPU_INDIRECT");
            executor_switch("VMMATE_D3D11_INDIRECT_RESCUE");
        }
        if !self.executor() {
            count(kind, Route::Shadow);
            let data = buf.data.lock().ok()?;
            return data.get(r).map(<[u8]>::to_vec);
        }
        let id = buf.id;
        let route = if crate::indirect::gpu_indirect() {
            let _prof = crate::prof::Scope::new(crate::prof::Ev::Draw);
            match self.record_pushing(|rr| {
                (!rr.stats_queries_open()).then(|| rr.draw_indirect(id, offset, indexed))
            }) {
                Some(Some(Ok(()))) => {
                    count(kind, Route::Gpu);
                    return None;
                }
                // the recorder's lock is poisoned: nothing records any more
                None => {
                    count(kind, Route::FailBroken);
                    return None;
                }
                Some(None) => {
                    static LOGGED: std::sync::Once = std::sync::Once::new();
                    LOGGED.call_once(|| {
                        log_line(&format!(
                            "{what}: arguments read back on the CPU while a pipeline-statistics query is open, VMMATE_D3D11_GPU_INDIRECT"
                        ))
                    });
                    Route::ReadbackStatistics
                }
                Some(Some(Err(f))) => {
                    static LOGGED: std::sync::atomic::AtomicU8 =
                        std::sync::atomic::AtomicU8::new(0);
                    if LOGGED.fetch_or(1 << f as u8, Ordering::Relaxed) & (1 << f as u8) == 0 {
                        log_line(&format!(
                            "{what}: arguments read back on the CPU ({}), VMMATE_D3D11_GPU_INDIRECT",
                            f.name()
                        ));
                    }
                    Route::readback(f)
                }
            }
        } else {
            Route::ReadbackOff
        };
        count(kind, route);
        // the bytes at `r` straight from the argument buffer, after the work recorded before
        // (no staging buffer and no read-ahead entry: those evicted the app's own)
        let mut v = vec![0u8; r.len()];
        let failed = rec(&self.gpu, |rr| {
            rr.read_indirect_args(id, offset, indexed, crate::indirect::rescue(), &mut v)
        });
        let outcome = match failed {
            Some(None) => return Some(v),
            Some(Some(f)) => f,
            // the recorder's lock is poisoned: nothing records any more
            None => crate::indirect::ReadbackFailure::Broken,
        };
        let route = Route::failed(outcome);
        count(kind, route);
        static LOGGED: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
        let bit = 1u16 << (route as u16);
        if LOGGED.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
            log_line(&format!(
                "{what}: reading the arguments back failed: {}",
                match outcome {
                    crate::indirect::ReadbackFailure::Chunk =>
                        "deferred list chunk spoiled, the list replays serially".to_string(),
                    crate::indirect::ReadbackFailure::Rescued =>
                        "recorded for the GPU to read the arguments instead".to_string(),
                    crate::indirect::ReadbackFailure::Broken =>
                        "the command stream is broken, nothing drawn".to_string(),
                    crate::indirect::ReadbackFailure::Lost(f) =>
                        format!("no GPU route ({}), nothing drawn", f.name()),
                    crate::indirect::ReadbackFailure::RescueOff =>
                        "VMMATE_D3D11_INDIRECT_RESCUE=0, nothing drawn".to_string(),
                }
            ));
        }
        None
    }
    fn clear_unordered_access_view_uint(
        &self,
        v: Ref<ID3D11UnorderedAccessView>,
        values: *const u32,
    ) {
        if self.skip_predicated() {
            return;
        }
        if values.is_null() {
            return;
        }
        let (id, a8) = uav_clear_target(v.as_ref());
        // SAFETY: ClearUnorderedAccessViewUint takes 4 values.
        let vals = unsafe { [*values, *values.add(1), *values.add(2), *values.add(3)] };
        let vals = if a8 {
            crate::format::a8_clear(vals)
        } else {
            vals
        };
        self.record_pushing(|r| r.clear_uav(id, false, vals));
    }
    fn clear_unordered_access_view_float(
        &self,
        v: Ref<ID3D11UnorderedAccessView>,
        values: *const f32,
    ) {
        if self.skip_predicated() {
            return;
        }
        if values.is_null() {
            return;
        }
        let (id, a8) = uav_clear_target(v.as_ref());
        // SAFETY: ClearUnorderedAccessViewFloat takes 4 values.
        let vals = unsafe { [*values, *values.add(1), *values.add(2), *values.add(3)] };
        let vals = if a8 {
            crate::format::a8_clear(vals)
        } else {
            vals
        };
        self.record_pushing(|r| r.clear_uav(id, true, vals.map(f32::to_bits)));
    }
    fn copy_structure_count(
        &self,
        dst: Ref<ID3D11Buffer>,
        offset: u32,
        v: Ref<ID3D11UnorderedAccessView>,
    ) {
        let buf = dst.as_ref();
        let (dst, view) = (id_of!(Buffer, buf), id_of!(Uav, v.as_ref()));
        self.record_pushing(|r| r.copy_structure_count(dst, offset, view));
        // the destination is rarely UAV/SO-bound (not in `uav_writes`): a Map of it reads
        // the count back
        if let Some(b) = buf {
            let res: &ID3D11Resource = b.into();
            self.gpu_wrote_default_buffer(&resource_info(res));
        }
    }
    fn vs_get_shader(
        &self,
        out: OutRef<ID3D11VertexShader>,
        _ci: OutRef<ID3D11ClassInstance>,
        n: *mut u32,
    ) {
        self.get_shader(ShaderStage::Vertex, out, n)
    }
    fn ps_get_shader(
        &self,
        out: OutRef<ID3D11PixelShader>,
        _ci: OutRef<ID3D11ClassInstance>,
        n: *mut u32,
    ) {
        self.get_shader(ShaderStage::Pixel, out, n)
    }
    fn gs_get_shader(
        &self,
        out: OutRef<ID3D11GeometryShader>,
        _ci: OutRef<ID3D11ClassInstance>,
        n: *mut u32,
    ) {
        self.get_shader(ShaderStage::Geometry, out, n)
    }
    fn hs_get_shader(
        &self,
        out: OutRef<ID3D11HullShader>,
        _ci: OutRef<ID3D11ClassInstance>,
        n: *mut u32,
    ) {
        self.get_shader(ShaderStage::Hull, out, n)
    }
    fn ds_get_shader(
        &self,
        out: OutRef<ID3D11DomainShader>,
        _ci: OutRef<ID3D11ClassInstance>,
        n: *mut u32,
    ) {
        self.get_shader(ShaderStage::Domain, out, n)
    }
    fn cs_get_shader(
        &self,
        out: OutRef<ID3D11ComputeShader>,
        _ci: OutRef<ID3D11ClassInstance>,
        n: *mut u32,
    ) {
        self.get_shader(ShaderStage::Compute, out, n)
    }

    // ---- rasterizer

    fn rs_set_viewports(&self, n: u32, v: *const D3D11_VIEWPORT) {
        let n = if v.is_null() {
            0
        } else {
            n.min(gc::limits::VIEWPORTS) as usize
        };
        let mut vps = [gc::Viewport::default(); gc::limits::VIEWPORTS as usize];
        for (i, out) in vps.iter_mut().enumerate().take(n) {
            // SAFETY: the app passes `n` viewports.
            let s = unsafe { &*v.add(i) };
            *out = gc::Viewport {
                x: s.TopLeftX,
                y: s.TopLeftY,
                width: s.Width,
                height: s.Height,
                min_depth: s.MinDepth,
                max_depth: s.MaxDepth,
            };
        }
        self.record(|r| r.set_viewports(&vps[..n]));
    }
    fn rs_set_scissor_rects(&self, n: u32, rects: *const RECT) {
        let n = if rects.is_null() {
            0
        } else {
            n.min(gc::limits::VIEWPORTS) as usize
        };
        let mut out = [gc::Rect::default(); gc::limits::VIEWPORTS as usize];
        for (i, o) in out.iter_mut().enumerate().take(n) {
            // SAFETY: the app passes `n` rects.
            let s = unsafe { &*rects.add(i) };
            *o = gc::Rect {
                left: s.left,
                top: s.top,
                right: s.right,
                bottom: s.bottom,
            };
        }
        self.record(|r| r.set_scissors(&out[..n]));
    }
    fn rs_set_state(&self, s: Ref<ID3D11RasterizerState>) {
        let id = id_of!(RasterizerState, s.as_ref());
        self.bind(hold::RAST, [raw(s.as_ref())], |r| {
            r.set_rasterizer_state(id)
        });
    }

    // ---- output merger

    fn om_set_render_targets(
        &self,
        n: u32,
        views: *const Option<ID3D11RenderTargetView>,
        dsv: Ref<ID3D11DepthStencilView>,
    ) {
        let n = n.min(gc::limits::RENDER_TARGETS);
        // SAFETY: the app passes `n` view slots.
        let views = unsafe { com_slice(views, n) };
        let screened;
        let (views, dsv) = if viewguard::on() {
            let views = match viewguard::screen("OMSetRenderTargets RTV", views) {
                Some(s) => {
                    screened = s;
                    &screened[..]
                }
                None => views,
            };
            let p = dsv.as_ref().map_or(0, |d| d.as_raw() as usize);
            let dsv = if viewguard::keep_one("OMSetRenderTargets DSV", p) {
                dsv
            } else {
                Ref::default()
            };
            (views, dsv)
        } else {
            (views, dsv)
        };
        let mut targets = [Target::default(); gc::limits::RENDER_TARGETS as usize];
        for (t, v) in targets.iter_mut().zip(views) {
            if let Some(rtv) = v.as_ref().and_then(|v| v.cast_object_ref::<Rtv>().ok()) {
                *t = Target {
                    view: rtv.id,
                    format: rtv.desc.Format.0 as u32,
                    samples: rtv.samples,
                };
            }
        }
        let depth = dsv
            .as_ref()
            .and_then(|d| d.cast_object_ref::<Dsv>().ok())
            .map(|d| Target {
                view: d.id,
                format: d.desc.Format.0 as u32,
                samples: d.samples,
            });
        self.record(|r| r.set_render_targets(&targets[..views.len()], depth));
        if let Ok(mut r) = self.rtvs.lock() {
            let new: Vec<_> = views
                .iter()
                .map(|v| v.as_ref().map(refs::context_hold_of))
                .collect();
            let old = std::mem::replace(&mut *r, new);
            drop(r);
            drop_context_refs(old);
        }
        let rtvs = (0..gc::limits::RENDER_TARGETS as usize)
            .map(|i| raw(views.get(i).and_then(Option::as_ref)));
        self.hold(hold::RTV, rtvs.chain([raw(dsv.as_ref())]));
        let mut outputs: Vec<Sub> = views
            .iter()
            .flatten()
            .filter_map(|v| v.cast_object_ref::<Rtv>().ok().map(|r| r.sub()))
            .collect();
        if let Some(sub) = dsv
            .as_ref()
            .and_then(|d| d.cast_object_ref::<Dsv>().ok())
            .map(|d| d.sub())
            .filter(|s| s.planes != 0)
        {
            outputs.push(sub);
        }
        if let Ok(mut o) = self.outputs.lock() {
            *o = outputs;
        }
        self.unbind_hazards();
    }
    fn om_get_render_targets(
        &self,
        n: u32,
        views: *mut Option<ID3D11RenderTargetView>,
        dsv: OutRef<ID3D11DepthStencilView>,
    ) {
        if let (false, Ok(r)) = (views.is_null(), self.rtvs.lock()) {
            for i in 0..n as usize {
                // SAFETY: the app passes `n` writable slots.
                unsafe { views.add(i).write(r.get(i).cloned().flatten()) };
            }
        }
        let _ = dsv.write(self.held(hold::DSV));
    }
    fn om_set_blend_state(&self, b: Ref<ID3D11BlendState>, factor: *const f32, mask: u32) {
        let id = id_of!(BlendState, b.as_ref());
        let f = if factor.is_null() {
            [1.0; 4]
        } else {
            // SAFETY: OMSetBlendState takes 4 floats.
            unsafe { [*factor, *factor.add(1), *factor.add(2), *factor.add(3)] }
        };
        self.bind(hold::BLEND, [raw(b.as_ref())], |r| {
            r.set_blend_state(id, f, mask)
        });
    }
    fn om_set_depth_stencil_state(&self, d: Ref<ID3D11DepthStencilState>, stencil_ref: u32) {
        let id = id_of!(DepthStencilState, d.as_ref());
        self.bind(hold::DEPTH, [raw(d.as_ref())], |r| {
            r.set_depth_stencil_state(id, stencil_ref)
        });
    }

    // ---- state queries: input assembler, rasterizer, output merger

    fn ia_get_input_layout(&self, out: OutRef<ID3D11InputLayout>) {
        let _ = out.write(self.held(hold::LAYOUT));
    }
    fn ia_get_vertex_buffers(
        &self,
        start: u32,
        n: u32,
        bufs: OutRef<ID3D11Buffer>,
        strides: *mut u32,
        offsets: *mut u32,
    ) {
        // SAFETY: OutRef is a transparent `*mut` to the interface ABI, i.e. the app's
        // array of `n` buffer pointers (windows-rs metadata types it as one out param).
        let bufs: *mut Option<ID3D11Buffer> = unsafe { std::mem::transmute(bufs) };
        let limit = gc::limits::VERTEX_BUFFERS;
        self.get_range(hold::VB, limit, start, n, bufs);
        let vbs = self
            .record(|r| r.vertex_buffers().to_vec())
            .unwrap_or_default();
        for i in 0..n as usize {
            let vb = vbs.get(start as usize + i).copied().unwrap_or_default();
            // SAFETY: optional arrays of `n` entries from the app.
            unsafe {
                if !strides.is_null() {
                    *strides.add(i) = vb.stride;
                }
                if !offsets.is_null() {
                    *offsets.add(i) = vb.offset;
                }
            }
        }
    }
    fn ia_get_index_buffer(
        &self,
        buf: OutRef<ID3D11Buffer>,
        format: *mut DXGI_FORMAT,
        offset: *mut u32,
    ) {
        let _ = buf.write(self.held(hold::IB));
        let (_, f, o) = self.record(|r| r.index_buffer()).unwrap_or_default();
        // SAFETY: optional out pointers.
        unsafe {
            if !format.is_null() {
                *format = DXGI_FORMAT(f as i32);
            }
            if !offset.is_null() {
                *offset = o;
            }
        }
    }
    fn ia_get_primitive_topology(&self, t: *mut D3D_PRIMITIVE_TOPOLOGY) {
        if !t.is_null() {
            let v = self.record(|r| r.topology()).unwrap_or(0);
            // SAFETY: out pointer per API.
            unsafe { *t = D3D_PRIMITIVE_TOPOLOGY(v as i32) };
        }
    }
    fn rs_get_state(&self, out: OutRef<ID3D11RasterizerState>) {
        let _ = out.write(self.held(hold::RAST));
    }
    /// RSGetViewports / RSGetScissorRects semantics (as Wine): a null array returns the
    /// count; otherwise `*count` entries are written, zero past the bound ones, and
    /// `*count` becomes the number written from bound ones (min of both: Wine's d3d11
    /// test_device_context_state checks 0 for a cleared state).
    fn get_counted<T: Copy + Default, W>(
        &self,
        count: *mut u32,
        out: *mut T,
        have: &[W],
        conv: impl Fn(&W) -> T,
    ) {
        if count.is_null() {
            return;
        }
        // SAFETY: `count` non-null; `out`, when non-null, holds `*count` entries.
        unsafe {
            if out.is_null() {
                *count = have.len() as u32;
                return;
            }
            for i in 0..*count as usize {
                *out.add(i) = have.get(i).map_or_else(T::default, &conv);
            }
            *count = (*count).min(have.len() as u32);
        }
    }
    fn rs_get_viewports(&self, count: *mut u32, out: *mut D3D11_VIEWPORT) {
        let vps = self.record(|r| r.viewports().to_vec()).unwrap_or_default();
        self.get_counted(count, out, &vps, |v| D3D11_VIEWPORT {
            TopLeftX: v.x,
            TopLeftY: v.y,
            Width: v.width,
            Height: v.height,
            MinDepth: v.min_depth,
            MaxDepth: v.max_depth,
        });
    }
    fn rs_get_scissor_rects(&self, count: *mut u32, out: *mut RECT) {
        let rects = self.record(|r| r.scissors().to_vec()).unwrap_or_default();
        self.get_counted(count, out, &rects, |s| RECT {
            left: s.left,
            top: s.top,
            right: s.right,
            bottom: s.bottom,
        });
    }
    fn om_get_blend_state(&self, out: OutRef<ID3D11BlendState>, factor: *mut f32, mask: *mut u32) {
        let _ = out.write(self.held(hold::BLEND));
        let (_, f, m) = self
            .record(|r| r.blend_state())
            .unwrap_or((0, [1.0; 4], u32::MAX));
        // SAFETY: optional out pointers (4 floats for the factor).
        unsafe {
            if !factor.is_null() {
                std::ptr::copy_nonoverlapping(f.as_ptr(), factor, 4);
            }
            if !mask.is_null() {
                *mask = m;
            }
        }
    }
    fn om_get_depth_stencil_state(
        &self,
        out: OutRef<ID3D11DepthStencilState>,
        stencil_ref: *mut u32,
    ) {
        let _ = out.write(self.held(hold::DEPTH));
        if !stencil_ref.is_null() {
            let (_, v) = self.record(|r| r.depth_stencil_state()).unwrap_or_default();
            // SAFETY: optional out pointer.
            unsafe { *stencil_ref = v };
        }
    }

    // ---- clears and draws

    fn clear_render_target_view(&self, view: Ref<ID3D11RenderTargetView>, rgba: *const f32) {
        if self.skip_predicated() {
            return;
        }
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Clear);
        let (Ok(view), false) = (view.ok(), rgba.is_null()) else {
            return;
        };
        let Ok(rtv) = view.cast_object_ref::<Rtv>() else {
            return;
        };
        // SAFETY: ClearRenderTargetView takes 4 floats.
        let c = unsafe { [*rgba, *rgba.add(1), *rgba.add(2), *rgba.add(3)] };
        // a buffer view of A8 stays A8 (only textures are stored as R8): the colour as given
        let c = if rtv.desc.ViewDimension != D3D11_RTV_DIMENSION_BUFFER
            && a8_stored_as_r8(rtv.desc.Format)
        {
            crate::format::a8_clear(c)
        } else {
            c
        };
        self.record_pushing(|r| r.clear_render_target(rtv.id, c));
        // M1: the CPU shadow is only presented/read back while no executor runs; with
        // the executor the GPU owns the pixels (and draws never update the shadow), so
        // filling it was pure waste: ~35 points of OBS's idle CPU.
        if device_gpu(&self.device).is_ok_and(|(_, executor)| executor) {
            return;
        }
        let Some(t) = rtv.resource.texture2d() else {
            return;
        };
        let texel = pack(rtv.desc.Format, c);
        if texel.is_empty() {
            return;
        }
        if let Ok(mut d) = t.data.lock() {
            crate::format::fill_repeating(&mut d, &texel);
        }
    }
    fn clear_depth_stencil_view(
        &self,
        view: Ref<ID3D11DepthStencilView>,
        flags: u32,
        depth: f32,
        stencil: u8,
    ) {
        if self.skip_predicated() {
            return;
        }
        let id = id_of!(Dsv, view.as_ref());
        self.record_pushing(|r| r.clear_depth_stencil(id, flags, depth, stencil));
    }
    fn draw(&self, count: u32, start: u32) {
        if self.skip_predicated() {
            return;
        }
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Draw);
        self.record_pushing(|r| r.draw(count, 1, start, 0));
    }
    /// DrawAuto: the vertices stream output wrote to the buffer at vertex buffer slot 0
    /// (counted by the executor, protocol 1.7).
    fn draw_auto(&self) {
        if self.skip_predicated() {
            return;
        }
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Draw);
        self.record_pushing(|r| r.draw_auto());
    }
    fn draw_instanced(&self, count: u32, instances: u32, start: u32, start_instance: u32) {
        if self.skip_predicated() {
            return;
        }
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Draw);
        self.record_pushing(|r| r.draw(count, instances, start, start_instance));
    }
    fn draw_indexed(&self, count: u32, start: u32, base: i32) {
        if self.skip_predicated() {
            return;
        }
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Draw);
        self.record_pushing(|r| r.draw_indexed(count, 1, start, base, 0));
    }
    fn draw_indexed_instanced(
        &self,
        count: u32,
        instances: u32,
        start: u32,
        base: i32,
        start_instance: u32,
    ) {
        if self.skip_predicated() {
            return;
        }
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Draw);
        self.record_pushing(|r| r.draw_indexed(count, instances, start, base, start_instance));
    }

    // ---- copies, transfers and updates
    //
    // Each records the GPU command (protocol 1.1 transfers) and keeps M1's CPU shadow
    // (subresource 0) in step, which is what the CPU present path and Map read without an
    // executor.

    /// A GPU executor consumes this device's ring.
    fn executor(&self) -> bool {
        device_gpu(&self.device).is_ok_and(|(_, e)| e)
    }

    /// A GPU command wrote mappable default buffer `info` (MapOnDefaultBuffers, any CPU
    /// access): its next Map reads it back (a readback issued earlier for a
    /// Map(DO_NOT_WAIT) holds what was there before). Other resources: nothing.
    fn gpu_wrote_default_buffer(&self, info: &ResInfo) {
        if info.usage != D3D11_USAGE_DEFAULT.0 as u32
            || info.dim != D3D11_RESOURCE_DIMENSION_BUFFER
            || !info.mappable
            || !self.executor()
        {
            return;
        }
        if let Ok(mut ra) = self.ahead.lock() {
            ra.gpu_dirty.mark([(info.id, 0)]);
            ra.issued.remove(&info.id);
        }
    }

    /// `VMMATE_D3D11_RETIRE2`: a copy into mappable `dst`'s subresource 0 came from a source
    /// without a CPU shadow (`bytes`: the source's shadow), so `dst`'s shadow lacks what the
    /// GPU copied: its next Map(WRITE) reads it back (`crate::retire2::write_map_checks_copies`).
    fn copied_without_shadow(&self, dst: &ResInfo, bytes: &[u8]) {
        if !bytes.is_empty() || !crate::retire2::on() {
            return;
        }
        if let Ok(mut ra) = self.ahead.lock() {
            ra.gpu_dirty.mark([(dst.id, 0)]);
        }
    }

    /// After a copy into `res`: issues the readback of each of `subs` that is
    /// CPU-readable (see [`ReadAhead`]); a mappable default buffer (also write-only) is
    /// marked GPU-written instead.
    fn read_ahead(&self, res: &ID3D11Resource, subs: std::ops::Range<u32>) {
        let info = resource_info(res);
        // default buffers (MapOnDefaultBuffers) read back at Map (sync_default_buffer)
        if info.usage == D3D11_USAGE_DEFAULT.0 as u32 && info.dim == D3D11_RESOURCE_DIMENSION_BUFFER
        {
            return self.gpu_wrote_default_buffer(&info);
        }
        if !info.cpu_read || !self.executor() {
            return;
        }
        let Ok(mut ra) = self.ahead.lock() else {
            return;
        };
        ra.gpu_dirty.mark(subs.clone().map(|s| (info.id, s)));
        if ra.off {
            return;
        }
        for sub in subs {
            let (rg, buffer) = match info.shape {
                Some(shape) => {
                    if sub >= shape.subresources() {
                        return;
                    }
                    let g = shape.sub(sub);
                    let rg = Region {
                        resource: info.id,
                        subresource: sub,
                        extent: g.extent,
                        row_bytes: g.row_bytes,
                        rows: g.rows,
                        slices: g.slices,
                        block: g.block,
                    };
                    (rg, false)
                }
                None => {
                    let Ok(b) = res.cast_object_ref::<Buffer>() else {
                        return;
                    };
                    let w = b.desc.ByteWidth;
                    let rg = Region {
                        resource: info.id,
                        subresource: 0,
                        extent: gc::Box3 {
                            right: w,
                            bottom: 1,
                            back: 1,
                            ..Default::default()
                        },
                        row_bytes: w as usize,
                        rows: 1,
                        slices: 1,
                        block: 1,
                    };
                    (rg, true)
                }
            };
            if !self.ahead_region(&mut ra, (info.id, sub), &rg, buffer) {
                return; // an executor without 1.5: Map reads back as before
            }
        }
    }

    /// Issues the readback of `rg` ahead into memory of its own, as entry `key` (see
    /// [`ReadAhead`]). False: the executor has no read-ahead (protocol < 1.5).
    fn ahead_region(&self, ra: &mut ReadAhead, key: (u32, u32), rg: &Region, buffer: bool) -> bool {
        let need = rg.row_bytes * rg.rows * rg.slices;
        if need == 0 || need > READ_AHEAD_MAX {
            return true;
        }
        ra.clock += 1;
        let clock = ra.clock;
        // Reuse the entry's memory once nothing will write it any more.
        let old = ra.entries.remove(&key);
        let done = self.record(|r| r.completed_fence()).unwrap_or(0);
        let (mem, stale) = match old {
            Some(a) if a.mem.len() >= need && a.fence <= done => (Some(a.mem), None),
            Some(a) => (None, Some(a.mem)),
            None => (None, None),
        };
        let mem = match mem {
            Some(m) => m,
            None => match virtual_alloc(need.next_multiple_of(gc::BUFFER_MEMORY_ALIGN as usize)) {
                Some(m) => m,
                None => {
                    // the GPU may still write the old entry's memory: freed after its fence
                    if let Some(m) = stale {
                        self.record(|r| r.retire_memory(m));
                    }
                    return true;
                }
            },
        };
        let fence = self
            .record(|r| {
                if let Some(m) = stale {
                    r.retire_memory(m);
                }
                r.readback_ahead(rg, buffer, &mem)
            })
            .flatten();
        let Some(fence) = fence else {
            return false;
        };
        let held = crate::retire2::Held::new(&[(crate::retire2::Kind::Ahead, mem.len() as u64)]);
        ra.entries.insert(
            key,
            Ahead {
                mem,
                fence,
                row_bytes: rg.row_bytes,
                rows: rg.rows,
                slices: rg.slices,
                used: clock,
                _held: held,
            },
        );
        // least recently used first: past the count, or (RETIRE2) past the byte budget
        let retire2 = crate::retire2::on();
        let mut gone = Vec::new();
        while crate::retire2::ahead_evict(
            retire2,
            ra.entries.len(),
            ra.entries.values().map(|a| a.mem.len()).sum(),
            READ_AHEAD_ENTRIES,
        ) && let Some(&k) = ra
            .entries
            .iter()
            .filter(|(k, _)| **k != key)
            .min_by_key(|(_, a)| a.used)
            .map(|(k, _)| k)
            && let Some(a) = ra.entries.remove(&k)
        {
            gone.push(a.mem);
            if !retire2 {
                break; // main: one entry per insert
            }
        }
        if !gone.is_empty() {
            self.record(|r| {
                for m in gone {
                    r.retire_memory(m);
                }
            });
        }
        true
    }

    /// The app wrote `keys` from the CPU (Unmap after a Map with write access, or
    /// UpdateSubresource): readbacks issued ahead for them would bring back what the GPU held
    /// before the write, over it, so they are dropped (memory retired after its fence).
    /// `uploaded`: the shadow was just uploaded whole (Unmap), so the GPU holds what it holds;
    /// otherwise (UpdateSubresource, which may also be ignored) the subresources stay marked
    /// GPU-written, and the next Map reads them back synchronously.
    fn drop_ahead(&self, keys: &[(u32, u32)], uploaded: bool) {
        let Ok(mut ra) = self.ahead.lock() else {
            return;
        };
        let mut gone = Vec::new();
        for k in keys {
            if uploaded {
                ra.gpu_dirty.clean(*k);
            }
            if let Some(a) = ra.entries.remove(k) {
                gone.push(a.mem);
            }
        }
        drop(ra);
        if !gone.is_empty() {
            self.record(|r| {
                for m in gone {
                    r.retire_memory(m);
                }
            });
        }
    }

    /// Whether this context's device was removed: what is not done yet may never be.
    pub(crate) fn device_removed(&self) -> bool {
        self.device
            .cast_object_ref::<Device>()
            .is_ok_and(|d| d.removed())
    }

    /// Whether the readback issued ahead for `key` is done: None when none is pending.
    fn ahead_ready(&self, key: (u32, u32)) -> Option<bool> {
        let fence = self
            .ahead
            .lock()
            .ok()?
            .entries
            .get(&key)
            .filter(|a| a.fence != 0)?
            .fence;
        Some(self.record(|r| r.poll_completed(fence)).unwrap_or(true))
    }

    /// Map(READ) of a subresource whose readback was issued ahead: waits for it (unless
    /// `no_wait`: `Err` while the GPU is not there yet) and copies it into `dst` (rows
    /// `pitch` apart, slices `slice` apart). `Ok(false)`: nothing issued ahead.
    fn take_ahead(
        &self,
        id: u32,
        sub: u32,
        no_wait: bool,
        dst: impl FnOnce(&mut dyn FnMut(&mut [u8], usize, usize)),
    ) -> Result<bool> {
        let Ok(mut ra) = self.ahead.lock() else {
            return Ok(false);
        };
        let Some(a) = ra.entries.get_mut(&(id, sub)).filter(|a| a.fence != 0) else {
            return Ok(false);
        };
        let fence = a.fence;
        let (ready, busy) = self
            .record(|r| {
                (
                    r.poll_completed(fence),
                    r.completed_fence() < r.submitted_fence(),
                )
            })
            .unwrap_or((true, false));
        if no_wait && !ready {
            if self.device_removed() {
                return Err(DXGI_ERROR_DEVICE_REMOVED.into());
            }
            return Err(DXGI_ERROR_WAS_STILL_DRAWING.into());
        }
        if ready && busy {
            crate::prof::done(crate::prof::Ev::RbOverlap, crate::prof::start(), 0);
        }
        crate::prof::done(
            if ready {
                crate::prof::Ev::AheadReady
            } else {
                crate::prof::Ev::AheadWait
            },
            crate::prof::start(),
            0,
        );
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Readback);
        // a read-ahead the GPU has not finished yet is a synchronous readback after all
        let _rb = (!ready).then(|| crate::bstats::Readback::start(crate::bstats::col::RB_MAP));
        if !self.wait_fence(fence, crate::bstats::col::FW_RB_NS) {
            return Ok(false); // the GPU did not complete: read back the slow way
        }
        a.fence = 0;
        let (row, rows, slices) = (a.row_bytes, a.rows, a.slices);
        let src = &a.mem.as_slice()[..row * rows * slices];
        dst(&mut |d: &mut [u8], pitch: usize, slice: usize| {
            for z in 0..slices {
                for r in 0..rows {
                    let s = (z * rows + r) * row;
                    let o = z * slice + r * pitch;
                    if let (Some(out), Some(from)) = (d.get_mut(o..o + row), src.get(s..s + row)) {
                        out.copy_from_slice(from);
                    }
                }
            }
        });
        Ok(true)
    }
    /// D3D11's copy rules: same resource kind, a writable destination, compatible formats.
    fn copy_ok(&self, d: &ResInfo, s: &ResInfo) -> bool {
        d.dim == s.dim && self.copy_region_ok(d, s)
    }
    /// CopySubresourceRegion also copies between textures of different dimensions (a 1D
    /// row into a 2D texture, a 2D slice into a 3D texture's depth slice: d3d11
    /// test_copy_subresource_region_1d/_3d); buffers only to buffers.
    fn copy_region_ok(&self, d: &ResInfo, s: &ResInfo) -> bool {
        let level = self
            .device
            .cast_object_ref::<Device>()
            .map_or(0xb000, |dev| dev.level.0 as u32);
        let buffer = |i: &ResInfo| i.dim == D3D11_RESOURCE_DIMENSION_BUFFER;
        buffer(d) == buffer(s)
            && d.usage != crate::resdesc::USAGE_IMMUTABLE
            && d.samples == s.samples
            && (d.dim == D3D11_RESOURCE_DIMENSION_BUFFER
                || crate::resdesc::copy_formats_ok(s.format.0 as u32, d.format.0 as u32, level))
    }
    fn copy_resource(&self, dst: Ref<ID3D11Resource>, src: Ref<ID3D11Resource>) {
        let _prof = crate::prof::Scope::new(crate::prof::Ev::CopyResource);
        let (Ok(dst), Ok(src)) = (dst.ok(), src.ok()) else {
            return;
        };
        let (di, si) = (resource_info(dst), resource_info(src));
        if di.chroma != 0 || si.chroma != 0 {
            return self.planar_copy_resource(dst, src);
        }
        if !self.copy_ok(&di, &si) {
            return; // D3D11 drops invalid copies
        }
        let s = si.id;
        self.record_pushing(|r| r.copy_resource(di.id, s));
        // a write-only mappable default buffer too: its shadow is stale now
        // (a default texture with CPU access reads back at Map instead: no read-ahead)
        let default_tex = default_texture(&di);
        if (di.cpu_read || di.mappable) && !default_tex {
            let subs = di.shape.map_or(1, |s| s.subresources());
            self.read_ahead(dst, 0..subs);
        }
        // With the executor the GPU holds the result; only a CPU-mappable destination's
        // shadow is read again (what a Map(WRITE) preserves). Copying a whole texture's
        // shadow per call is slow for large ones.
        if (!di.mappable || default_tex) && self.executor() {
            return;
        }
        let Some(bytes) = with_resource(src, |d, _, _, _| d.clone()) else {
            return;
        };
        self.copied_without_shadow(&di, &bytes);
        with_resource(dst, |d, _, _, _| {
            let n = d.len().min(bytes.len());
            d[..n].copy_from_slice(&bytes[..n]);
        });
    }
    fn copy_subresource_region(
        &self,
        dst: Ref<ID3D11Resource>,
        ds: u32,
        x: u32,
        y: u32,
        z: u32,
        src: Ref<ID3D11Resource>,
        ss: u32,
        bx: *const D3D11_BOX,
    ) {
        let _prof = crate::prof::Scope::new(crate::prof::Ev::CopyRegion);
        let (Ok(dst), Ok(src)) = (dst.ok(), src.ok()) else {
            return;
        };
        // SAFETY: optional box per API.
        let src_box = unsafe { bx.as_ref() }.map(wire_box);
        let (di, si) = (resource_info(dst), resource_info(src));
        if di.chroma != 0 || si.chroma != 0 {
            if z != 0 {
                return; // a 2D destination: z must be 0
            }
            // SAFETY: optional box per API.
            let b = unsafe { bx.as_ref() }.copied();
            return self.planar_copy_region(dst, ds, x, y, src, ss, b);
        }
        if !self.copy_region_ok(&di, &si) {
            return;
        }
        // D3D11 drops a copy whose box is not inside the source subresource
        // SAFETY: optional box per API.
        if let Some(b) = unsafe { bx.as_ref() }
            && !box_in_source(&si, ss, b)
        {
            return;
        }
        let s = si.id;
        self.record_pushing(|r| r.copy_subresource_region(di.id, ds, [x, y, z], s, ss, src_box));
        // a write-only mappable default buffer too: its shadow is stale now
        let default_tex = default_texture(&di);
        if (di.cpu_read || di.mappable) && !default_tex {
            self.read_ahead(dst, ds..ds + 1);
        }
        // As CopyResource: GPU-only destinations need no CPU shadow with the executor.
        if ds != 0 || ss != 0 || ((!di.mappable || default_tex) && self.executor()) {
            return; // the CPU shadows hold subresource 0 only
        }
        let buffers = di.dim == D3D11_RESOURCE_DIMENSION_BUFFER;
        let (Ok(s), Ok(d)) = (
            src.cast_object_ref::<Texture2D>(),
            dst.cast_object_ref::<Texture2D>(),
        ) else {
            if !buffers {
                // 1D and 3D shadows (and copies between dimensions): the executor holds
                // the result and a CPU read reads it back (read_ahead above); the shadow is
                // not updated texel by texel here
                return;
            }
            // buffers: byte ranges, the box clamped to both buffers
            // SAFETY: optional box per API.
            let b = unsafe { bx.as_ref() };
            let Some(bytes) = with_resource(src, |d, _, _, _| d.clone()) else {
                return;
            };
            self.copied_without_shadow(&di, &bytes);
            let (l, r) = b.map_or((0, bytes.len()), |b| (b.left as usize, b.right as usize));
            let l = l.min(bytes.len());
            with_resource(dst, |d, _, _, _| {
                let x = (x as usize).min(d.len());
                let n = r
                    .saturating_sub(l)
                    .min(d.len().saturating_sub(x))
                    .min(bytes.len() - l);
                d[x..x + n].copy_from_slice(&bytes[l..l + n]);
            });
            return;
        };
        let bpp = format_info(s.desc.Format).0 as usize;
        // SAFETY: optional box per API.
        let b = unsafe { bx.as_ref() }.copied().unwrap_or(D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: s.desc.Width,
            bottom: s.desc.Height,
            back: 1,
        });
        let src_data = s.data.lock().map(|g| g.clone()).unwrap_or_default();
        self.copied_without_shadow(&di, &src_data);
        if let Ok(mut out) = d.data.lock() {
            for row in 0..b.bottom.saturating_sub(b.top) as usize {
                let sy = b.top as usize + row;
                let dy = y as usize + row;
                let w = (b.right.saturating_sub(b.left) as usize)
                    .min((d.desc.Width.saturating_sub(x)) as usize)
                    * bpp;
                let so = sy * s.pitch as usize + b.left as usize * bpp;
                let dof = dy * d.pitch as usize + x as usize * bpp;
                if so + w <= src_data.len() && dof + w <= out.len() {
                    out[dof..dof + w].copy_from_slice(&src_data[so..so + w]);
                }
            }
        }
    }
    fn resolve_subresource(
        &self,
        dst: Ref<ID3D11Resource>,
        ds: u32,
        src: Ref<ID3D11Resource>,
        ss: u32,
        format: DXGI_FORMAT,
    ) {
        let (Ok(dst), Ok(src)) = (dst.ok(), src.ok()) else {
            return;
        };
        let _prof = crate::prof::Scope::new(crate::prof::Ev::CopyResource);
        let di = resource_info(dst);
        let (d, s) = (di.id, resource_info(src).id);
        self.record_pushing(|r| r.resolve_subresource(d, ds, s, ss, format.0 as u32));
        let default_tex = default_texture(&di);
        if di.cpu_read && !default_tex {
            self.read_ahead(dst, ds..ds + 1);
        }
        // As CopyResource: with the executor only a CPU-mappable destination's shadow is
        // kept (copying a 1280x720 RGBA16F shadow per resolve cost Godot ~3.4 ms a frame).
        if ds != 0 || ss != 0 || ((!di.mappable || default_tex) && self.executor()) {
            return;
        }
        // CPU shadows are single-sampled: the resolve is a copy there.
        let Some(bytes) = with_resource(src, |d, _, _, _| d.clone()) else {
            return;
        };
        with_resource(dst, |d, _, _, _| {
            let n = d.len().min(bytes.len());
            d[..n].copy_from_slice(&bytes[..n]);
        });
    }
    /// GenerateMips: only for resources created with D3D11_RESOURCE_MISC_GENERATE_MIPS
    /// viewed in a format that supports it (D3D11 does nothing otherwise).
    fn generate_mips(&self, view: Ref<ID3D11ShaderResourceView>) {
        let Some(srv) = view.as_ref().and_then(|v| v.cast_object_ref::<Srv>().ok()) else {
            return;
        };
        let autogen = crate::format::format_support(srv.desc.Format.0 as u32) & 0x2000 != 0; // MIP_AUTOGEN
        if srv.resource.misc_flags() & D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32 == 0 || !autogen {
            return;
        }
        let id = srv.id;
        self.record_pushing(|r| r.generate_mips(id));
    }
    fn update_subresource(
        &self,
        dst: Ref<ID3D11Resource>,
        sub: u32,
        bx: *const D3D11_BOX,
        src: *const c_void,
        src_pitch: u32,
        src_depth_pitch: u32,
    ) {
        let _prof = crate::prof::Scope::new(crate::prof::Ev::UpdateSubresource);
        let (Ok(dst), false) = (dst.ok(), src.is_null()) else {
            return;
        };
        // SAFETY: optional box per API.
        let b = unsafe { bx.as_ref() }.copied();
        let info = resource_info(dst);
        if info.chroma != 0 {
            return self.planar_update(dst, sub, b, src, src_pitch);
        }
        // a CPU-readable resource: a readback issued ahead at an earlier copy must not bring
        // back what this update replaces; dropped, and the next Map reads back (only such
        // resources have read-aheads: no lock taken on the common path)
        if info.cpu_read || info.mappable {
            self.drop_ahead(&[(info.id, sub)], false);
        }
        if let Some(shape) = info.shape {
            // GPU: the box (or whole subresource), rows and slices tightly packed.
            if sub >= shape.subresources() {
                return; // D3D11: an invalid subresource updates nothing
            }
            let g = shape.sub(sub);
            let f = shape.format;
            let three_d = info.dim == D3D11_RESOURCE_DIMENSION_TEXTURE3D;
            let box6 = b.map(|b| [b.left, b.top, b.front, b.right, b.bottom, b.back]);
            // a box past the subresource's extent or empty on any axis is invalid/no-op
            // (D3D11 drops the call; the rows it names are not the app's data, so app_volume
            // must not read them)
            let Some([bw, bh, bd]) = crate::format::update_box_dims(
                [g.extent.right, g.extent.bottom, g.extent.back],
                g.block,
                three_d,
                box6,
            ) else {
                return;
            };
            let (row_bytes, rows, slices) = match b {
                Some(_) => (
                    row_pitch(f, bw) as usize,
                    row_count(f, bh) as usize,
                    bd as usize,
                ),
                None => (g.row_bytes, g.rows, g.slices),
            };
            let pitch = match src_pitch {
                0 => row_bytes,
                p => p as usize,
            };
            let slice_pitch = match src_depth_pitch {
                0 => pitch * rows,
                p => p as usize,
            };
            let geo = SubGeo { row_bytes, ..g };
            // SAFETY: the app passes `slices` slices of `rows` rows at its pitches covering
            // the box (D3D11 contract for pSrcData).
            let v = unsafe { app_volume(src, pitch, slice_pitch, &geo, rows, slices) };
            debug_assert!(
                v.slice.src.len()
                    <= crate::format::tight_footprint(f.0 as u32, bw, bh, bd, pitch, slice_pitch)
            );
            let wire = b.as_ref().map(wire_box);
            self.record_staged(crate::recorder::heap_need(v.total()), |r| {
                r.update_volume(info.id, sub, wire, g.extent, &v)
            });
            if sub != 0 {
                return; // the CPU shadow holds subresource 0 only
            }
            let b = b.unwrap_or(D3D11_BOX {
                right: g.extent.right,
                bottom: g.extent.bottom,
                back: g.extent.back,
                ..Default::default()
            });
            // (row_pitch is at least one block: the offset of texel `left` is not it)
            let (left, top) = (x_offset(f, b.left), (b.top / g.block) as usize);
            let front = if info.dim == D3D11_RESOURCE_DIMENSION_TEXTURE3D {
                b.front as usize
            } else {
                0
            };
            with_resource(dst, |d, spitch, _, srows| {
                let s = &v.slice;
                for z in 0..v.slices {
                    for r in 0..s.rows {
                        let from = z * v.depth_pitch + r * s.src_pitch;
                        let to = ((front + z) * srows + top + r) * spitch + left;
                        if let (Some(out), Some(row)) = (
                            d.get_mut(to..to + row_bytes),
                            s.src.get(from..from + row_bytes),
                        ) {
                            out.copy_from_slice(row);
                        }
                    }
                }
            });
        } else if let Some(buf) = fastcast::of::<Buffer, _>(dst) {
            let box6 = b.map(|b| [b.left, b.top, b.front, b.right, b.bottom, b.back]);
            let Some((l, r)) = crate::format::update_buffer_range(buf.desc.ByteWidth, box6) else {
                return;
            };
            // SAFETY: the app passes r-l readable bytes.
            let s = unsafe { std::slice::from_raw_parts(src as *const u8, r - l) };
            debug_assert!(s.len() <= (buf.desc.ByteWidth as usize).saturating_sub(l));
            self.record_staged(crate::recorder::heap_need([s.len()]), |rec| {
                rec.update_buffer(buf.id, l as u32, s)
            });
            // (a resource without a shadow, `crate::retire2`, has nothing to keep current)
            if let Ok(mut d) = buf.data.lock()
                && let Some(d) = d.get_mut(l..r)
            {
                d.copy_from_slice(s);
            }
        }
    }

    /// Reads subresource 0 (or the whole buffer) back from the GPU into the CPU shadow.
    fn read_back_shadow(&self, res: &ID3D11Resource, info: &ResInfo) {
        match info.shape {
            Some(shape) => {
                let g = shape.sub(0);
                let rg = Region {
                    resource: info.id,
                    subresource: 0,
                    extent: g.extent,
                    row_bytes: g.row_bytes,
                    rows: g.rows,
                    slices: g.slices,
                    block: g.block,
                };
                with_resource(res, |d, pitch, _, rows| {
                    self.readback_into(&rg, false, d, pitch, pitch * rows)
                });
            }
            None => {
                with_resource(res, |d, _, _, _| {
                    let n = d.len();
                    let rg = Region {
                        resource: info.id,
                        subresource: 0,
                        extent: Default::default(),
                        row_bytes: n,
                        rows: 1,
                        slices: 1,
                        block: 1,
                    };
                    self.readback_into(&rg, true, d, n, n)
                });
            }
        }
    }

    /// Map. Subresource 0 maps the CPU shadow in place (the Vec is never resized, so its
    /// buffer is stable while the resource lives); other texture subresources map a
    /// buffer kept until Unmap. READ / READ_WRITE of a CPU-readable (staging) resource
    /// first reads the subresource back from the GPU (ends the pass, submits, waits)
    /// when an executor is attached; without one the shadow (M1's CPU results) stays.
    /// Writes reach the GPU as an update at Unmap (a fresh upload-heap copy each time =
    /// renaming for WRITE_DISCARD). Later: map straight into the upload heap.
    fn map(
        &self,
        res: Ref<ID3D11Resource>,
        sub: u32,
        ty: D3D11_MAP,
        flags: u32,
        out: *mut D3D11_MAPPED_SUBRESOURCE,
    ) -> Result<()> {
        let probe = (calltrace::on() && matches!(ty, D3D11_MAP_READ | D3D11_MAP_READ_WRITE))
            .then(|| res.ok().ok().and_then(|r| r.cast::<ID3D11Texture2D>().ok()))
            .flatten();
        if out.is_null() {
            return self.map_null(res, sub, ty, flags);
        }
        let r = self.map_inner(res, sub, ty, flags, out);
        // VMMATE_D3D_CALLS: how much of a read-back 4-byte-per-texel subresource 0 is
        // non-black (a readback that came back empty), sampled every 8th row and 4th texel
        if r.is_ok()
            && sub == 0
            && let Some(t) = probe
        {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: a COM call; the mapped subresource 0 of an uncompressed 4-byte format
            // holds `Height` rows of `RowPitch` >= `Width * 4` bytes.
            unsafe {
                t.GetDesc(&mut d);
                if !matches!(d.Format.0, 27..=32 | 87..=93) {
                    return r;
                }
                let m = *out;
                let (w, h) = (d.Width, d.Height);
                let mut nz = 0usize;
                let mut seen = 0usize;
                for y in (0..h as usize).step_by(8) {
                    let row = (m.pData as *const u8).add(y * m.RowPitch as usize);
                    for x in (0..w as usize * 4).step_by(16) {
                        seen += 1;
                        nz += (*row.add(x) | *row.add(x + 1) | *row.add(x + 2) != 0) as usize;
                    }
                }
                calltrace::detail(|| {
                    format!(
                        "Map READ {}x{} sub {sub} usage {} sampled rgb nonzero {nz}/{seen}",
                        d.Width, d.Height, d.Usage.0
                    )
                });
            }
        }
        r
    }
    /// Map with a null pointer (MapOnDefaultTextures): only a default texture with CPU access
    /// (which only `VMMATE_D3D11_CAPS=next` creates), E_INVALIDARG otherwise as before. The
    /// mapped copy is kept for Write/ReadFromSubresource.
    fn map_null(
        &self,
        res: Ref<ID3D11Resource>,
        sub: u32,
        ty: D3D11_MAP,
        flags: u32,
    ) -> Result<()> {
        let info = resource_info(res.ok()?);
        if !default_texture(&info) {
            return Err(E_INVALIDARG.into());
        }
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // WRITE: the app writes boxes, each uploaded at once (no readback, no upload at
        // Unmap); READ and READ_WRITE read back as any Map of the texture
        let direct = ty == D3D11_MAP_WRITE;
        self.map_with(res, sub, ty, flags, &mut m, direct)?;
        if let Ok(mut maps) = self.maps.lock()
            && let Some(e) = maps.iter_mut().find(|e| e.id == info.id && e.sub == sub)
        {
            e.cpu = Some((m.pData as usize, m.RowPitch, m.DepthPitch));
            e.direct = direct;
        }
        Ok(())
    }
    /// Whether subresource `sub` of resource `id` is mapped with a null pointer.
    fn null_mapped(&self, id: u32, sub: u32) -> bool {
        self.maps.lock().is_ok_and(|maps| {
            maps.iter()
                .any(|m| m.id == id && m.sub == sub && m.cpu.is_some())
        })
    }
    fn map_inner(
        &self,
        res: Ref<ID3D11Resource>,
        sub: u32,
        ty: D3D11_MAP,
        flags: u32,
        out: *mut D3D11_MAPPED_SUBRESOURCE,
    ) -> Result<()> {
        self.map_with(res, sub, ty, flags, out, false)
    }
    /// [`Self::map_inner`]; `null_write`: a null-pointer WRITE map of a default texture
    /// (no readback: nothing of the old contents is uploaded back).
    fn map_with(
        &self,
        res: Ref<ID3D11Resource>,
        sub: u32,
        ty: D3D11_MAP,
        flags: u32,
        out: *mut D3D11_MAPPED_SUBRESOURCE,
        null_write: bool,
    ) -> Result<()> {
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Map);
        let res = res.ok()?;
        if out.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // D3D11's Map rules: the map type must fit the usage and CPU access
        {
            let i = resource_info(res);
            let buffer = i.dim == D3D11_RESOURCE_DIMENSION_BUFFER;
            if i.id != 0 && !crate::resdesc::map_ok(i.usage, i.cpu, buffer, ty.0 as u32) {
                return Err(E_INVALIDARG.into());
            }
        }
        // Dynamic constant buffers sub-allocated from the per-device slab ring
        // (`VMMATE_D3D_DYNCB_RING`): game writes directly into the slab slice, Unmap is a no-op.
        // If the entry was materialized out of the ring (e.g. CopyResource or exhaustion), sync
        // the latest bytes back into `b.data` *after* releasing the recorder lock (no nested
        // locks) before falling through to `map_shadow`.
        if sub == 0
            && let Some(b) = fastcast::of::<Buffer, _>(res)
            && b.dynamic.is_none()
            && crate::recorder::dyncb_ring()
        {
            if matches!(ty, D3D11_MAP_WRITE_DISCARD | D3D11_MAP_WRITE_NO_OVERWRITE) {
                let discard = ty == D3D11_MAP_WRITE_DISCARD;
                let initial = if !discard {
                    b.data.lock().map(|d| d.clone()).unwrap_or_default()
                } else {
                    Vec::new()
                };
                match rec(&self.gpu, |r| {
                    r.map_dyncb(b.id, discard, &initial, virtual_alloc)
                }) {
                    Some(crate::recorder::dyncb::MapResult::Mapped(p)) => {
                        // SAFETY: checked non-null.
                        unsafe {
                            *out = D3D11_MAPPED_SUBRESOURCE {
                                pData: p.cast(),
                                RowPitch: b.desc.ByteWidth,
                                DepthPitch: b.desc.ByteWidth,
                            }
                        };
                        return Ok(());
                    }
                    Some(crate::recorder::dyncb::MapResult::SyncShadow(bytes)) => {
                        if let Ok(mut d) = b.data.lock() {
                            let n = bytes.len().min(d.len());
                            d[..n].copy_from_slice(&bytes[..n]);
                        }
                    }
                    Some(crate::recorder::dyncb::MapResult::None) | None => {}
                }
            } else if let Some(Some(bytes)) = rec(&self.gpu, |r| r.take_dyncb_shadow(b.id))
                && let Ok(mut d) = b.data.lock()
            {
                let n = bytes.len().min(d.len());
                d[..n].copy_from_slice(&bytes[..n]);
            }
        }
        // Dynamic buffers mapped in place: the app writes the region the executor reads.
        if matches!(ty, D3D11_MAP_WRITE_DISCARD | D3D11_MAP_WRITE_NO_OVERWRITE)
            && sub == 0
            && let Some(b) = fastcast::of::<Buffer, _>(res)
            && let Some(dm) = &b.dynamic
        {
            let mut dm = dm.lock().map_err(|_| Error::from(E_FAIL))?;
            // The first map starts from the contents so far (initial data).
            let initial = if !dm.started() {
                b.data.lock().map(|d| d.clone()).unwrap_or_default()
            } else {
                Vec::new()
            };
            let p = rec(&self.gpu, |r| {
                dm.map(r, ty == D3D11_MAP_WRITE_DISCARD, &initial)
            })
            .flatten()
            .ok_or(Error::from(E_OUTOFMEMORY))?;
            // SAFETY: checked non-null.
            unsafe {
                *out = D3D11_MAPPED_SUBRESOURCE {
                    pData: p.cast(),
                    RowPitch: b.desc.ByteWidth,
                    DepthPitch: b.desc.ByteWidth,
                }
            };
            return Ok(());
        }
        let info = resource_info(res);
        if info.chroma != 0 {
            return self.planar_map(res, sub, ty, flags, out);
        }
        let no_wait = flags & MAP_DO_NOT_WAIT != 0;
        // A default-usage buffer with CPU access (MapOnDefaultBuffers) is also written by
        // copies, Dispatch, UAV draws, stream output and ClearUnorderedAccessView*: a Map (any
        // type) reads it back first when any of those may have written it since its last
        // readback, so Map(READ) sees the GPU's writes and Unmap's whole-buffer upload
        // preserves what the CPU did not change.
        let default_buf = info.usage == D3D11_USAGE_DEFAULT.0 as u32
            && info.dim == D3D11_RESOURCE_DIMENSION_BUFFER
            && info.mappable;
        if default_buf && self.executor() {
            self.sync_default_buffer(res, &info, no_wait)?;
            return self.map_shadow(res, &info, sub, ty, out);
        }
        // A default texture with CPU access: a Map reads it back (dispatches and copies
        // write it without the read-ahead's tracking, and Unmap uploads the whole
        // subresource), except a null-pointer WRITE map, whose boxes are uploaded alone.
        let default_tex = default_texture(&info);
        let mut readback = (matches!(ty, D3D11_MAP_READ | D3D11_MAP_READ_WRITE) && info.cpu_read
            || default_tex && !null_write)
            && self.executor();
        if crate::retire2::write_map_checks_copies(
            crate::retire2::on(),
            ty == D3D11_MAP_WRITE,
            sub,
            info.cpu_read,
            info.mappable && !default_tex,
        ) && self.executor()
            && self
                .ahead
                .lock()
                .is_ok_and(|mut ra| ra.gpu_dirty.take((info.id, 0)))
        {
            self.read_back_shadow(res, &info);
        }
        // DO_NOT_WAIT on a default texture: a readback issued ahead (again whenever anything
        // was recorded since it), WAS_STILL_DRAWING until the GPU got there.
        if readback
            && default_tex
            && no_wait
            && let Some(shape) = info.shape
            && sub < shape.subresources()
            && let Ok(mut ra) = self.ahead.lock()
        {
            let key = (info.id, sub);
            let now = self.record(|r| r.commands_recorded()).unwrap_or(0);
            let current = ra.tex_issued.get(&key) == Some(&now)
                && ra.entries.get(&key).is_some_and(|a| a.fence != 0);
            if !current {
                let g = shape.sub(sub);
                let rg = Region {
                    resource: info.id,
                    subresource: sub,
                    extent: g.extent,
                    row_bytes: g.row_bytes,
                    rows: g.rows,
                    slices: g.slices,
                    block: g.block,
                };
                self.ahead_region(&mut ra, key, &rg, false);
                let after = self.record(|r| r.commands_recorded()).unwrap_or(0);
                if ra.tex_issued.len() >= 4096 {
                    ra.tex_issued.clear();
                }
                ra.tex_issued.insert(key, after);
            }
        }
        // A readback issued at the copy: no GPU round trip here unless it is not done.
        let mut early: Option<Vec<u8>> = None;
        // Subresource 0 the GPU never wrote since the last readback: the shadow holds it.
        if readback
            && !default_tex
            && sub == 0
            && self
                .ahead
                .lock()
                .is_ok_and(|ra| !ra.off && !ra.gpu_dirty.is_dirty((info.id, 0)))
        {
            readback = false;
        }
        if readback
            && sub == 0
            && let Ok(mut ra) = self.ahead.lock()
        {
            ra.gpu_dirty.clean((info.id, 0));
        }
        if readback && (!default_tex || no_wait) {
            let shape = info.shape;
            let tracked = self.ahead.lock().is_ok_and(|ra| {
                ra.entries
                    .get(&(info.id, sub))
                    .is_some_and(|a| a.fence != 0)
            });
            if !tracked {
                crate::prof::done(crate::prof::Ev::AheadMiss, crate::prof::start(), 0);
            }
            readback = !match shape {
                Some(shape) if sub != 0 => {
                    let g = shape.sub(sub);
                    let slice = g.row_bytes * g.rows;
                    let mut temp = vec![0u8; slice * g.slices];
                    let hit = self.take_ahead(info.id, sub, no_wait, |copy| {
                        copy(&mut temp, g.row_bytes, slice)
                    })?;
                    if hit {
                        early = Some(temp);
                    }
                    hit
                }
                _ => self.take_ahead(info.id, sub, no_wait, |copy| {
                    with_resource(res, |d, pitch, _, rows| copy(d, pitch, pitch * rows));
                })?,
            };
        }
        let (m, temp) = match info.shape {
            Some(shape) if sub != 0 => {
                if sub >= shape.subresources() {
                    return Err(E_INVALIDARG.into());
                }
                let g = shape.sub(sub);
                let slice = g.row_bytes * g.rows;
                let mut temp = early.unwrap_or_else(|| vec![0u8; slice * g.slices]);
                if readback {
                    let rg = Region {
                        resource: info.id,
                        subresource: sub,
                        extent: g.extent,
                        row_bytes: g.row_bytes,
                        rows: g.rows,
                        slices: g.slices,
                        block: g.block,
                    };
                    self.readback_into(&rg, false, &mut temp, g.row_bytes, slice);
                }
                let m = D3D11_MAPPED_SUBRESOURCE {
                    pData: temp.as_mut_ptr().cast(),
                    RowPitch: g.row_bytes as u32,
                    DepthPitch: slice as u32,
                };
                (m, Some(temp))
            }
            _ => {
                if readback {
                    self.read_back_shadow(res, &info);
                }
                return self.map_shadow(res, &info, sub, ty, out);
            }
        };
        self.push_map(&info, sub, ty, temp);
        // SAFETY: checked non-null.
        unsafe { *out = m };
        Ok(())
    }
    /// Brings a mappable default buffer's CPU shadow up to date before a Map: reads it back
    /// when the GPU may have written it since its last readback (see
    /// [`ReadAhead::uav_seen`]). With `no_wait` the readback is issued ahead and
    /// `DXGI_ERROR_WAS_STILL_DRAWING` returned until the GPU got there (a later Map with the
    /// GPU writes unchanged takes it).
    fn sync_default_buffer(
        &self,
        res: &ID3D11Resource,
        info: &ResInfo,
        no_wait: bool,
    ) -> Result<()> {
        const UAV_OR_SO: u32 = (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_STREAM_OUTPUT.0) as u32;
        let epoch = self.record(|r| r.uav_writes()).unwrap_or(0);
        let key = (info.id, 0);
        let Ok(mut ra) = self.ahead.lock() else {
            self.read_back_shadow(res, info);
            return Ok(());
        };
        // a buffer render target view: draws write it (not counted), always read back
        let need = info.bind & D3D11_BIND_RENDER_TARGET.0 as u32 != 0
            || ra.gpu_dirty.is_dirty(key)
            || (info.bind & UAV_OR_SO != 0 && ra.uav_seen.get(&info.id) != Some(&epoch));
        if !need {
            return Ok(());
        }
        let mut taken = false;
        if no_wait && !ra.off {
            let current = ra.issued.get(&info.id) == Some(&epoch)
                && ra.entries.get(&key).is_some_and(|a| a.fence != 0);
            let issued = current || {
                let w = info.byte_width;
                let rg = Region {
                    resource: info.id,
                    subresource: 0,
                    extent: gc::Box3 {
                        right: w,
                        bottom: 1,
                        back: 1,
                        ..Default::default()
                    },
                    row_bytes: w as usize,
                    rows: 1,
                    slices: 1,
                    block: 1,
                };
                self.ahead_region(&mut ra, key, &rg, true)
                    && ra.entries.get(&key).is_some_and(|a| a.fence != 0)
            };
            if issued {
                ra.issued.insert(info.id, epoch);
                drop(ra);
                // Err(WAS_STILL_DRAWING) while the GPU is not there yet
                taken = self.take_ahead(info.id, 0, true, |copy| {
                    with_resource(res, |d, pitch, _, rows| copy(d, pitch, pitch * rows));
                })?;
                ra = match self.ahead.lock() {
                    Ok(ra) => ra,
                    Err(_) => return Ok(()),
                };
            }
        }
        if !taken {
            drop(ra);
            self.read_back_shadow(res, info);
            ra = match self.ahead.lock() {
                Ok(ra) => ra,
                Err(_) => return Ok(()),
            };
        }
        ra.gpu_dirty.clean(key);
        ra.issued.remove(&info.id);
        if ra.uav_seen.len() >= 4096 {
            ra.uav_seen.clear(); // forgotten buffers read back at their next Map
        }
        ra.uav_seen.insert(info.id, epoch);
        Ok(())
    }

    /// Maps subresource 0's CPU shadow in place (`out` checked non-null).
    fn map_shadow(
        &self,
        res: &ID3D11Resource,
        info: &ResInfo,
        sub: u32,
        ty: D3D11_MAP,
        out: *mut D3D11_MAPPED_SUBRESOURCE,
    ) -> Result<()> {
        let m = with_resource(res, |d, pitch, _, rows| D3D11_MAPPED_SUBRESOURCE {
            pData: d.as_mut_ptr().cast(),
            RowPitch: pitch as u32,
            DepthPitch: (pitch * rows) as u32,
        })
        .ok_or(Error::from(E_INVALIDARG))?;
        self.push_map(info, sub, ty, None);
        // SAFETY: the caller checked `out` non-null.
        unsafe { *out = m };
        Ok(())
    }
    /// Records a mapped subresource for Unmap (replacing an earlier map of it).
    fn push_map(&self, info: &ResInfo, sub: u32, ty: D3D11_MAP, temp: Option<Vec<u8>>) {
        let old = self.maps.lock().ok().map(|mut maps| {
            let old = maps
                .iter()
                .position(|m| m.id == info.id && m.sub == sub)
                .map(|i| maps.swap_remove(i));
            maps.push(Mapped {
                id: info.id,
                sub,
                ty,
                temp,
                cpu: None,
                direct: false,
            });
            old
        });
        drop(old);
    }
    fn unmap(&self, res: Ref<ID3D11Resource>, sub: u32) {
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Unmap);
        let Ok(res) = res.ok() else { return };
        if sub == 0
            && let Some(b) = fastcast::of::<Buffer, _>(res)
        {
            if b.dynamic.is_none()
                && crate::recorder::dyncb_ring()
                && rec(&self.gpu, |r| r.unmap_dyncb(b.id)) == Some(true)
            {
                return;
            }
            if let Some(dm) = &b.dynamic
                && let Ok(mut dm) = dm.lock()
                && dm.started()
            {
                // In place: nothing to upload; only a move to another region is sent.
                rec(&self.gpu, |r| dm.unmap(r, b.id));
                return;
            }
        }
        let info = resource_info(res);
        if info.chroma != 0 {
            return self.planar_unmap(res, sub);
        }
        let mapped = self.maps.lock().ok().and_then(|mut maps| {
            let i = maps.iter().position(|m| m.id == info.id && m.sub == sub)?;
            Some(maps.swap_remove(i))
        });
        let Some(m) = mapped else { return };
        if m.ty == D3D11_MAP_READ {
            return;
        }
        if m.direct {
            // WriteToSubresource uploaded every box already
            self.drop_ahead(&[(info.id, sub)], true);
            return;
        }
        self.drop_ahead(&[(info.id, sub)], true);
        let Some(shape) = info.shape else {
            if let Some(b) = fastcast::of::<Buffer, _>(res)
                && let Ok(d) = b.data.lock()
            {
                self.record(|r| r.update_buffer(b.id, 0, &d));
            }
            return;
        };
        let g = shape.sub(sub);
        let upload = |src: &[u8], pitch: usize, slice: usize| {
            let v = Volume {
                slice: Upload {
                    src,
                    src_pitch: pitch,
                    row_bytes: g.row_bytes,
                    rows: g.rows,
                    block: g.block,
                },
                slices: g.slices,
                depth_pitch: slice,
            };
            self.record(|r| r.update_volume(info.id, sub, None, g.extent, &v));
        };
        match &m.temp {
            Some(temp) => upload(temp, g.row_bytes, g.row_bytes * g.rows),
            None => {
                with_resource(res, |d, pitch, _, rows| upload(d, pitch, pitch * rows));
            }
        }
    }
}

macro_rules! resource_common {
    ($imp:ident, $dim:expr) => {
        impl $imp {
            fn get_device(&self, out: OutRef<ID3D11Device>) {
                let _ = out.write(Some(self.device.clone()));
            }
            fn get_type(&self, d: *mut D3D11_RESOURCE_DIMENSION) {
                if !d.is_null() {
                    // SAFETY: out pointer per API.
                    unsafe { *d = $dim };
                }
            }
        }
    };
}
resource_common!(Texture1D_Impl, D3D11_RESOURCE_DIMENSION_TEXTURE1D);
resource_common!(Texture2D_Impl, D3D11_RESOURCE_DIMENSION_TEXTURE2D);
resource_common!(Texture3D_Impl, D3D11_RESOURCE_DIMENSION_TEXTURE3D);
resource_common!(Buffer_Impl, D3D11_RESOURCE_DIMENSION_BUFFER);

macro_rules! texture_hooks {
    ($($imp:ident / $desc:ty),* $(,)?) => {$(
        impl $imp {
            fn get_desc(&self, d: *mut $desc) {
                if !d.is_null() {
                    // SAFETY: out pointer per API.
                    unsafe { *d = self.desc };
                }
            }
            fn set_eviction_priority(&self, _p: u32) {}
            fn get_eviction_priority(&self) -> u32 {
                0
            }
        }
    )*};
}
texture_hooks!(
    Texture1D_Impl / D3D11_TEXTURE1D_DESC,
    Texture2D_Impl / D3D11_TEXTURE2D_DESC,
    Texture3D_Impl / D3D11_TEXTURE3D_DESC,
);

/// IDXGIResource of every resource: the parent and device are the D3D11 device's DXGI
/// device; no shared handles (not created shareable); DXGI's usage bits from the bind flags.
macro_rules! dxgi_resource_hooks {
    ($($imp:ident),* $(,)?) => {$(
        impl $imp {
            fn dxgi_object_get_parent(&self, riid: *const GUID, pp: *mut *mut c_void) -> Result<()> {
                parent(&*self.device, riid, pp)
            }
            fn dxgi_device_sub_object_get_device(
                &self,
                riid: *const GUID,
                pp: *mut *mut c_void,
            ) -> Result<()> {
                parent(&*self.device, riid, pp)
            }
            fn dxgi_resource_get_shared_handle(&self) -> Result<HANDLE> {
                self.shared_handle_checked()
            }
            fn dxgi_resource_get_usage(&self) -> Result<DXGI_USAGE> {
                match self.explicit_usage() {
                    0 => Ok(dxgi_usage(self.bind_flags())),
                    u => Ok(DXGI_USAGE(u)),
                }
            }
            fn dxgi_resource_set_eviction_priority(&self, _p: DXGI_RESOURCE_PRIORITY) -> Result<()> {
                Ok(())
            }
            fn dxgi_resource_get_eviction_priority(&self) -> Result<DXGI_RESOURCE_PRIORITY> {
                Ok(DXGI_RESOURCE_PRIORITY_NORMAL)
            }
        }
    )*};
}
dxgi_resource_hooks!(Texture1D_Impl, Texture2D_Impl, Texture3D_Impl, Buffer_Impl);

impl Texture1D_Impl {
    fn shared_handle_checked(&self) -> Result<HANDLE> {
        Ok(HANDLE::default())
    }
    fn bind_flags(&self) -> u32 {
        self.desc.BindFlags
    }
    fn explicit_usage(&self) -> u32 {
        0
    }
}
impl Texture2D_Impl {
    fn bind_flags(&self) -> u32 {
        self.desc.BindFlags
    }
    fn explicit_usage(&self) -> u32 {
        self.dxgi_usage.load(Ordering::Relaxed)
    }
}
impl Texture3D_Impl {
    fn shared_handle_checked(&self) -> Result<HANDLE> {
        Ok(HANDLE::default())
    }
    fn bind_flags(&self) -> u32 {
        self.desc.BindFlags
    }
    fn explicit_usage(&self) -> u32 {
        0
    }
}
impl Buffer_Impl {
    fn shared_handle_checked(&self) -> Result<HANDLE> {
        Ok(HANDLE::default())
    }
    fn bind_flags(&self) -> u32 {
        self.desc.BindFlags
    }
    fn set_eviction_priority(&self, _p: u32) {}
    fn get_eviction_priority(&self) -> u32 {
        0
    }
    fn explicit_usage(&self) -> u32 {
        0
    }
}

/// DXGI_USAGE bits of D3D11 bind flags.
fn dxgi_usage(bind: u32) -> DXGI_USAGE {
    let mut u = 0u32;
    if bind & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0 {
        u |= DXGI_USAGE_SHADER_INPUT.0;
    }
    if bind & D3D11_BIND_RENDER_TARGET.0 as u32 != 0 {
        u |= DXGI_USAGE_RENDER_TARGET_OUTPUT.0;
    }
    if bind & D3D11_BIND_UNORDERED_ACCESS.0 as u32 != 0 {
        u |= DXGI_USAGE_UNORDERED_ACCESS.0;
    }
    DXGI_USAGE(u)
}

/// IDXGISurface1 of 2D textures.
impl Texture2D_Impl {
    fn dxgi_surface_get_desc(&self) -> Result<DXGI_SURFACE_DESC> {
        Ok(DXGI_SURFACE_DESC {
            Width: self.desc.Width,
            Height: self.desc.Height,
            Format: self.desc.Format,
            SampleDesc: self.desc.SampleDesc,
        })
    }
    /// Map of subresource 0 through the immediate context (CPU-accessible textures only).
    fn dxgi_surface_map(&self, rect: *mut DXGI_MAPPED_RECT, flags: DXGI_MAP_FLAGS) -> Result<()> {
        if rect.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let read = flags.0 & DXGI_MAP_READ.0 != 0;
        let write = flags.0 & DXGI_MAP_WRITE.0 != 0;
        let ty = match (read, write, flags.0 & DXGI_MAP_DISCARD.0 != 0) {
            (_, _, true) => D3D11_MAP_WRITE_DISCARD,
            (true, true, _) => D3D11_MAP_READ_WRITE,
            (true, false, _) => D3D11_MAP_READ,
            (false, true, _) => D3D11_MAP_WRITE,
            _ => return Err(E_INVALIDARG.into()),
        };
        if self.desc.CPUAccessFlags == 0 {
            return Err(DXGI_ERROR_INVALID_CALL.into());
        }
        // SAFETY: COM calls on this texture's device; `rect` checked non-null.
        unsafe {
            let ctx = self.device.GetImmediateContext()?;
            let me: ID3D11Texture2D = self.to_interface();
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&me, 0, ty, 0, Some(&mut m))?;
            calltrace::detail(|| {
                // how much of the first row is non-zero (a readback that came back empty)
                let row = core::slice::from_raw_parts(
                    m.pData as *const u8,
                    (self.desc.Width as usize * 4).min(m.RowPitch as usize),
                );
                let nz = row.iter().filter(|b| **b != 0).count();
                format!(
                    "IDXGISurface::Map {}x{} flags {:#x} pitch {} row0 nonzero {nz}/{}",
                    self.desc.Width,
                    self.desc.Height,
                    flags.0,
                    m.RowPitch,
                    row.len()
                )
            });
            *rect = DXGI_MAPPED_RECT {
                Pitch: m.RowPitch as i32,
                pBits: m.pData.cast(),
            };
        }
        Ok(())
    }
    fn dxgi_surface_unmap(&self) -> Result<()> {
        // SAFETY: COM calls on this texture's device.
        unsafe {
            let ctx = self.device.GetImmediateContext()?;
            let me: ID3D11Texture2D = self.to_interface();
            ctx.Unmap(&me, 0);
        }
        Ok(())
    }
}

/// Constant buffer / shader resource / sampler Set* and Get* of each stage.
macro_rules! stage_bindings {
    ($($stage:expr => $scb:ident $gcb:ident $ssrv:ident $gsrv:ident $ssam:ident $gsam:ident;)*) => {
        impl Context_Impl {$(
            fn $scb(&self, start: u32, n: u32, p: *const Option<ID3D11Buffer>) {
                self.set_constant_buffers($stage, start, n, p)
            }
            fn $gcb(&self, start: u32, n: u32, p: *mut Option<ID3D11Buffer>) {
                self.get_constant_buffers($stage, start, n, p)
            }
            fn $ssrv(&self, start: u32, n: u32, p: *const Option<ID3D11ShaderResourceView>) {
                self.set_shader_resources($stage, start, n, p)
            }
            fn $gsrv(&self, start: u32, n: u32, p: *mut Option<ID3D11ShaderResourceView>) {
                self.get_shader_resources($stage, start, n, p)
            }
            fn $ssam(&self, start: u32, n: u32, p: *const Option<ID3D11SamplerState>) {
                self.set_samplers($stage, start, n, p)
            }
            fn $gsam(&self, start: u32, n: u32, p: *mut Option<ID3D11SamplerState>) {
                self.get_samplers($stage, start, n, p)
            }
        )*}
    };
}
stage_bindings!(
    ShaderStage::Vertex => vs_set_constant_buffers vs_get_constant_buffers
        vs_set_shader_resources vs_get_shader_resources vs_set_samplers vs_get_samplers;
    ShaderStage::Pixel => ps_set_constant_buffers ps_get_constant_buffers
        ps_set_shader_resources ps_get_shader_resources ps_set_samplers ps_get_samplers;
    ShaderStage::Geometry => gs_set_constant_buffers gs_get_constant_buffers
        gs_set_shader_resources gs_get_shader_resources gs_set_samplers gs_get_samplers;
    ShaderStage::Hull => hs_set_constant_buffers hs_get_constant_buffers
        hs_set_shader_resources hs_get_shader_resources hs_set_samplers hs_get_samplers;
    ShaderStage::Domain => ds_set_constant_buffers ds_get_constant_buffers
        ds_set_shader_resources ds_get_shader_resources ds_set_samplers ds_get_samplers;
    ShaderStage::Compute => cs_set_constant_buffers cs_get_constant_buffers
        cs_set_shader_resources cs_get_shader_resources cs_set_samplers cs_get_samplers;
);

/// D3D11.1 ranged constant buffer Set*1 / Get*1 of each stage.
macro_rules! stage_bindings1 {
    ($($stage:expr => $scb:ident $gcb:ident;)*) => {
        impl Context_Impl {$(
            fn $scb(
                &self,
                start: u32,
                n: u32,
                p: *const Option<ID3D11Buffer>,
                first: *const u32,
                num: *const u32,
            ) {
                self.set_constant_buffers1($stage, start, n, p, first, num)
            }
            fn $gcb(
                &self,
                start: u32,
                n: u32,
                p: OutRef<ID3D11Buffer>,
                first: *mut u32,
                num: *mut u32,
            ) {
                self.get_constant_buffers1($stage, start, n, p, first, num)
            }
        )*}
    };
}
stage_bindings1!(
    ShaderStage::Vertex => vs_set_constant_buffers1 vs_get_constant_buffers1;
    ShaderStage::Pixel => ps_set_constant_buffers1 ps_get_constant_buffers1;
    ShaderStage::Geometry => gs_set_constant_buffers1 gs_get_constant_buffers1;
    ShaderStage::Hull => hs_set_constant_buffers1 hs_get_constant_buffers1;
    ShaderStage::Domain => ds_set_constant_buffers1 ds_get_constant_buffers1;
    ShaderStage::Compute => cs_set_constant_buffers1 cs_get_constant_buffers1;
);

// ---- ID3D11DeviceContext1 (D3D11.1). Qt's RHI refuses a device without it.
impl Context_Impl {
    /// `*SetConstantBuffers1`: as `*SetConstantBuffers`, plus a range per buffer in
    /// 16-byte constants (both arrays null = whole buffers, D3D11.1 semantics).
    fn set_constant_buffers1(
        &self,
        stage: ShaderStage,
        start: u32,
        n: u32,
        p: *const Option<ID3D11Buffer>,
        first: *const u32,
        num: *const u32,
    ) {
        let n = n.min(gc::limits::CONSTANT_BUFFERS.saturating_sub(start));
        // SAFETY: the app passes `n` entries in each non-null array.
        let (bufs, ranges) = unsafe {
            let ranges = (!first.is_null() && !num.is_null()).then(|| {
                (
                    std::slice::from_raw_parts(first, n as usize),
                    std::slice::from_raw_parts(num, n as usize),
                )
            });
            (com_slice(p, n), ranges)
        };
        let mut ids = [0u32; gc::limits::CONSTANT_BUFFERS as usize];
        for (id, b) in ids.iter_mut().zip(bufs) {
            *id = id_of!(Buffer, b.as_ref());
        }
        let base = hold::CB + stage_slot(stage) * gc::limits::CONSTANT_BUFFERS as usize;
        self.bind(
            base + start as usize,
            bufs.iter().map(|b| raw(b.as_ref())),
            |r| r.set_constant_buffer_ranges(stage, start, &ids[..bufs.len()], ranges),
        );
    }
    /// `*GetConstantBuffers1`: the buffers, and their ranges in constants (a whole-buffer
    /// binding reports 0 and the buffer's size, as D3D11.1 does).
    fn get_constant_buffers1(
        &self,
        stage: ShaderStage,
        start: u32,
        n: u32,
        out: OutRef<ID3D11Buffer>,
        first: *mut u32,
        num: *mut u32,
    ) {
        // The metadata types this array as OutRef; OutRef is repr(transparent) over the
        // interface's ABI pointer, so it is the array's base pointer.
        // SAFETY: same size and layout (`*mut *mut c_void` vs `*mut Option<I>`).
        let out: *mut Option<ID3D11Buffer> = unsafe { std::mem::transmute_copy(&out) };
        self.get_constant_buffers(stage, start, n, out);
        if first.is_null() && num.is_null() {
            return;
        }
        let ranges = self
            .record(|r| r.constant_buffer_ranges(stage))
            .unwrap_or_default();
        let base = hold::CB + stage_slot(stage) * gc::limits::CONSTANT_BUFFERS as usize;
        for i in 0..n {
            let slot = start.saturating_add(i);
            let (mut off, mut size) = ranges.get(slot as usize).copied().unwrap_or((0, 0));
            if size == 0 {
                off = 0;
                size = self
                    .held::<ID3D11Buffer>(base + slot as usize)
                    .and_then(|b| b.cast_object_ref::<Buffer>().ok().map(|b| b.desc.ByteWidth))
                    .unwrap_or(0);
            }
            // SAFETY: the app passes `n` writable entries in each non-null array.
            unsafe {
                if !first.is_null() {
                    *first.add(i as usize) = off / 16;
                }
                if !num.is_null() {
                    *num.add(i as usize) = size / 16;
                }
            }
        }
    }
    /// The copy flags (D3D11_COPY_NO_OVERWRITE / DISCARD) are promises about overlap
    /// with in-flight GPU work; the recorded copy is ordered either way.
    fn copy_subresource_region1(
        &self,
        dst: Ref<ID3D11Resource>,
        ds: u32,
        x: u32,
        y: u32,
        z: u32,
        src: Ref<ID3D11Resource>,
        ss: u32,
        bx: *const D3D11_BOX,
        _flags: u32,
    ) {
        self.copy_subresource_region(dst, ds, x, y, z, src, ss, bx)
    }
    /// As `copy_subresource_region1`: the flags are hints, the update is ordered.
    fn update_subresource1(
        &self,
        dst: Ref<ID3D11Resource>,
        sub: u32,
        bx: *const D3D11_BOX,
        src: *const c_void,
        pitch: u32,
        depth_pitch: u32,
        _flags: u32,
    ) {
        self.update_subresource(dst, sub, bx, src, pitch, depth_pitch)
    }
    /// Discards make contents undefined: the executor may then skip storing a render
    /// pass's attachment and loading it into the next pass (`Ext::Discard`, vmmate-gpu
    /// `tbdr`). Keeping the contents is always valid: shader-resource and unordered-access
    /// views, and DiscardView1 with rectangles (part of the view), send nothing.
    fn discard_resource(&self, r: Ref<ID3D11Resource>) {
        let Ok(r) = r.ok() else {
            return;
        };
        let id = resource_info(r).id;
        self.record(|rec| rec.discard(id));
    }
    fn discard_view(&self, v: Ref<ID3D11View>) {
        let Some(v) = v.as_ref() else {
            return;
        };
        let id = v
            .cast_object_ref::<Rtv>()
            .map(|r| r.id)
            .or_else(|_| v.cast_object_ref::<Dsv>().map(|d| d.id))
            .unwrap_or(0);
        self.record(|rec| rec.discard(id));
    }
    fn discard_view1(&self, v: Ref<ID3D11View>, rects: *const RECT, n: u32) {
        calltrace::detail(|| format!("DiscardView1 rects {n} null {}", rects.is_null()));
        if rects.is_null() || n == 0 {
            self.discard_view(v);
        }
    }
    /// ClearView (`VMMATE_D3D11_CAPS=next`, else not implemented as before;
    /// docs/designs/d3d11-caps.md §4.2) of render-target and unordered-access views: a whole
    /// view clears as ClearRenderTargetView / ClearUnorderedAccessView* do (the colour
    /// converted to integers for integer views), rectangles (clamped to the view) upload the
    /// colour in the view's format after the clears before them. Dropped, as on Windows or
    /// as listed gaps: depth-stencil views (ClearViewAlsoSupportsDepthOnlyFormats is FALSE),
    /// 3D and buffer render-target views, 3D UAVs, multisampled views with rectangles,
    /// structured buffers.
    fn clear_view(&self, v: Ref<ID3D11View>, color: *const f32, rects: *const RECT, n: u32) {
        if !caps11_next(&self.device) {
            nyi("ID3D11DeviceContext1::ClearView");
            return;
        }
        if self.skip_predicated() || color.is_null() || (n > 0 && rects.is_null()) {
            return;
        }
        let Some(v) = v.as_ref() else { return };
        // SAFETY: ClearView takes 4 floats, and `n` rectangles when n > 0 (checked non-null).
        let (c, rects) = unsafe {
            let r = (n > 0).then(|| {
                std::slice::from_raw_parts(rects, n as usize)
                    .iter()
                    .map(|r| [r.left, r.top, r.right, r.bottom])
                    .collect::<Vec<_>>()
            });
            ([*color, *color.add(1), *color.add(2), *color.add(3)], r)
        };
        let _prof = crate::prof::Scope::new(crate::prof::Ev::Clear);
        if let Ok(rtv) = v.cast_object_ref::<Rtv>() {
            self.clear_view_rtv(rtv, c, rects.as_deref());
        } else if let Ok(uav) = v.cast_object_ref::<Uav>() {
            self.clear_view_uav(uav, c, rects.as_deref());
        }
    }
    fn clear_view_rtv(&self, rtv: &Rtv, c: [f32; 4], rects: Option<&[[i32; 4]]>) {
        let d = rtv.desc.ViewDimension;
        let Some(info) = rtv.resource.with(resource_info) else {
            return;
        };
        let v = rtv_wire(&rtv.desc, info.id);
        // buffer views: no rectangle covers the view for sure; the whole view without any
        let (w, h) = match info.shape {
            Some(shape) if d != D3D11_RTV_DIMENSION_BUFFER => {
                let g = shape.sub(v.mip);
                (g.extent.right, g.extent.bottom)
            }
            _ => (u32::MAX, u32::MAX),
        };
        let plan = crate::clearpack::plan(w, h, rects);
        // rectangles on buffer and 3D views: a listed gap (whole views clear)
        if matches!(plan, crate::clearpack::Plan::Rects(_))
            && (d == D3D11_RTV_DIMENSION_BUFFER || d == D3D11_RTV_DIMENSION_TEXTURE3D)
        {
            calltrace::detail(|| "ClearView: rectangles on a buffer or 3D view (CF1 gap)".into());
            return;
        }
        match plan {
            crate::clearpack::Plan::Nothing => {}
            crate::clearpack::Plan::Whole => {
                let c = if d != D3D11_RTV_DIMENSION_BUFFER && a8_stored_as_r8(rtv.desc.Format) {
                    crate::format::a8_clear(c)
                } else {
                    c
                };
                self.record_pushing(|r| r.clear_render_target(rtv.id, c));
            }
            crate::clearpack::Plan::Rects(rs) => {
                let Some(shape) = info.shape else { return };
                let g = shape.sub(v.mip);
                if info.samples > 1 {
                    calltrace::detail(|| {
                        "ClearView: rectangles on a multisampled view are not cleared (CF1 gap)"
                            .to_string()
                    });
                    return;
                }
                let Some(texel) = crate::clearpack::encode(rtv.desc.Format.0 as u32, c) else {
                    return;
                };
                let subs =
                    view_subresources(v.mip, v.first_slice, v.slices, shape.mips, info.slices);
                self.fill_rects(info.id, &subs, g.extent, &rs, &texel);
            }
        }
    }
    fn clear_view_uav(&self, uav: &Uav, c: [f32; 4], rects: Option<&[[i32; 4]]>) {
        let d = uav.desc.ViewDimension;
        let Some(info) = uav.resource.with(resource_info) else {
            return;
        };
        let v = uav_wire(&uav.desc, info.id);
        let buffer = d == D3D11_UAV_DIMENSION_BUFFER;
        let raw = buffer && v.flags & D3D11_BUFFER_UAV_FLAG_RAW.0 as u32 != 0;
        // raw views clear 32-bit words as R32_UINT; structured buffers have no format
        let f = if raw {
            DXGI_FORMAT_R32_UINT.0 as u32
        } else {
            uav.desc.Format.0 as u32
        };
        if f == 0 || buffer != info.shape.is_none() {
            return;
        }
        let (w, h, extent) = match info.shape {
            Some(shape) => {
                let g = shape.sub(v.mip);
                (g.extent.right, g.extent.bottom, g.extent)
            }
            None => (v.count, 1, gc::Box3::default()),
        };
        match crate::clearpack::plan(w, h, rects) {
            crate::clearpack::Plan::Nothing => {}
            crate::clearpack::Plan::Whole => {
                let (float, vals) = if crate::clearpack::is_integer(f) {
                    (false, crate::clearpack::uav_uint_values(f, c))
                } else if !buffer && a8_stored_as_r8(uav.desc.Format) {
                    (true, crate::format::a8_clear(c).map(f32::to_bits))
                } else {
                    (true, c.map(f32::to_bits))
                };
                self.record_pushing(|r| r.clear_uav(uav.id, float, vals));
            }
            crate::clearpack::Plan::Rects(rs) => {
                let Some(texel) = crate::clearpack::encode(f, c) else {
                    return;
                };
                match info.shape {
                    Some(shape) => {
                        // multisampled and 3D views: whole views only (listed gaps)
                        if info.samples > 1 || d == D3D11_UAV_DIMENSION_TEXTURE3D {
                            return;
                        }
                        let subs =
                            view_subresources(v.mip, v.first, v.count, shape.mips, info.slices);
                        self.fill_rects(info.id, &subs, extent, &rs, &texel);
                    }
                    None => {
                        self.fill_elements(info.id, v.first, &rs, &texel);
                        // a mappable default buffer: its next Map reads the clear back
                        self.gpu_wrote_default_buffer(&info);
                    }
                }
            }
        }
    }
    /// ClearView's rectangles on a texture: `texel` over each of `rects` in each of
    /// subresources `subs` (`extent`: their size), after the clears recorded before them, in
    /// uploads of at most 4 MiB.
    fn fill_rects(
        &self,
        id: u32,
        subs: &[u32],
        extent: gc::Box3,
        rects: &[[u32; 4]],
        texel: &[u8],
    ) {
        // one fill for every rectangle: the widest rectangle's rows, at most 4 MiB of them
        let widest = rects.iter().map(|r| r[2] - r[0]).max().unwrap_or(0);
        let tallest = rects.iter().map(|r| r[3] - r[1]).max().unwrap_or(0);
        let pitch = widest as usize * texel.len();
        let band = ((CLEAR_BAND / pitch.max(1)).max(1) as u32)
            .min(tallest)
            .max(1);
        let Some(data) = crate::clearpack::fill(texel, widest, band) else {
            return;
        };
        self.record(|r| {
            r.order_after_clears();
            for &sub in subs {
                for &[l, t, right, bottom] in rects {
                    let row = (right - l) as usize * texel.len();
                    let mut y = t;
                    while y < bottom {
                        let h = band.min(bottom - y);
                        let n = pitch * h as usize;
                        let v = Volume {
                            slice: Upload {
                                src: &data[..n],
                                src_pitch: pitch,
                                row_bytes: row,
                                rows: h as usize,
                                block: 1,
                            },
                            slices: 1,
                            depth_pitch: n,
                        };
                        let b = gc::Box3 {
                            left: l,
                            top: y,
                            front: 0,
                            right,
                            bottom: y + h,
                            back: 1,
                        };
                        r.update_volume(id, sub, Some(b), extent, &v);
                        y += h;
                    }
                }
            }
        });
    }
    /// ClearView's rectangles on a buffer view (its elements `left..right` from element
    /// `first`), after the clears recorded before them, in uploads of at most 4 MiB.
    fn fill_elements(&self, id: u32, first: u32, rects: &[[u32; 4]], texel: &[u8]) {
        let per = (CLEAR_BAND / texel.len().max(1)).max(1) as u32;
        let Some(data) = crate::clearpack::fill(texel, per, 1) else {
            return;
        };
        self.record(|r| {
            r.order_after_clears();
            for &[l, _, right, _] in rects {
                let mut e = l;
                while e < right {
                    let n = per.min(right - e);
                    let off = (u64::from(first) + u64::from(e)) * texel.len() as u64;
                    let Ok(off) = u32::try_from(off) else { return };
                    r.update_buffer(id, off, &data[..n as usize * texel.len()]);
                    e += n;
                }
            }
        });
    }
    /// Write/ReadFromSubresource's copy (MapOnDefaultTextures, docs/designs/d3d11-caps.md
    /// §4.4): box `b` (None: all) of subresource `sub` between the app's memory at `app`
    /// (rows and slices at `pitches`) and the copy Map with a null pointer made. False,
    /// nothing copied, when the subresource is not mapped that way, the map type does not
    /// allow the direction, or the box is empty, outside the subresource or off block
    /// boundaries.
    ///
    /// # Safety
    /// `app` holds the box's rows and slices at `pitches` (writable for a read).
    unsafe fn mapped_copy(
        &self,
        res: &ID3D11Resource,
        sub: u32,
        b: Option<D3D11_BOX>,
        app: *mut u8,
        pitches: (u32, u32),
        write: bool,
    ) -> bool {
        let info = resource_info(res);
        let Some(shape) = info.shape else {
            return false;
        };
        if sub >= shape.subresources() {
            return false;
        }
        let g = shape.sub(sub);
        let Ok(maps) = self.maps.lock() else {
            return false;
        };
        let Some(m) = maps.iter().find(|m| m.id == info.id && m.sub == sub) else {
            return false;
        };
        let Some((ptr, row, depth)) = m.cpu else {
            return false;
        };
        let direct = write && m.direct;
        let allowed = m.ty == D3D11_MAP_READ_WRITE
            || if write {
                m.ty == D3D11_MAP_WRITE
            } else {
                m.ty == D3D11_MAP_READ
            };
        if !allowed {
            return false;
        }
        let e = g.extent;
        let bx = b.map_or([0, 0, 0, e.right, e.bottom, e.back], |b| {
            [b.left, b.top, b.front, b.right, b.bottom, b.back]
        });
        let blocks = e.right.div_ceil(g.block.max(1)) as usize;
        let (row, depth) = (row as usize, depth as usize);
        let Some(s) = crate::d3d11caps::box_span(
            bx,
            (e.right, e.bottom, e.back),
            g.block,
            g.row_bytes / blocks.max(1),
            (row, depth),
            depth.saturating_mul(g.slices),
        ) else {
            return false;
        };
        let (arow, adepth) = (pitches.0 as usize, pitches.1 as usize);
        debug_assert!(
            (s.slices - 1) * adepth + (s.rows - 1) * arow + s.row_bytes
                <= crate::format::tight_footprint(
                    shape.format.0 as u32,
                    bx[3] - bx[0],
                    bx[4] - bx[1],
                    bx[5] - bx[2],
                    arow,
                    adepth,
                )
        );
        for z in 0..s.slices {
            for y in 0..s.rows {
                let mo = s.offset + z * depth + y * row;
                let ao = z * adepth + y * arow;
                // SAFETY: box_span kept every row inside the mapped copy (the map's slices
                // at its pitches); the caller's contract covers the app's side.
                unsafe {
                    let (mp, ap) = ((ptr as *mut u8).add(mo), app.add(ao));
                    if write {
                        std::ptr::copy_nonoverlapping(ap, mp, s.row_bytes);
                    } else {
                        std::ptr::copy_nonoverlapping(mp, ap, s.row_bytes);
                    }
                }
            }
        }
        drop(maps);
        if direct {
            // the box goes to the GPU now, tightly packed from the mapped copy's rows (the
            // app's pitches may be anything), in stream order
            let mut packed = Vec::with_capacity(s.row_bytes * s.rows * s.slices);
            for z in 0..s.slices {
                for y in 0..s.rows {
                    let ao = z * adepth + y * arow;
                    // SAFETY: the caller's contract: the app's rows at its pitches.
                    packed.extend_from_slice(unsafe {
                        std::slice::from_raw_parts(app.add(ao), s.row_bytes)
                    });
                }
            }
            let v = Volume {
                slice: Upload {
                    src: &packed,
                    src_pitch: s.row_bytes,
                    row_bytes: s.row_bytes,
                    rows: s.rows,
                    block: g.block,
                },
                slices: s.slices,
                depth_pitch: s.row_bytes * s.rows,
            };
            let b = gc::Box3 {
                left: bx[0],
                top: bx[1],
                front: bx[2],
                right: bx[3],
                bottom: bx[4],
                back: bx[5],
            };
            self.record(|r| {
                r.order_after_clears();
                r.update_volume(info.id, sub, Some(b), e, &v);
            });
        }
        true
    }
    /// SOSetTargets: the stream-output targets (unbinding the rest of the 4 slots, as
    /// D3D11 does); an offset of -1 appends after what the buffer was last given.
    fn so_set_targets(&self, n: u32, targets: *const Option<ID3D11Buffer>, offsets: *const u32) {
        let n = n.min(4) as usize;
        let bound = if targets.is_null() {
            &[][..]
        } else {
            // SAFETY: a non-null `targets` is the app's array of `n` buffer pointers (D3D11 caps
            // it at 4, as `n` is here).
            unsafe { std::slice::from_raw_parts(targets, n) }
        };
        let (mut ids, mut offs, mut sizes) = ([0u32; 4], [0u32; 4], [0u64; 4]);
        for i in 0..bound.len() {
            ids[i] = id_of!(Buffer, bound[i].as_ref());
            sizes[i] = bound[i]
                .as_ref()
                .and_then(|b| b.cast_object_ref::<Buffer>().ok())
                .map_or(0, |b| u64::from(b.desc.ByteWidth));
            if !offsets.is_null() {
                // SAFETY: the app passes `n` offsets.
                offs[i] = unsafe { *offsets.add(i) };
            }
        }
        self.bind(
            hold::SO,
            (0..4).map(|i| raw(bound.get(i).and_then(Option::as_ref))),
            |r| r.set_so_targets(ids, offs, sizes),
        );
    }
    fn so_get_targets(&self, n: u32, targets: *mut Option<ID3D11Buffer>) {
        if targets.is_null() {
            return;
        }
        for i in 0..n as usize {
            let v = if i < 4 { self.held(hold::SO + i) } else { None };
            // SAFETY: the app passes `n` writable slots.
            unsafe { targets.add(i).write(v) };
        }
    }
}

/// Plans `rects` against `view`'s mip extent (None for buffer views or missing shape).
pub(crate) fn rect_clear_plan_rtv(
    view: &ID3D11RenderTargetView,
    rects: &[[i32; 4]],
) -> Option<crate::clearpack::Plan> {
    let rtv = view.cast_object_ref::<Rtv>().ok()?;
    if rtv.desc.ViewDimension == D3D11_RTV_DIMENSION_BUFFER {
        return None;
    }
    let info = rtv.resource.with(resource_info)?;
    let shape = info.shape?;
    let v = rtv_wire(&rtv.desc, info.id);
    let g = shape.sub(v.mip);
    Some(crate::clearpack::plan(
        g.extent.right,
        g.extent.bottom,
        Some(rects),
    ))
}

/// Plans `rects` against `view`'s mip extent (None when the resource has no shape).
pub(crate) fn rect_clear_plan_dsv(
    view: &ID3D11DepthStencilView,
    rects: &[[i32; 4]],
) -> Option<crate::clearpack::Plan> {
    let dsv = view.cast_object_ref::<Dsv>().ok()?;
    let info = dsv.resource.with(resource_info)?;
    let shape = info.shape?;
    let v = dsv_wire(&dsv.desc, info.id);
    let g = shape.sub(v.mip);
    Some(crate::clearpack::plan(
        g.extent.right,
        g.extent.bottom,
        Some(rects),
    ))
}

/// Clears `rects` of `view` on `gpu` by drawing scissored triangles.
pub(crate) fn rect_clear_rtv(
    gpu: &Gpu,
    objs: &crate::recorder::RectClearObjects,
    view: &ID3D11RenderTargetView,
    color: [f32; 4],
    rects: &[[u32; 4]],
) {
    let Ok(rtv) = view.cast_object_ref::<Rtv>() else {
        return;
    };
    if rtv.desc.ViewDimension == D3D11_RTV_DIMENSION_BUFFER {
        return;
    }
    let Some(info) = rtv.resource.with(resource_info) else {
        return;
    };
    let Some(shape) = info.shape else {
        return;
    };
    let v = rtv_wire(&rtv.desc, info.id);
    let g = shape.sub(v.mip);
    let layers = match rtv.desc.ViewDimension {
        D3D11_RTV_DIMENSION_TEXTURE1DARRAY
        | D3D11_RTV_DIMENSION_TEXTURE2DARRAY
        | D3D11_RTV_DIMENSION_TEXTURE2DMSARRAY => {
            v.slices.min(info.slices.saturating_sub(v.first_slice))
        }
        D3D11_RTV_DIMENSION_TEXTURE3D => v.slices.min(g.extent.back.saturating_sub(v.first_slice)),
        _ => 1,
    };
    let format = rtv.desc.Format.0 as u32;
    let target = Target {
        view: rtv.id,
        format,
        samples: rtv.samples,
    };
    let (value, kind) = if crate::clearpack::is_integer(format) {
        let kind = if crate::clearpack::is_signed_integer(format) {
            crate::recorder::ColorKind::Sint
        } else {
            crate::recorder::ColorKind::Uint
        };
        (crate::clearpack::rtv_int_values(format, color), kind)
    } else {
        (color.map(f32::to_bits), crate::recorder::ColorKind::Float)
    };
    let _ = rec(gpu, |r| {
        r.clear_rects(
            objs,
            target,
            layers,
            (g.extent.right, g.extent.bottom),
            crate::recorder::RectClear::Color { value, kind },
            rects,
        );
    });
}

/// Clears `rects` of `view` on `gpu` by drawing scissored triangles.
pub(crate) fn rect_clear_dsv(
    gpu: &Gpu,
    objs: &crate::recorder::RectClearObjects,
    view: &ID3D11DepthStencilView,
    flags: u32,
    depth: f32,
    stencil: u8,
    rects: &[[u32; 4]],
) {
    let Ok(dsv) = view.cast_object_ref::<Dsv>() else {
        return;
    };
    let Some(info) = dsv.resource.with(resource_info) else {
        return;
    };
    let Some(shape) = info.shape else {
        return;
    };
    let v = dsv_wire(&dsv.desc, info.id);
    let g = shape.sub(v.mip);
    let layers = match dsv.desc.ViewDimension {
        D3D11_DSV_DIMENSION_TEXTURE1DARRAY
        | D3D11_DSV_DIMENSION_TEXTURE2DARRAY
        | D3D11_DSV_DIMENSION_TEXTURE2DMSARRAY => {
            v.slices.min(info.slices.saturating_sub(v.first_slice))
        }
        _ => 1,
    };
    let format = dsv.desc.Format.0 as u32;
    let flags = if matches!(format, 20 | 45) {
        flags & 3
    } else {
        flags & 1
    };
    let target = Target {
        view: dsv.id,
        format,
        samples: dsv.samples,
    };
    let _ = rec(gpu, |r| {
        r.clear_rects(
            objs,
            target,
            layers,
            (g.extent.right, g.extent.bottom),
            crate::recorder::RectClear::Depth {
                flags,
                depth,
                stencil,
            },
            rects,
        );
    });
}

impl Buffer_Impl {
    fn get_desc(&self, d: *mut D3D11_BUFFER_DESC) {
        if !d.is_null() {
            // SAFETY: out pointer per API.
            unsafe { *d = self.desc };
        }
    }
}

macro_rules! view_common {
    ($imp:ident, $desc:ty) => {
        impl $imp {
            fn get_device(&self, out: OutRef<ID3D11Device>) {
                let _ = out.write(Some(self.device.clone()));
            }
            fn get_resource(&self, out: OutRef<ID3D11Resource>) {
                let _ = out.write(self.resource.get());
            }
            fn get_desc(&self, d: *mut $desc) {
                if !d.is_null() {
                    // SAFETY: out pointer per API.
                    unsafe { *d = self.desc };
                }
            }
        }
    };
}
view_common!(Rtv_Impl, D3D11_RENDER_TARGET_VIEW_DESC);
view_common!(Srv_Impl, D3D11_SHADER_RESOURCE_VIEW_DESC);
view_common!(Dsv_Impl, D3D11_DEPTH_STENCIL_VIEW_DESC);
view_common!(Uav_Impl, D3D11_UNORDERED_ACCESS_VIEW_DESC);

// ---------------------------------------------------------------- null out-pointer guards

/// The out-pointer guards of every method windows-rs maps to a `Result<T>` (generated,
/// scripts/gen-retval-guards.py): a null out pointer gets the API's error instead of a
/// crash inside windows-rs.
#[rustfmt::skip]
pub(crate) mod retval_guards;

/// Puts `new` into each vtable slot (`vtable offset`, saving the original in `orig`),
/// once: a slot whose `orig` is already set was patched for this object type before.
pub(crate) fn patch_slots(iface: *mut c_void, slots: &[(usize, usize, &AtomicUsize)]) {
    use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
    static LOCK: Mutex<()> = Mutex::new(());
    let Ok(_g) = LOCK.lock() else { return };
    // SAFETY: the interface pointer's first word is its (static, ours) vtable; each slot
    // gets a function of the same signature that calls the saved original.
    unsafe {
        let vtbl = *(iface as *const *mut u8);
        for &(off, new, orig) in slots {
            if orig.load(Ordering::Acquire) != 0 {
                continue;
            }
            let slot = vtbl.add(off) as *mut usize;
            let mut old = PAGE_PROTECTION_FLAGS(0);
            if VirtualProtect(
                slot as *const c_void,
                size_of::<usize>(),
                PAGE_READWRITE,
                &mut old,
            )
            .is_err()
            {
                continue;
            }
            // the original first (Release), then the slot: a hook running on another
            // thread finds its original through `saved_slot`
            orig.store(*slot, Ordering::Release);
            AtomicUsize::from_ptr(slot).store(new, Ordering::Release);
            let mut tmp = PAGE_PROTECTION_FLAGS(0);
            let _ = VirtualProtect(slot as *const c_void, size_of::<usize>(), old, &mut tmp);
        }
    }
}

/// The original function a patched vtable slot saved. A hook may run on another thread
/// as soon as its slot is written; the original is stored first (Release) and never
/// cleared, so a hook that does not see it yet waits the few instructions until it does.
pub(crate) fn saved_slot(orig: &AtomicUsize) -> usize {
    loop {
        let v = orig.load(Ordering::Acquire);
        if v != 0 {
            return v;
        }
        std::hint::spin_loop();
    }
}

/// CheckFormatSupport also reports 0 for an unsupported format (the Result-returning
/// implementation cannot write it).
static ORIG_CFS: AtomicUsize = AtomicUsize::new(0);
type CfsFn = unsafe extern "system" fn(*mut c_void, DXGI_FORMAT, *mut u32) -> HRESULT;

unsafe extern "system" fn zeroing_cfs(this: *mut c_void, f: DXGI_FORMAT, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null out pointer; then the saved original.
    unsafe {
        *out = 0;
        std::mem::transmute::<usize, CfsFn>(saved_slot(&ORIG_CFS))(this, f, out)
    }
}

// ---------------------------------------------------------------- device <-> context cycle
//
// The device owns its immediate context and the context holds the device, so neither count
// reaches 0 by itself. D3D11 frees both once the app's references are gone: the last app
// Release, through the device or through the context, drops the device's context.

type RefFn = unsafe extern "system" fn(*mut c_void) -> u32;
static ORIG_DEV_RELEASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_DXGI_DEV_RELEASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_CTX_RELEASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_ANN_RELEASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_MT_RELEASE: AtomicUsize = AtomicUsize::new(0);

/// Where the arguments of an indirect call lie in its buffer (`crate::indirect::range`).
fn indirect_range(
    args: &Ref<ID3D11Buffer>,
    offset: u32,
    len: u32,
) -> std::result::Result<std::ops::Range<usize>, crate::indirect::Refused> {
    let b = args
        .as_ref()
        .and_then(|b| b.cast_object_ref::<Buffer>().ok())
        .ok_or(crate::indirect::Refused::NoBuffer)?;
    crate::indirect::range(offset, len, b.desc.ByteWidth)
}

/// Logs a refused indirect call once per method and reason (it runs nothing).
fn refused_indirect(what: &'static str, why: crate::indirect::Refused) {
    static SEEN: Mutex<Vec<(&'static str, crate::indirect::Refused)>> = Mutex::new(Vec::new());
    if let Ok(mut s) = SEEN.lock()
        && !s.contains(&(what, why))
    {
        s.push((what, why));
        log_line(&format!(
            "{what}: arguments refused ({why:?}), nothing drawn"
        ));
    }
}

/// The current count of a COM object of ours (taken and given back on the object itself,
/// not through a vtable whose Release is hooked).
fn own_count<T: IUnknownImpl>(o: &T) -> u32 {
    if refs::count_word(o).load(Ordering::Acquire) == 0 {
        // a shell `refs::bury` kept: taking it again would free it
        return 0;
    }
    let n = o.AddRef();
    // SAFETY: gives back the reference just taken.
    unsafe { T::Release(o as *const T as *mut T) };
    n.saturating_sub(1)
}

/// Device references the app does not see (D3D11's app-visible count): the immediate
/// context's while only the device holds the context, and one per object only the context
/// still keeps (bound after the app released it: D3D11 keeps such objects alive without
/// counting them on the device). Called with the device's context lock held (`ctx`), the
/// lock every release decision is made under (lock order: the device's context, then the
/// context's state object, render targets, predicate and parked states, then the reference
/// tally; never the recorder, the lock every context call takes).
///
/// The objects' counts are read under the reference tally's lock (`refs::kept_of_device`:
/// the few objects the locks above keep, and the device's candidates, live while tallied),
/// with no reference taken through a hooked slot: a reference of our own visible to another thread's release would count as
/// the app's there (the object's last app release reporting 1, nothing deciding again: a
/// leaked device, 2026-10-18).
/// `ctx_extra`: references on the context the caller holds for itself (not the app's).
/// `raw`: the device's count the caller compares the answer with (`refs::kept_of_device`
/// skips its walk when that count is above anything the answer could hide).
fn hidden_refs(
    d: &Device_Impl,
    ctx: &Option<ID3D11DeviceContext>,
    ctx_extra: u32,
    raw: u32,
) -> u32 {
    let Some(cx) = ctx
        .as_ref()
        .and_then(|c| c.cast_object_ref::<Context>().ok())
    else {
        d.hidden_kept.store(0, Ordering::Relaxed);
        return 0;
    };
    let context = u32::from(own_count(cx) == 1 + ctx_extra);
    // lock order of SwapDeviceContextState: the state object, then (not taken here) the
    // recorder's, then the render targets' and the predicate's
    let active = cx.state_object.lock().unwrap_or_else(|e| e.into_inner());
    let rtvs = cx.rtvs.lock().unwrap_or_else(|e| e.into_inner());
    let pred = cx.predication.lock().unwrap_or_else(|e| e.into_inner());
    // ExecuteCommandList(restore): the context's own state, parked while the list runs
    let saved = cx.restoring.lock().unwrap_or_else(|e| e.into_inner());
    // The objects the context holds that the app may never have held: its render target
    // list, its predicate, its active state object (which holds the device: after Wine
    // d2d's Swap(own, &prev) .. Swap(prev, NULL); Release(prev) only the context keeps it),
    // and those of a state parked by ExecuteCommandList(restore). Every other object only
    // the context keeps is one of the device's candidates (`refs::kept_of_device`), so
    // no hold slot is read and the recorder lock is not taken. An object moving between
    // the context's slots and a parked state is a candidate when it counts (the app let it
    // go while bound), so a move half done on another thread is not missed.
    let few = || {
        rtvs.iter()
            .flatten()
            .map(|v| v.as_raw() as usize)
            .chain(pred.0.iter().map(|q| q.as_raw() as usize))
            .chain(active.iter().map(|s| s.as_raw() as usize))
            .chain(saved.iter().flat_map(|p| {
                p.rtvs
                    .iter()
                    .flatten()
                    .map(|v| v.as_raw() as usize)
                    .chain(p.predication.0.iter().map(|q| q.as_raw() as usize))
            }))
    };
    let device = d as *const Device_Impl as usize;
    #[cfg(not(test))]
    let kept = refs::kept_of_device(few(), device, raw);
    // tests cross-check the answer with the walk over every slot, when the recorder lock is
    // free (try_lock: no lock order)
    #[cfg(test)]
    let kept = match (!NO_CROSS_CHECK.with(|c| c.get()))
        .then(|| cx.gpu.try_lock().ok())
        .flatten()
    {
        Some(gpu) => {
            let holds = &gpu.holds;
            // lean holds keep no identities: the same sets from the held pointers (each live
            // while held), with the identity `bind` gives them
            let built: Vec<crate::fasthash::FastMap<usize, u32>> = if crate::recorder::holds_lean()
            {
                std::iter::once(holds)
                    .chain(saved.iter().map(|p| &p.holds))
                    .map(|h| {
                        let mut m = crate::fasthash::FastMap::default();
                        for &p in h.ptrs.iter().filter(|&&p| p != 0) {
                            *m.entry(refs::hold_id(p).0).or_insert(0) += 1;
                        }
                        m
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let sets: Vec<&crate::fasthash::FastMap<usize, u32>> = if crate::recorder::holds_lean()
            {
                built.iter().collect()
            } else {
                std::iter::once(&holds.set)
                    .chain(saved.iter().map(|p| &p.holds.set))
                    .collect()
            };
            let mut slots = std::iter::once(holds)
                .chain(saved.iter().map(|p| &p.holds))
                .flat_map(|h| h.ptrs.iter().copied());
            refs::kept_of_device(few(), device, raw, Some((&sets, &mut slots)))
        }
        None => refs::kept_of_device(few(), device, raw, None),
    };
    drop((saved, pred, rtvs, active));
    let kept = match kept {
        Ok(k) => {
            d.hidden_kept.store(k, Ordering::Relaxed);
            k
        }
        // the walk skipped: the most it could hide, so the count reported is a lower bound
        // of the app's (at least 1: `raw` is above it); AddRef reports the same bound
        Err(bound) => {
            d.hidden_kept.store(bound, Ordering::Relaxed);
            bound
        }
    };
    context + kept
}

#[cfg(test)]
thread_local! {
    /// A test thread's device decisions skip the cross-check walk (it holds the recorder lock
    /// for the walk over every slot, which the product decision never takes): the fairness
    /// test measures the product decision.
    pub(crate) static NO_CROSS_CHECK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The device object behind one of its interface pointers.
///
/// # Safety
/// `this` is called through one of our device's vtables (a live reference).
unsafe fn device_of(this: *mut c_void) -> Option<*const Device_Impl> {
    // SAFETY: per the contract.
    unsafe { IUnknown::from_raw_borrowed(&this) }
        .and_then(|u| u.cast_object_ref::<Device>().ok())
        .map(|d| d as *const Device_Impl)
}

/// A device Release: reports the app-visible count; when that reaches 0 the context goes
/// (and with it the objects only it kept, and the device).
///
/// The decision is made under the device's context lock, and a reference of our own
/// (taken on the object, not through a hooked vtable) keeps the device alive across it:
/// without it a Release on another thread (through an interface we do not hook, such as
/// the identity IUnknown) could free the device between the original Release and the
/// checks. The own reference is given back under the lock whenever that cannot free the
/// device, so a release that waits for the lock sees no foreign reference in the count.
unsafe fn device_release(this: *mut c_void, orig: &AtomicUsize) -> u32 {
    // SAFETY: the saved original slot.
    let orig = unsafe { std::mem::transmute::<usize, RefFn>(saved_slot(orig)) };
    // SAFETY: called through one of our device's vtables.
    let Some(dp) = (unsafe { device_of(this) }) else {
        // SAFETY: the original Release.
        return unsafe { orig(this) };
    };
    // SAFETY: the caller's reference (not yet given back) keeps the device.
    let d = unsafe { &*dp };
    let mut guard = d.context.lock().unwrap_or_else(|e| e.into_inner());
    d.AddRef();
    // SAFETY: the original Release; our own reference keeps the device.
    let left = unsafe { orig(this) }.saturating_sub(1);
    if left == 0 {
        // the last reference: our own one frees the device (after the lock)
        drop(guard);
        // SAFETY: gives back the reference taken above.
        unsafe { Device_Impl::Release(dp as *mut Device_Impl) };
        return 0;
    }
    let hidden = hidden_refs(d, &guard, 0, left);
    let only_device = guard
        .as_ref()
        .and_then(|c| c.cast_object_ref::<Context>().ok())
        .is_some_and(|cx| own_count(cx) == 1);
    if left > hidden || !only_device {
        // SAFETY: gives back the reference taken above; `left` >= 1 others remain.
        unsafe { Device_Impl::Release(dp as *mut Device_Impl) };
        drop(guard);
        return if left > hidden { left - hidden } else { left };
    }
    // the app's last reference: the context's release frees the rest
    let ctx = guard.take();
    drop(guard);
    drop(ctx);
    // SAFETY: gives back the reference taken above (frees the device when the context
    // and the objects only it kept are gone).
    unsafe { Device_Impl::Release(dp as *mut Device_Impl) };
    0
}

/// A device AddRef: reports the app-visible count. Cheap (no walk over the context's
/// bindings): the context's reference is checked when its lock is free, the objects only
/// the context keeps are the count of the last release decision. That part may be stale
/// (bindings changed since): AddRef's return value is informational in COM, and the
/// Release that matters recomputes it exactly under the lock.
unsafe fn device_add_ref(this: *mut c_void, orig: &AtomicUsize) -> u32 {
    // SAFETY: the saved original slot.
    let orig = unsafe { std::mem::transmute::<usize, RefFn>(saved_slot(orig)) };
    // SAFETY: the original AddRef.
    let n = unsafe { orig(this) };
    // SAFETY: called through one of our device's vtables; the reference just taken keeps it.
    let Some(d) = (unsafe { device_of(this) }).map(|d| unsafe { &*d }) else {
        return n;
    };
    let context = d.context.try_lock().ok().is_some_and(|g| {
        g.as_ref()
            .and_then(|c| c.cast_object_ref::<Context>().ok())
            .is_some_and(|cx| own_count(cx) == 1)
    });
    n.saturating_sub(u32::from(context) + d.hidden_kept.load(Ordering::Relaxed))
        .max(1)
}

static ORIG_DEV_ADDREF: AtomicUsize = AtomicUsize::new(0);
static ORIG_DXGI_DEV_ADDREF: AtomicUsize = AtomicUsize::new(0);
static ORIG_D10_DEV_ADDREF: AtomicUsize = AtomicUsize::new(0);
static ORIG_D10_MT_ADDREF: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn device_add_ref_d3d(this: *mut c_void) -> u32 {
    // SAFETY: called through the device's ID3D11Device1 vtable.
    unsafe { device_add_ref(this, &ORIG_DEV_ADDREF) }
}
unsafe extern "system" fn device_add_ref_dxgi(this: *mut c_void) -> u32 {
    // SAFETY: called through the device's IDXGIDevice3 vtable.
    unsafe { device_add_ref(this, &ORIG_DXGI_DEV_ADDREF) }
}
unsafe extern "system" fn device_add_ref_d10(this: *mut c_void) -> u32 {
    // SAFETY: called through the device's ID3D10Device1 vtable.
    unsafe { device_add_ref(this, &ORIG_D10_DEV_ADDREF) }
}
unsafe extern "system" fn device_add_ref_d10_mt(this: *mut c_void) -> u32 {
    // SAFETY: called through the device's ID3D10Multithread vtable.
    unsafe { device_add_ref(this, &ORIG_D10_MT_ADDREF) }
}

unsafe extern "system" fn device_release_d3d(this: *mut c_void) -> u32 {
    // SAFETY: called through the device's ID3D11Device1 vtable.
    unsafe { device_release(this, &ORIG_DEV_RELEASE) }
}

static ORIG_D10_DEV_RELEASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_D10_MT_RELEASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_DEV_QI: AtomicUsize = AtomicUsize::new(0);
static ORIG_DXGI_DEV_QI: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn device_release_d10(this: *mut c_void) -> u32 {
    // SAFETY: called through the device's ID3D10Device1 vtable.
    unsafe { device_release(this, &ORIG_D10_DEV_RELEASE) }
}

unsafe extern "system" fn device_release_d10_mt(this: *mut c_void) -> u32 {
    // SAFETY: called through the device's ID3D10Multithread vtable.
    unsafe { device_release(this, &ORIG_D10_MT_RELEASE) }
}

type QiFn = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;

/// QueryInterface of a D3D11 device: ID3D11On12Device(1, 2) only on the device
/// D3D11On12CreateDevice handed out (Windows answers E_NOINTERFACE on a plain one, and overlays
/// and capture hooks probe it to tell 11on12 apart); ID3D10Device(1) only when the device is a D3D10 one
/// too, or once a Direct2D render target was made on it (Wine's d2d1 tests, which pass on
/// Windows, get ID3D10Device from such a device's IDXGIDevice; Wine's d3d11 tests expect
/// E_NOINTERFACE from a plain one). Inferred from those tests; not tied to
/// D3D11_CREATE_DEVICE_BGRA_SUPPORT, which most Direct2D, DirectComposition and browser
/// apps set while hooks probe ID3D10Device to tell the APIs apart.
unsafe fn device_qi(
    this: *mut c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
    orig: &AtomicUsize,
) -> HRESULT {
    // SAFETY: the saved original slot.
    let orig = unsafe { std::mem::transmute::<usize, QiFn>(saved_slot(orig)) };
    use windows::Win32::Graphics::Direct3D11on12::{
        ID3D11On12Device, ID3D11On12Device1, ID3D11On12Device2,
    };
    // SAFETY: the caller's GUID pointer (or null).
    let g = unsafe { riid.as_ref() };
    let d10 = g.is_some_and(|g| {
        *g == windows::Win32::Graphics::Direct3D10::ID3D10Device::IID || *g == ID3D10Device1::IID
    });
    let on12 = g.is_some_and(|g| {
        *g == ID3D11On12Device::IID || *g == ID3D11On12Device1::IID || *g == ID3D11On12Device2::IID
    });
    if d10 || on12 {
        // SAFETY: called through one of our device's vtables.
        let on = unsafe { IUnknown::from_raw_borrowed(&this) }
            .and_then(|u| u.cast_object_ref::<Device>().ok())
            .is_some_and(|d| {
                if on12 {
                    d.on12.load(Ordering::Relaxed)
                } else {
                    d.d3d10.load(Ordering::Relaxed) || d.d2d.load(Ordering::Relaxed)
                }
            });
        if !on {
            if !out.is_null() {
                // SAFETY: out pointer per QueryInterface.
                unsafe { *out = std::ptr::null_mut() };
            }
            return E_NOINTERFACE;
        }
    }
    // SAFETY: the original QueryInterface.
    unsafe { orig(this, riid, out) }
}

unsafe extern "system" fn device_qi_d3d(
    this: *mut c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: called through the device's ID3D11Device1 vtable.
    unsafe { device_qi(this, riid, out, &ORIG_DEV_QI) }
}

unsafe extern "system" fn device_qi_dxgi(
    this: *mut c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: called through the device's IDXGIDevice3 vtable.
    unsafe { device_qi(this, riid, out, &ORIG_DXGI_DEV_QI) }
}

unsafe extern "system" fn device_release_dxgi(this: *mut c_void) -> u32 {
    // SAFETY: called through the device's IDXGIDevice3 vtable.
    unsafe { device_release(this, &ORIG_DXGI_DEV_RELEASE) }
}

/// A context Release: when only the device holds the context afterwards and only the
/// context holds the device, the device drops its context and both go.
///
/// The whole Release runs under the device's context lock, the lock every release
/// decision is made under, and the reference of our own that keeps the context alive
/// across the checks is taken and given back inside it (except when it frees the
/// context). Outside the lock it would inflate the context's count for a device release
/// deciding meanwhile: with the app's last device and context references released on two
/// threads, the context release could decline while the device still had its app
/// reference, and the device release, seeing the context release's own reference still
/// held, take it for the app's and decline too: nobody reported 0 and the pair leaked
/// (check.sh, 2026-10-18).
unsafe fn context_release(this: *mut c_void, orig: &AtomicUsize) -> u32 {
    // SAFETY: the saved original slot.
    let orig = unsafe { std::mem::transmute::<usize, RefFn>(saved_slot(orig)) };
    // SAFETY: called through one of our context's vtables.
    let Some(cp) = (unsafe { IUnknown::from_raw_borrowed(&this) })
        .and_then(|u| u.cast_object_ref::<Context>().ok())
        .map(|c| c as *const Context_Impl)
    else {
        // SAFETY: the original Release.
        return unsafe { orig(this) };
    };
    // SAFETY: the caller's reference (not yet given back) keeps the context, and the
    // context its device.
    let ctx = unsafe { &*cp };
    let Ok(dev) = ctx.device.cast_object_ref::<Device>() else {
        // SAFETY: the original Release.
        return unsafe { orig(this) };
    };
    let dp = dev as *const Device_Impl;
    // SAFETY: as above; `dev` is not used once the context may be gone.
    let mut guard = unsafe { &*dp }
        .context
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    ctx.AddRef();
    // SAFETY: the original Release; our own reference keeps the context.
    let left = unsafe { orig(this) }.saturating_sub(1);
    // SAFETY: gives back the reference taken above.
    let give_back = || unsafe { Context_Impl::Release(cp as *mut Context_Impl) };
    if left == 0 {
        // the last reference: our own one frees the context (and with it its device
        // reference, whose release takes the lock), after the lock
        drop(guard);
        give_back();
        return 0;
    }
    if left != 1 {
        // others hold it: giving ours back cannot free it
        give_back();
        return left;
    }
    // SAFETY: the context (our reference) holds the device.
    let dev = unsafe { &*dp };
    // the device's references are the context's and those the app does not see
    let mine = guard
        .as_ref()
        .and_then(|c| c.cast_object_ref::<Context>().ok())
        .is_some_and(|c| std::ptr::eq(c, cp));
    // our own reference on the context is not the app's
    // one read for the bound and the comparison (`refs::kept_of_device`)
    let raw = own_count(dev);
    let hidden = if mine {
        hidden_refs(dev, &guard, 1, raw)
    } else {
        0
    };
    if !mine || raw > hidden {
        // declined: our reference goes back inside the lock (the device's holds the context)
        give_back();
        drop(guard);
        #[cfg(test)]
        release_tests::pause_after_context_decline();
        return left;
    }
    let c = guard.take();
    drop(guard);
    drop(c);
    give_back();
    0
}

unsafe extern "system" fn context_release_d3d(this: *mut c_void) -> u32 {
    // SAFETY: called through the context's ID3D11DeviceContext1 vtable.
    unsafe { context_release(this, &ORIG_CTX_RELEASE) }
}

unsafe extern "system" fn context_release_mt(this: *mut c_void) -> u32 {
    // SAFETY: called through the context's ID3D11Multithread vtable.
    unsafe { context_release(this, &ORIG_MT_RELEASE) }
}

unsafe extern "system" fn context_release_ann(this: *mut c_void) -> u32 {
    // SAFETY: called through the context's ID3DUserDefinedAnnotation vtable.
    unsafe { context_release(this, &ORIG_ANN_RELEASE) }
}

static ORIG_CTX_UNK_RELEASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_DEV_UNK_RELEASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_DEV_UNK_ADDREF: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn context_release_unk(this: *mut c_void) -> u32 {
    // SAFETY: called through the context's identity IUnknown vtable.
    unsafe { context_release(this, &ORIG_CTX_UNK_RELEASE) }
}
unsafe extern "system" fn device_release_unk(this: *mut c_void) -> u32 {
    // SAFETY: called through the device's identity IUnknown vtable.
    unsafe { device_release(this, &ORIG_DEV_UNK_RELEASE) }
}
unsafe extern "system" fn device_add_ref_unk(this: *mut c_void) -> u32 {
    // SAFETY: called through the device's identity IUnknown vtable.
    unsafe { device_add_ref(this, &ORIG_DEV_UNK_ADDREF) }
}

/// The identity IUnknown of an object (its own vtable, separate from its interfaces').
fn identity_unknown<I: Interface>(i: &I) -> Option<IUnknown> {
    i.cast::<IUnknown>().ok()
}

fn hook_context_release(ctx: &ID3D11DeviceContext1) {
    // the last reference may go through any interface, the identity IUnknown too
    if let Some(u) = identity_unknown(ctx) {
        patch_slots(
            u.as_raw(),
            &[(
                std::mem::offset_of!(windows_core::IUnknown_Vtbl, Release),
                context_release_unk as *const () as usize,
                &ORIG_CTX_UNK_RELEASE,
            )],
        );
    }
    patch_slots(
        ctx.as_raw(),
        &[(
            std::mem::offset_of!(ID3D11DeviceContext1_Vtbl, base__.base__.base__.Release),
            context_release_d3d as *const () as usize,
            &ORIG_CTX_RELEASE,
        )],
    );
    if let Ok(a) = ctx.cast::<ID3DUserDefinedAnnotation>() {
        patch_slots(
            a.as_raw(),
            &[(
                std::mem::offset_of!(ID3DUserDefinedAnnotation_Vtbl, base__.Release),
                context_release_ann as *const () as usize,
                &ORIG_ANN_RELEASE,
            )],
        );
    }
    if let Ok(m) = ctx.cast::<ID3D11Multithread>() {
        patch_slots(
            m.as_raw(),
            &[(
                std::mem::offset_of!(ID3D11Multithread_Vtbl, base__.Release),
                context_release_mt as *const () as usize,
                &ORIG_MT_RELEASE,
            )],
        );
    }
}

fn guard_null_retvals(dev: &ID3D11Device1) {
    if let Ok(u) = dev.cast::<IUnknown>() {
        retval_guards::install_Device(&u);
    }
    // the last reference may go through any interface, the identity IUnknown too
    if let Some(u) = identity_unknown(dev) {
        patch_slots(
            u.as_raw(),
            &[
                (
                    std::mem::offset_of!(windows_core::IUnknown_Vtbl, Release),
                    device_release_unk as *const () as usize,
                    &ORIG_DEV_UNK_RELEASE,
                ),
                (
                    std::mem::offset_of!(windows_core::IUnknown_Vtbl, AddRef),
                    device_add_ref_unk as *const () as usize,
                    &ORIG_DEV_UNK_ADDREF,
                ),
            ],
        );
    }
    patch_slots(
        dev.as_raw(),
        &[
            (
                std::mem::offset_of!(ID3D11Device1_Vtbl, base__.base__.Release),
                device_release_d3d as *const () as usize,
                &ORIG_DEV_RELEASE,
            ),
            (
                std::mem::offset_of!(ID3D11Device1_Vtbl, base__.base__.AddRef),
                device_add_ref_d3d as *const () as usize,
                &ORIG_DEV_ADDREF,
            ),
        ],
    );
    if let Ok(d) = dev.cast::<IDXGIDevice3>() {
        patch_slots(
            d.as_raw(),
            &[
                (
                    std::mem::offset_of!(
                        IDXGIDevice3_Vtbl,
                        base__.base__.base__.base__.base__.Release
                    ),
                    device_release_dxgi as *const () as usize,
                    &ORIG_DXGI_DEV_RELEASE,
                ),
                (
                    std::mem::offset_of!(
                        IDXGIDevice3_Vtbl,
                        base__.base__.base__.base__.base__.QueryInterface
                    ),
                    device_qi_dxgi as *const () as usize,
                    &ORIG_DXGI_DEV_QI,
                ),
                (
                    std::mem::offset_of!(
                        IDXGIDevice3_Vtbl,
                        base__.base__.base__.base__.base__.AddRef
                    ),
                    device_add_ref_dxgi as *const () as usize,
                    &ORIG_DXGI_DEV_ADDREF,
                ),
            ],
        );
    }
    patch_slots(
        dev.as_raw(),
        &[(
            std::mem::offset_of!(ID3D11Device1_Vtbl, base__.base__.QueryInterface),
            device_qi_d3d as *const () as usize,
            &ORIG_DEV_QI,
        )],
    );
    // the D3D10 views of the device (QueryInterface for them is gated above; cast_object_ref
    // reaches them regardless)
    if let Ok(d) = dev.cast_object_ref::<Device>() {
        let d10: ID3D10Device1 = d.to_interface();
        patch_slots(
            d10.as_raw(),
            &[
                (
                    std::mem::offset_of!(
                        windows::Win32::Graphics::Direct3D10::ID3D10Device1_Vtbl,
                        base__.base__.Release
                    ),
                    device_release_d10 as *const () as usize,
                    &ORIG_D10_DEV_RELEASE,
                ),
                (
                    std::mem::offset_of!(
                        windows::Win32::Graphics::Direct3D10::ID3D10Device1_Vtbl,
                        base__.base__.AddRef
                    ),
                    device_add_ref_d10 as *const () as usize,
                    &ORIG_D10_DEV_ADDREF,
                ),
            ],
        );
        let mt: ID3D10Multithread = d.to_interface();
        patch_slots(
            mt.as_raw(),
            &[
                (
                    std::mem::offset_of!(
                        windows::Win32::Graphics::Direct3D10::ID3D10Multithread_Vtbl,
                        base__.Release
                    ),
                    device_release_d10_mt as *const () as usize,
                    &ORIG_D10_MT_RELEASE,
                ),
                (
                    std::mem::offset_of!(
                        windows::Win32::Graphics::Direct3D10::ID3D10Multithread_Vtbl,
                        base__.AddRef
                    ),
                    device_add_ref_d10_mt as *const () as usize,
                    &ORIG_D10_MT_ADDREF,
                ),
            ],
        );
    }
    patch_slots(
        dev.as_raw(),
        &[(
            std::mem::offset_of!(ID3D11Device1_Vtbl, base__.CheckFormatSupport),
            zeroing_cfs as *const () as usize,
            &ORIG_CFS,
        )],
    );
}

// ---------------------------------------------------------------- exports

fn new_factory() -> IDXGIFactory2 {
    let f: IDXGIFactory7 = Factory {
        private: Private::default(),
    }
    .into();
    if let Ok(u) = f.cast::<IUnknown>() {
        retval_guards::install_Factory(&u);
        hotpatch::factory(&u);
    }
    f.into()
}

// Internal users call new_factory, never the exports.

#[unsafe(no_mangle)]
pub unsafe extern "system" fn CreateDXGIFactory2(
    flags: u32,
    riid: *const GUID,
    pp: *mut *mut c_void,
) -> HRESULT {
    hotpatch::through_new_detour!(
        Dxgi,
        "CreateDXGIFactory2",
        unsafe extern "system" fn(u32, *const GUID, *mut *mut c_void) -> HRESULT,
        flags,
        riid,
        pp,
    );
    let _ = flags;
    #[cfg(target_arch = "x86")]
    {
        // SAFETY: the export's own arguments.
        let hook = unsafe {
            crate::wow64face::rt::create(
                vmmate_d3d_w64abi::probe_kind::FACTORY2,
                &[flags, riid as u32, pp as u32],
            )
        };
        if let Some(hr) = hook {
            return HRESULT(hr);
        }
    }
    // SAFETY: riid/pp from the caller.
    unsafe { new_factory().query(riid, pp) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn CreateDXGIFactory1(
    riid: *const GUID,
    pp: *mut *mut c_void,
) -> HRESULT {
    hotpatch::through_new_detour!(
        Dxgi,
        "CreateDXGIFactory1",
        unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT,
        riid,
        pp,
    );
    #[cfg(target_arch = "x86")]
    {
        // SAFETY: the export's own arguments.
        let hook = unsafe {
            crate::wow64face::rt::create(
                vmmate_d3d_w64abi::probe_kind::FACTORY,
                &[riid as u32, pp as u32],
            )
        };
        if let Some(hr) = hook {
            return HRESULT(hr);
        }
    }
    // SAFETY: riid/pp from the caller.
    unsafe { new_factory().query(riid, pp) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn CreateDXGIFactory(
    riid: *const GUID,
    pp: *mut *mut c_void,
) -> HRESULT {
    hotpatch::through_new_detour!(
        Dxgi,
        "CreateDXGIFactory",
        unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT,
        riid,
        pp,
    );
    #[cfg(target_arch = "x86")]
    {
        // SAFETY: the export's own arguments.
        let hook = unsafe {
            crate::wow64face::rt::create(
                vmmate_d3d_w64abi::probe_kind::FACTORY,
                &[riid as u32, pp as u32],
            )
        };
        if let Some(hr) = hook {
            return HRESULT(hr);
        }
    }
    // SAFETY: riid/pp from the caller.
    unsafe { new_factory().query(riid, pp) }
}

/// The highest level we support (11_0) from the app's list, or None.
fn pick_level(levels: *const D3D_FEATURE_LEVEL, n: u32) -> Option<D3D_FEATURE_LEVEL> {
    if levels.is_null() || n == 0 {
        return Some(D3D_FEATURE_LEVEL_11_0);
    }
    // SAFETY: the app passes `n` levels.
    let list = unsafe { std::slice::from_raw_parts(levels, n as usize) };
    list.iter()
        .copied()
        .find(|l| l.0 <= D3D_FEATURE_LEVEL_11_0.0)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D11CreateDevice(
    adapter: *mut c_void,
    driver: D3D_DRIVER_TYPE,
    software: HMODULE,
    flags: u32,
    levels: *const D3D_FEATURE_LEVEL,
    nlevels: u32,
    sdk: u32,
    device: *mut *mut c_void,
    level_out: *mut D3D_FEATURE_LEVEL,
    context: *mut *mut c_void,
) -> HRESULT {
    hotpatch::through_new_detour!(
        D3d11,
        "D3D11CreateDevice",
        unsafe extern "system" fn(
            *mut c_void,
            D3D_DRIVER_TYPE,
            HMODULE,
            u32,
            *const D3D_FEATURE_LEVEL,
            u32,
            u32,
            *mut *mut c_void,
            *mut D3D_FEATURE_LEVEL,
            *mut *mut c_void,
        ) -> HRESULT,
        adapter,
        driver,
        software,
        flags,
        levels,
        nlevels,
        sdk,
        device,
        level_out,
        context,
    );
    #[cfg(target_arch = "x86")]
    {
        let block = [
            adapter as u32,
            driver.0 as u32,
            software.0 as u32,
            flags,
            levels as u32,
            nlevels,
            sdk,
            device as u32,
            level_out as u32,
            context as u32,
        ];
        // SAFETY: the export's own arguments.
        let hook =
            unsafe { crate::wow64face::rt::create(vmmate_d3d_w64abi::probe_kind::DEVICE, &block) };
        if let Some(hr) = hook {
            if device.is_null() && hr == S_FALSE.0 && driver != D3D_DRIVER_TYPE_NULL {
                let probe = probe_executor_capability("D3D11CreateDevice", !adapter.is_null());
                if probe.is_err() {
                    // SAFETY: optional out pointers per API; the provider wrote feature level and
                    // 0 for context on validate-only, never a live object.
                    unsafe {
                        if !level_out.is_null() {
                            *level_out = D3D_FEATURE_LEVEL(0);
                        }
                        if !context.is_null() {
                            *context = std::ptr::null_mut();
                        }
                    }
                    return probe;
                }
            }
            if !adapter.is_null() && hr < 0 {
                for out in [device, context].into_iter().filter(|&p| !p.is_null()) {
                    let _ = crate::wow64face::rt::InProc.write(out as u32, &0u32.to_le_bytes());
                }
            }
            return HRESULT(hr);
        }
    }
    // SAFETY: the export's own arguments.
    unsafe {
        create_device_i686(
            adapter, driver, software, flags, levels, nlevels, sdk, device, level_out, context,
        )
    }
}

/// Today's i686/x64 device creation, the body of D3D11CreateDevice (internal callers use it so they
/// never reach the WoW64 native probe: D3D10 and D3D11On12 devices stay i686).
#[allow(
    clippy::too_many_arguments,
    reason = "D3D11CreateDevice's own parameter list"
)]
pub(crate) unsafe extern "system" fn create_device_i686(
    adapter: *mut c_void,
    driver: D3D_DRIVER_TYPE,
    _software: HMODULE,
    flags: u32,
    levels: *const D3D_FEATURE_LEVEL,
    nlevels: u32,
    _sdk: u32,
    device: *mut *mut c_void,
    level_out: *mut D3D_FEATURE_LEVEL,
    context: *mut *mut c_void,
) -> HRESULT {
    crate::prof::init();
    diag::init();
    fastcast::prepare();
    // SAFETY: optional out pointers per API (null on every failure).
    unsafe {
        if !device.is_null() {
            *device = std::ptr::null_mut();
        }
        if !context.is_null() {
            *context = std::ptr::null_mut();
        }
    }
    let picked = pick_level(levels, nlevels);
    if std::env::var_os("VMMATE_D3D_LOG").is_some() {
        let list: Vec<u32> = if levels.is_null() {
            vec![]
        } else {
            // SAFETY: the app passes `nlevels` levels.
            unsafe { std::slice::from_raw_parts(levels, nlevels as usize) }
                .iter()
                .map(|l| l.0 as u32)
                .collect()
        };
        log_line(&format!(
            "D3D11CreateDevice(driver {}, flags {flags:#x}, levels {list:x?}) -> {:x?}",
            driver.0,
            picked.map(|l| l.0)
        ));
    }
    let Some(level) = picked else {
        return E_INVALIDARG;
    };
    let adapter: IDXGIAdapter1 = if adapter.is_null() {
        // SAFETY: plain COM call on our own factory.
        match unsafe { new_factory().EnumAdapters1(0) } {
            Ok(a) => a,
            Err(e) => return e.code(),
        }
    } else {
        // SAFETY: the app passes an IDXGIAdapter.
        match unsafe { IDXGIAdapter::from_raw_borrowed(&adapter) }
            .map(|a| a.cast::<IDXGIAdapter1>())
        {
            Some(Ok(a)) => a,
            _ => return E_INVALIDARG,
        }
    };
    let Some((gpu, executor, fence_wait)) = new_gpu() else {
        return E_OUTOFMEMORY;
    };
    if refuses_without_executor(require_executor(), executor, driver) {
        drop(gpu);
        log_line(&format!(
            "D3D11CreateDevice(driver {}) refused (DXGI_ERROR_UNSUPPORTED): no GPU executor \
             attached (winemagic.drv or its magic_gpu_attach missing, or the attach failed: see \
             the winemagic gpu line); VMMATE_D3D11_REQUIRE_EXECUTOR=0 restores a device without one",
            driver.0
        ));
        return DXGI_ERROR_UNSUPPORTED;
    }
    if budgetev::on() {
        hostcaps::note_live_source(&gpu);
    }
    let dynpool = crate::dynpool::enabled().then(|| {
        Arc::new(DynPool {
            gpu: gpu.clone(),
            pool: Mutex::default(),
        })
    });
    let reserve = ring_reserve_of(&gpu);
    // SAFETY: the cell lives in the device, which holds `gpu` (the recorder owning the ring).
    let progress = rec(&gpu, |r| unsafe { r.progress_cell() });
    let dev1: ID3D11Device1 = Device {
        adapter,
        level,
        flags,
        max_latency: AtomicU32::new(0),
        caps11_next: AtomicBool::new(hostcaps::d3d11_mode() == crate::d3d11caps::Mode::Next),
        context: Mutex::new(None),
        gpu,
        progress,
        reserve,
        executor,
        fence_wait,
        events: Arc::default(),
        states: StateCache::default(),
        mt: Arc::new(mt::MtLock::new(false)),
        hidden_kept: AtomicU32::new(0),
        d3d10: AtomicBool::new(false),
        d2d: AtomicBool::new(false),
        d3d12: AtomicBool::new(false),
        on12: AtomicBool::new(false),
        dynpool,
        private: Private::default(),
    }
    .into();
    #[cfg(test)]
    LIVE_DEVICES.fetch_add(1, Ordering::SeqCst);
    guard_null_retvals(&dev1);
    let dev: ID3D11Device = dev1.into();
    // SAFETY: optional out pointers per API.
    unsafe {
        if !level_out.is_null() {
            *level_out = level;
        }
        if !context.is_null() {
            *context = dev
                .GetImmediateContext()
                .map(|c| c.into_raw())
                .unwrap_or(std::ptr::null_mut());
        }
        if !device.is_null() {
            *device = dev.into_raw();
        }
    }
    S_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn D3D11CreateDeviceAndSwapChain(
    adapter: *mut c_void,
    driver: D3D_DRIVER_TYPE,
    software: HMODULE,
    flags: u32,
    levels: *const D3D_FEATURE_LEVEL,
    nlevels: u32,
    sdk: u32,
    sc_desc: *const DXGI_SWAP_CHAIN_DESC,
    swapchain: *mut *mut c_void,
    device: *mut *mut c_void,
    level_out: *mut D3D_FEATURE_LEVEL,
    context: *mut *mut c_void,
) -> HRESULT {
    hotpatch::through_new_detour!(
        D3d11,
        "D3D11CreateDeviceAndSwapChain",
        unsafe extern "system" fn(
            *mut c_void,
            D3D_DRIVER_TYPE,
            HMODULE,
            u32,
            *const D3D_FEATURE_LEVEL,
            u32,
            u32,
            *const DXGI_SWAP_CHAIN_DESC,
            *mut *mut c_void,
            *mut *mut c_void,
            *mut D3D_FEATURE_LEVEL,
            *mut *mut c_void,
        ) -> HRESULT,
        adapter,
        driver,
        software,
        flags,
        levels,
        nlevels,
        sdk,
        sc_desc,
        swapchain,
        device,
        level_out,
        context,
    );
    #[cfg(target_arch = "x86")]
    {
        if crate::wow64face::rt::is_native_ptr(adapter as u32) {
            if swapchain.is_null() && device.is_null() && context.is_null() {
                // SAFETY: the export's own arguments; all object outs are null (validation-only).
                return unsafe {
                    D3D11CreateDevice(
                        adapter,
                        driver,
                        software,
                        flags,
                        levels,
                        nlevels,
                        sdk,
                        std::ptr::null_mut(),
                        level_out,
                        std::ptr::null_mut(),
                    )
                };
            }
            let clear_outs = || {
                for out in [swapchain, device, context]
                    .into_iter()
                    .filter(|&p| !p.is_null())
                {
                    let _ = crate::wow64face::rt::InProc.write(out as u32, &0u32.to_le_bytes());
                }
            };
            let mut dev_raw = std::ptr::null_mut();
            let mut ctx_raw = std::ptr::null_mut();
            let mut local_level = D3D_FEATURE_LEVEL(0);
            let ctx_out = if context.is_null() {
                std::ptr::null_mut()
            } else {
                &mut ctx_raw
            };
            // SAFETY: forwarded API call into local out variables.
            let hr = unsafe {
                D3D11CreateDevice(
                    adapter,
                    driver,
                    software,
                    flags,
                    levels,
                    nlevels,
                    sdk,
                    &mut dev_raw,
                    &mut local_level,
                    ctx_out,
                )
            };
            if hr.is_err() {
                clear_outs();
                return hr;
            }
            let ctx = (!ctx_raw.is_null()).then(|| {
                // SAFETY: if non-null, D3D11CreateDevice returned one owned context reference.
                unsafe { ID3D11DeviceContext::from_raw(ctx_raw) }
            });
            if dev_raw.is_null() {
                clear_outs();
                return E_FAIL;
            }
            // SAFETY: D3D11CreateDevice succeeded with non-null ppDevice, returning one owned ref.
            let dev = unsafe { ID3D11Device::from_raw(dev_raw) };
            let sc_out = if !swapchain.is_null() && !sc_desc.is_null() {
                let dxgi_dev: IDXGIDevice = match dev.cast() {
                    Ok(d) => d,
                    Err(e) => {
                        clear_outs();
                        return e.code();
                    }
                };
                // SAFETY: plain COM call on the newly created native device.
                let dev_adapter: IDXGIAdapter = match unsafe { dxgi_dev.GetAdapter() } {
                    Ok(a) => a,
                    Err(e) => {
                        clear_outs();
                        return e.code();
                    }
                };
                // SAFETY: plain COM call on the device's native adapter.
                let factory: IDXGIFactory = match unsafe { dev_adapter.GetParent() } {
                    Ok(f) => f,
                    Err(e) => {
                        clear_outs();
                        return e.code();
                    }
                };
                let mut sc = None;
                // SAFETY: plain COM call through the adapter's native factory.
                let sc_hr = unsafe { factory.CreateSwapChain(&dev, sc_desc, &mut sc) };
                if sc_hr.is_err() {
                    clear_outs();
                    return sc_hr;
                }
                Some(sc)
            } else {
                None
            };
            if let Some(sc) = sc_out {
                // SAFETY: non-null out pointer per API.
                unsafe { *swapchain = sc.map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut()) };
            }
            if !device.is_null() {
                // SAFETY: non-null out pointer per API.
                unsafe { *device = dev.into_raw() };
            }
            if !context.is_null() {
                // SAFETY: non-null out pointer per API.
                unsafe { *context = ctx.map(|c| c.into_raw()).unwrap_or(std::ptr::null_mut()) };
            }
            if !level_out.is_null() {
                // SAFETY: non-null out pointer per API.
                unsafe { *level_out = local_level };
            }
            return hr;
        }
        let block = [
            adapter as u32,
            driver.0 as u32,
            software.0 as u32,
            flags,
            levels as u32,
            nlevels,
            sdk,
            sc_desc as u32,
            swapchain as u32,
            device as u32,
            level_out as u32,
            context as u32,
        ];
        // SAFETY: the export's own arguments.
        let hook = unsafe {
            crate::wow64face::rt::create(
                vmmate_d3d_w64abi::probe_kind::DEVICE_AND_SWAPCHAIN,
                &block,
            )
        };
        if let Some(hr) = hook {
            if !adapter.is_null() && hr < 0 {
                for out in [swapchain, device, context]
                    .into_iter()
                    .filter(|&p| !p.is_null())
                {
                    let _ = crate::wow64face::rt::InProc.write(out as u32, &0u32.to_le_bytes());
                }
            }
            return HRESULT(hr);
        }
    }
    let mut dev_raw = std::ptr::null_mut();
    // SAFETY: forwarded API call.
    let hr = unsafe {
        create_device_i686(
            adapter,
            driver,
            software,
            flags,
            levels,
            nlevels,
            sdk,
            &mut dev_raw,
            level_out,
            context,
        )
    };
    if hr.is_err() {
        // SAFETY: optional out pointers per API (Windows clears them on failure).
        unsafe {
            if !device.is_null() {
                *device = std::ptr::null_mut();
            }
            if !swapchain.is_null() {
                *swapchain = std::ptr::null_mut();
            }
            if !context.is_null() {
                *context = std::ptr::null_mut();
            }
        }
        return hr;
    }
    // SAFETY: we just created it.
    let dev = unsafe { ID3D11Device::from_raw(dev_raw) };
    if !swapchain.is_null() && !sc_desc.is_null() {
        let factory = new_factory();
        let mut sc = None;
        // SAFETY: plain COM call through our own factory.
        let hr = unsafe { factory.CreateSwapChain(&dev, sc_desc, &mut sc) };
        if hr.is_err() {
            // SAFETY: optional out pointers per API; if `context` is non-null,
            // `create_device_i686` wrote one owned `ID3D11DeviceContext` reference (or null) to
            // `*context`, which must be released before clearing all three outs.
            unsafe {
                if !context.is_null() {
                    let ctx_raw = *context;
                    *context = std::ptr::null_mut();
                    if !ctx_raw.is_null() {
                        drop(ID3D11DeviceContext::from_raw(ctx_raw));
                    }
                }
                if !device.is_null() {
                    *device = std::ptr::null_mut();
                }
                *swapchain = std::ptr::null_mut();
            }
            return hr;
        }
        // SAFETY: out pointer per API.
        unsafe { *swapchain = sc.map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut()) };
    }
    if !device.is_null() {
        // SAFETY: out pointer per API.
        unsafe { *device = dev.into_raw() };
    }
    S_OK
}

/// Whether `DXGIDeclareAdapterRemovalSupport` was called (once per process, as on Windows).
static ADAPTER_REMOVAL_DECLARED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// dxgi's `DXGIDeclareAdapterRemovalSupport` (Windows 10 1803+): Paint.NET 5 calls it at
/// start-up and dies with EntryPointNotFoundException without it. The first call succeeds, later
/// ones return DXGI_ERROR_ALREADY_EXISTS as on Windows; adapters are never removed here.
/// The controller's pre-launch shader replay run (docs/designs/shader-replay.md):
/// `rundll32 vmmate_d3d.dll,VmmateShaderReplay` in the title's environment, with
/// `VMMATE_SHADER_REPLAY_RUN=1` and `VMMATE_PIPELINES` on its command line. Attaches an
/// executor exactly as a device does (the same loader, sandbox and `magic_gpu_attach`, so Metal
/// compiles into the cache the app reads), sends `Ext::ShaderReplay` and waits for its fence,
/// polling the completed-fence word (no fence wait whose hang guard a long replay would trip),
/// at most [`REPLAY_WAIT`]. The executor writes the outcome (`replay.out`); rundll32's own
/// result is ignored. Without an executor, or one that predates protocol 1.36, it returns at once.
#[unsafe(no_mangle)]
pub extern "system" fn VmmateShaderReplay(
    _hwnd: *mut c_void,
    _instance: *mut c_void,
    _cmdline: *const u8,
    _show: i32,
) {
    if std::env::var_os("VMMATE_SHADER_REPLAY_RUN").is_none_or(|v| v != "1") {
        return;
    }
    let Some((gpu, true, _)) = new_gpu() else {
        return;
    };
    let fence = gpu.lock().ok().and_then(|mut r| r.shader_replay());
    let Some(fence) = fence else {
        return;
    };
    let t0 = std::time::Instant::now();
    while t0.elapsed() < REPLAY_WAIT {
        match gpu.lock() {
            Ok(r) if r.completed_fence() < fence && !r.stream_broken() => {}
            _ => break,
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Longest wait for a replay. The three limits nest so the outcome is always written and the
/// helper always returns before the controller gives up on the run: the executor stops its
/// replay at 30 minutes (vmmate-gpu `replay::MAX_REPLAY`) and writes `replay.out`, this helper
/// stops polling at 31, and the controller kills the run at 33 (VMMate `shaderreplay::RUN_TIMEOUT_MS`).
/// Change one only with the others.
const REPLAY_WAIT: std::time::Duration = std::time::Duration::from_secs(31 * 60);

#[unsafe(no_mangle)]
pub extern "system" fn DXGIDeclareAdapterRemovalSupport() -> HRESULT {
    if ADAPTER_REMOVAL_DECLARED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        DXGI_ERROR_ALREADY_EXISTS
    } else {
        S_OK
    }
}

#[cfg(test)]
#[test]
fn adapter_removal_support_is_declared_once() {
    assert_eq!(DXGIDeclareAdapterRemovalSupport(), S_OK);
    assert_eq!(
        DXGIDeclareAdapterRemovalSupport(),
        DXGI_ERROR_ALREADY_EXISTS
    );
}

/// `D3D11On12CreateDevice`. Unity 2021 (Spaceship `-force-d3d12`) creates an 11on12 device right
/// after its D3D12 device and drops to D3D11 when that fails (with E_NOTIMPL and with
/// DXGI_ERROR_UNSUPPORTED alike). `VMMATE_D3D11ON12=1`: the D3D12 device's own D3D11 device and
/// context (`d3d12::on12`, step A); unset, E_NOTIMPL as before. The out pointers are cleared on
/// failure.
///
/// # Safety
/// `d3d12` is null or a live COM object; the out pointers are null or writable, as the API
/// requires.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments, reason = "the export's Windows signature")]
pub unsafe extern "system" fn D3D11On12CreateDevice(
    d3d12: *mut c_void,
    _flags: u32,
    _levels: *const D3D_FEATURE_LEVEL,
    _n_levels: u32,
    _queues: *const *mut c_void,
    _n_queues: u32,
    _node_mask: u32,
    device: *mut *mut c_void,
    context: *mut *mut c_void,
    chosen: *mut D3D_FEATURE_LEVEL,
) -> HRESULT {
    hotpatch::through_new_detour!(
        D3d11,
        "D3D11On12CreateDevice",
        unsafe extern "system" fn(
            *mut c_void,
            u32,
            *const D3D_FEATURE_LEVEL,
            u32,
            *const *mut c_void,
            u32,
            u32,
            *mut *mut c_void,
            *mut *mut c_void,
            *mut D3D_FEATURE_LEVEL,
        ) -> HRESULT,
        d3d12,
        _flags,
        _levels,
        _n_levels,
        _queues,
        _n_queues,
        _node_mask,
        device,
        context,
        chosen,
    );
    for out in [device, context] {
        if !out.is_null() {
            // SAFETY: a writable out pointer (the caller's contract).
            unsafe { *out = std::ptr::null_mut() };
        }
    }
    if !d3d12::on12::on() {
        return E_NOTIMPL;
    }
    // SAFETY: the caller's live COM object, borrowed for this call.
    let Some(unk) = (unsafe { IUnknown::from_raw_borrowed(&d3d12) }) else {
        return E_INVALIDARG;
    };
    match d3d12::on12::create(unk) {
        Ok((dev, ctx, level)) => {
            // SAFETY: writable out pointers (the caller's contract); each gets our reference.
            unsafe {
                if !device.is_null() {
                    *device = dev.into_raw();
                }
                if !context.is_null() {
                    *context = ctx.into_raw();
                }
                if !chosen.is_null() {
                    *chosen = level;
                }
            }
            S_OK
        }
        Err(e) => e.code(),
    }
}

#[cfg(test)]
#[test]
fn d3d11on12_fails_cleanly_without_a_d3d12_device() {
    let (mut d, mut c) = (8usize as *mut c_void, 8usize as *mut c_void);
    // SAFETY: valid out pointers; a null device.
    let hr = unsafe {
        D3D11On12CreateDevice(
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
            0,
            &mut d,
            &mut c,
            std::ptr::null_mut(),
        )
    };
    assert!(hr.is_err());
    assert!(d.is_null() && c.is_null());
}

/// Exports Wine's d3d11/dxgi also have, which VMMate does not implement (yet).
macro_rules! not_implemented {
    ($($n:ident),*) => {$(
        #[unsafe(no_mangle)]
        pub extern "system" fn $n() -> HRESULT { E_NOTIMPL }
    )*};
}
not_implemented!(
    D3D11CoreCreateDevice,
    D3D11CoreCreateLayeredDevice,
    D3D11CoreGetLayeredDeviceSize,
    D3D11CoreRegisterLayers,
    DXGID3D10RegisterLayers,
    DXGIGetDebugInterface1,
    vmm_d3d_stub
);

/// The forwarders' stub for undocumented exports whose "nothing here" answer is 0: FALSE from
/// dxgi's CompatValue/CompatString, no PIX capture, no D3DPerformance profiler, the DirectDraw
/// thread lock pair as no-ops (scripts/build-d3d.sh).
#[unsafe(no_mangle)]
pub extern "system" fn vmm_d3d_stub0() -> i32 {
    0
}

// The forwarders' stubs for undocumented exports whose argument count is known (D3DKMT*, the
// DirectDraw and DXGI app-compat helpers, d3d12's SetAppCompatStringPointer and GetBehaviorValue):
// on i686 a stdcall callee pops its arguments, so each count needs its own body.
#[unsafe(no_mangle)]
pub extern "system" fn vmm_d3d_stub_1(_: usize) -> HRESULT {
    E_NOTIMPL
}

#[unsafe(no_mangle)]
pub extern "system" fn vmm_d3d_stub_2(_: usize, _: usize) -> HRESULT {
    E_NOTIMPL
}

#[unsafe(no_mangle)]
pub extern "system" fn vmm_d3d_stub_3(_: usize, _: usize, _: usize) -> HRESULT {
    E_NOTIMPL
}

/// dxgi's CompatValue(name, value): FALSE, no compat value.
#[unsafe(no_mangle)]
pub extern "system" fn vmm_d3d_false_2(_: usize, _: usize) -> i32 {
    0
}

/// dxgi's CompatString(name, size, data, flag): FALSE, no compat string.
#[unsafe(no_mangle)]
pub extern "system" fn vmm_d3d_false_4(_: usize, _: usize, _: usize, _: usize) -> i32 {
    0
}

/// `CreateDirect3D11DeviceFromDXGIDevice` / `CreateDirect3D11SurfaceFromDXGISurface`
/// (windows.graphics.directx.direct3d11.interop.h): the WinRT IDirect3DDevice / IDirect3DSurface
/// wrappers. There is no WinRT Direct3D projection here: the out pointer is cleared and the call
/// fails with E_NOTIMPL.
#[unsafe(no_mangle)]
pub extern "system" fn CreateDirect3D11DeviceFromDXGIDevice(
    _dxgi_device: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: a non-null out pointer from the caller.
        unsafe { *out = std::ptr::null_mut() };
    }
    E_NOTIMPL
}

#[unsafe(no_mangle)]
pub extern "system" fn CreateDirect3D11SurfaceFromDXGISurface(
    _dxgi_surface: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: a non-null out pointer from the caller.
        unsafe { *out = std::ptr::null_mut() };
    }
    E_NOTIMPL
}

/// DXGI's D3D10 layered-device entry points (the parameter lists of Wine's dxgi.spec before it
/// dropped them): no layers, so creation fails with E_NOTIMPL and the size is 0.
#[unsafe(no_mangle)]
pub extern "system" fn DXGID3D10CreateLayeredDevice(
    _adapter: *mut c_void,
    _layers: *mut c_void,
    _layer_count: *mut c_void,
    _riid: *const GUID,
    _device: *mut *mut c_void,
) -> HRESULT {
    E_NOTIMPL
}

#[unsafe(no_mangle)]
pub extern "system" fn DXGID3D10GetLayeredDeviceSize(_layers: *const c_void, _count: u32) -> usize {
    0
}

/// `DXGIDisableVBlankVirtualization` (dxgi1_6.h, Windows 11): our presents are never vblank
/// virtualized, so there is nothing to disable (S_OK, as Windows).
#[unsafe(no_mangle)]
pub extern "system" fn DXGIDisableVBlankVirtualization() -> HRESULT {
    S_OK
}

/// The recorder's view of a stream-output object (statistics: `Recorder::so_account`).
fn so_info(dxbc: &[u8], geometry: bool, r: &crate::sodecl::Resolved) -> crate::recorder::SoInfo {
    let mut bytes = [0u32; 4];
    let mut used = 0u8;
    for e in &r.entries {
        let s = usize::from(e.slot & 3);
        bytes[s] += 4 * u32::from(e.count);
        if e.register != 0xff {
            used |= 1 << s;
        }
    }
    let strides = std::array::from_fn(|s| {
        if r.strides[s] != 0 {
            r.strides[s]
        } else {
            bytes[s]
        }
    });
    let (fixed, vpp, instances) = if geometry {
        let info = vmmate_dxbc::msl::gs::gs_info(dxbc).ok();
        (
            vmmate_dxbc::msl::gs::fixed_primitives(dxbc).ok().flatten(),
            info.map_or(1, |i| i.output_class),
            info.map_or(1, |i| i.instances.max(1)),
        )
    } else {
        (Some(1), 0, 1)
    };
    crate::recorder::SoInfo {
        fixed,
        vpp,
        instances,
        strides,
        used,
    }
}

/// dxgi's DXGID3D10CreateDevice, how Wine's d3d10core (D3D10CoreCreateDevice, so
/// D3D10CreateDevice and D3D10CreateDevice1 too) makes its device: a D3D11 device at the
/// requested D3D10 feature level, whose ID3D10Device1 the caller queries.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DXGID3D10CreateDevice(
    _d3d11: HMODULE,
    _factory: *mut c_void,
    adapter: *mut c_void,
    flags: u32,
    levels: *const D3D_FEATURE_LEVEL,
    nlevels: u32,
    device: *mut *mut c_void,
) -> HRESULT {
    hotpatch::through_new_detour!(
        Dxgi,
        "DXGID3D10CreateDevice",
        unsafe extern "system" fn(
            HMODULE,
            *mut c_void,
            *mut c_void,
            u32,
            *const D3D_FEATURE_LEVEL,
            u32,
            *mut *mut c_void,
        ) -> HRESULT,
        _d3d11,
        _factory,
        adapter,
        flags,
        levels,
        nlevels,
        device,
    );
    if device.is_null() {
        return E_INVALIDARG;
    }
    let mut d = std::ptr::null_mut();
    // SAFETY: forwarded caller pointers; our own out pointer.
    let hr = unsafe {
        create_device_i686(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            flags,
            levels,
            nlevels,
            7,
            &mut d,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if hr.is_ok()
        // SAFETY: on success `d` is the new device's interface pointer, which we own; borrowed only.
        && let Some(dev) = unsafe { IUnknown::from_raw_borrowed(&d) }
        && let Ok(o) = dev.cast_object_ref::<Device>()
    {
        o.d3d10.store(true, Ordering::Relaxed);
        // D3D10 devices start multithread-protected
        o.mt.set_protected(true);
    }
    // SAFETY: checked out pointer.
    unsafe { *device = if hr.is_ok() { d } else { std::ptr::null_mut() } };
    hr
}
