//! The i686 runtime of the faces (Windows x86 only): the guest regions handed to the provider, the
//! probe at device and factory creation (the mode binding rule), and the bodies behind the generated
//! asm entries: vmm_w64_call's x86 body (runs only when T1 did not serve the call), vmm_w64_probe's
//! (unbound: refuse) and the wait and AV stubs' (both stack shapes, never nesting).
use super::*;
use abi::{Probe, probe_kind, probe_mode, refusal, slab};
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(addr: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
    fn VirtualFree(addr: *mut c_void, size: usize, kind: u32) -> i32;
    fn VirtualQuery(addr: *const c_void, info: *mut MemInfo, len: usize) -> usize;
    fn TlsAlloc() -> u32;
    fn TlsFree(index: u32) -> i32;
    fn TlsSetValue(index: u32, value: *mut c_void) -> i32;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn SwitchToThread() -> i32;
    fn Sleep(ms: u32);
    fn RaiseException(code: u32, flags: u32, n: u32, args: *const usize);
    fn ExitProcess(code: u32) -> !;
}

#[repr(C)]
#[derive(Default)]
struct MemInfo {
    base: usize,
    alloc_base: usize,
    alloc_protect: u32,
    size: usize,
    state: u32,
    protect: u32,
    kind: u32,
}

unsafe extern "C" {
    static vmm_w64_vtbl_dir: u32;
    #[cfg(test)]
    static vmm_w64_exports: u32;
    static vmm_w64_entries: u32;
}

/// Slab, dynamic pool and readback sizes (32-bit address space: W3 may revise them).
pub const SLAB_LEN: u32 = 4 << 20;
pub const DYNPOOL_LEN: u32 = 24 << 20;
pub const READBACK_LEN: u32 = 32 << 20;

/// The vtable directory (guest addresses, VTABLES order).
pub fn vtbls() -> &'static [u32] {
    // SAFETY: generated.rs defines one u32 per VTABLES row at this symbol, in read-only data.
    unsafe { std::slice::from_raw_parts(&raw const vmm_w64_vtbl_dir, VTABLES.len()) }
}

/// The per-method export addresses, by method id.
#[cfg(test)]
pub fn exports() -> &'static [u32] {
    // SAFETY: as vtbls: one u32 per METHODS row.
    unsafe { std::slice::from_raw_parts(&raw const vmm_w64_exports, METHODS.len()) }
}

/// vmm_w64_call, vmm_w64_probe, vmm_w64_wait, vmm_w64_av, vmm_w64_wake, the re-issue helper and
/// its return point.
pub fn entries() -> &'static [u32; 7] {
    // SAFETY: generated.rs defines these seven words at this symbol.
    unsafe { &*(&raw const vmm_w64_entries).cast::<[u32; 7]>() }
}

/// In-process guest memory, checked page by page with VirtualQuery (the i686 side's copy_in and
/// copy_out: no fault is ever taken on an app's pointer here).
pub struct InProc;

const READABLE: u32 = 0x02 | 0x04 | 0x08 | 0x20 | 0x40 | 0x80;
const WRITABLE: u32 = 0x04 | 0x08 | 0x40 | 0x80;

fn accessible(addr: u32, len: u32, mask: u32) -> Result<(), u32> {
    let Some((mut at, end)) = range(addr, len) else {
        return Err(addr);
    };
    while at < end {
        let mut mi = MemInfo::default();
        // SAFETY: VirtualQuery only reads the address space map.
        let n = unsafe { VirtualQuery(at as *const c_void, &mut mi, size_of::<MemInfo>()) };
        if n == 0 || mi.state != 0x1000 || mi.protect & mask == 0 || mi.protect & 0x101 != 0 {
            return Err(at);
        }
        let next = (mi.base as u64 + mi.size as u64).min(u64::from(u32::MAX));
        if next <= u64::from(at) {
            return Err(at);
        }
        at = next as u32;
        if next == u64::from(u32::MAX) {
            break;
        }
    }
    Ok(())
}

impl Guest for InProc {
    fn read(&self, addr: u32, out: &mut [u8]) -> Result<(), u32> {
        accessible(addr, out.len() as u32, READABLE)?;
        // SAFETY: every page of the range is committed and readable (checked just now).
        unsafe { std::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), out.len()) };
        Ok(())
    }
}

impl InProc {
    pub fn write(&self, addr: u32, src: &[u8]) -> Result<(), u32> {
        accessible(addr, src.len() as u32, WRITABLE)?;
        // SAFETY: every page of the range is committed and writable (checked just now).
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), addr as *mut u8, src.len()) };
        Ok(())
    }
}

/// The guest regions the provider gets at every probe (one set per process).
#[derive(Clone, Copy, Debug)]
pub struct Regions {
    pub slab: u32,
    pub dynpool: u32,
    pub readback: u32,
    pub tls: [u32; 2],
}

pub fn regions() -> Option<&'static Regions> {
    static R: OnceLock<Option<Regions>> = OnceLock::new();
    R.get_or_init(|| {
        let alloc = |len: u32| {
            // SAFETY: a fresh private region; MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE.
            let p = unsafe { VirtualAlloc(std::ptr::null_mut(), len as usize, 0x3000, 0x04) };
            (!p.is_null()).then_some(p as u32)
        };
        let tls = early_tls().unwrap_or_else(|| {
            // SAFETY: TlsAlloc has no preconditions.
            unsafe { [TlsAlloc(), TlsAlloc()] }
        });
        if tls.iter().any(|&t| t >= TLS_LIMIT) {
            for t in tls.into_iter().filter(|&t| t != u32::MAX) {
                // SAFETY: an index this function allocated.
                unsafe { TlsFree(t) };
            }
            log_once(
                &LOG_TLS,
                "no TLS index for the tail record; native mode refused",
            );
            return None;
        }
        for (e, i) in EARLY_TLS.iter().zip(tls) {
            e.store(i, Relaxed);
        }
        let (slab, dynpool, readback) = (alloc(SLAB_LEN), alloc(DYNPOOL_LEN), alloc(READBACK_LEN));
        let (Some(slab), Some(dynpool), Some(readback)) = (slab, dynpool, readback) else {
            for p in [slab, dynpool, readback].into_iter().flatten() {
                // SAFETY: a region this function allocated; MEM_RELEASE.
                unsafe { VirtualFree(p as *mut c_void, 0, 0x8000) };
            }
            return None;
        };
        let r = Regions {
            slab,
            dynpool,
            readback,
            tls,
        };
        let dir = vtbls();
        // SAFETY: the slab is ours, committed and at least slab::MIN_LEN bytes long.
        unsafe {
            std::ptr::copy_nonoverlapping(
                dir.as_ptr(),
                (r.slab + slab::VTBL_DIR) as *mut u32,
                dir.len(),
            )
        };
        Some(r)
    })
    .as_ref()
}

/// The tail record's two TLS indices, taken when the DLL loads (a CRT initializer, before the app and
/// its other DLLs use up the 64 TEB slots; a big title can hold more than 64 by the time it creates a
/// device). Only with the switch on (and in tests), so a switch-off process allocates nothing.
static EARLY_TLS: [AtomicU32; 2] = [AtomicU32::new(u32::MAX), AtomicU32::new(u32::MAX)];

extern "C" fn reserve_tls_at_load() {
    if !(cfg!(test) || switch_on(std::env::var(abi::SWITCH).ok().as_deref())) {
        return;
    }
    for t in &EARLY_TLS {
        // SAFETY: TlsAlloc has no preconditions.
        t.store(unsafe { TlsAlloc() }, Relaxed);
    }
    ensure_tls_array();
}

#[used]
#[unsafe(link_section = ".CRT$XCU")]
static RESERVE_TLS: extern "C" fn() = reserve_tls_at_load;

/// Thread attach (a TLS callback): give each new thread its TlsExpansionSlots array before its first
/// call, so the provider can write a tail record into an index >= 64 (rev 2.4).
unsafe extern "system" fn tls_thread_attach(
    _module: *mut c_void,
    reason: u32,
    _reserved: *mut c_void,
) {
    if reason == 2 {
        ensure_tls_array();
    }
}

/// Creates the calling thread's TlsExpansionSlots array when a tail record index is >= 64 and the
/// thread has none yet: at DLL load (the loading thread), on thread attach, and before each probe (the
/// creating thread). Threads that predate the DLL and never create a device rely on the provider's
/// rule for a null array.
fn ensure_tls_array() {
    if !missing_tls_array() {
        return;
    }
    for t in &EARLY_TLS {
        let i = t.load(Relaxed);
        if (64..TLS_LIMIT).contains(&i) {
            // SAFETY: an index this DLL allocated; the array is new, so no value is overwritten.
            unsafe { TlsSetValue(i, std::ptr::null_mut()) };
        }
    }
}

/// Whether a tail record index is >= 64 and this thread has no TlsExpansionSlots array yet (the
/// provider declines such a call, rev 2.5).
fn missing_tls_array() -> bool {
    EARLY_TLS
        .iter()
        .any(|t| (64..TLS_LIMIT).contains(&t.load(Relaxed)))
        // SAFETY: this thread's TEB32 TlsExpansionSlots pointer.
        && unsafe { *((teb() + 0xf94) as *const u32) } == 0
}

fn teb() -> u32 {
    let teb: u32;
    // SAFETY: fs:[0x18] is the TEB's self pointer on i686 Windows.
    unsafe {
        std::arch::asm!("mov {}, fs:[0x18]", out(reg) teb, options(nostack, readonly, preserves_flags))
    };
    teb
}

#[used]
#[unsafe(link_section = ".CRT$XLC")]
static THREAD_ATTACH: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) = tls_thread_attach;

fn early_tls() -> Option<[u32; 2]> {
    let t = [EARLY_TLS[0].load(Relaxed), EARLY_TLS[1].load(Relaxed)];
    t.iter().all(|&i| i < TLS_LIMIT).then_some(t)
}

pub fn dir() -> Dir<'static> {
    let (slab, slab_len) = regions_if_made().map_or((0, 0), |r| (r.slab, SLAB_LEN));
    Dir {
        vtbls: vtbls(),
        slab,
        slab_len,
    }
}

/// Whether `p` classifies as a live native face and the native switch is on.
pub fn is_native_ptr(p: u32) -> bool {
    switch() && matches!(classify(p, &dir(), &InProc), Ok(Obj::Native { .. }))
}

/// Whether native mode has been accepted in this process.
pub fn native_live() -> bool {
    NATIVE_LIVE.load(Relaxed)
}

fn regions_if_made() -> Option<&'static Regions> {
    PROBED.load(Relaxed).then(regions).flatten()
}

static PROBED: AtomicBool = AtomicBool::new(false);
/// A probe accepted native mode in this process (the unbound private call answers DEVICE_REMOVED).
static NATIVE_LIVE: AtomicBool = AtomicBool::new(false);
static SHARING: AtomicBool = AtomicBool::new(false);
/// Cross-mode creations refused on the i686 side (W4's census reads the log line).
pub static CROSS_MODE: AtomicU32 = AtomicU32::new(0);
static LOG_TLS: AtomicBool = AtomicBool::new(false);
static LOG_SHARING: AtomicBool = AtomicBool::new(false);
static LOG_CROSS: AtomicBool = AtomicBool::new(false);
static LOG_REFUSED: AtomicBool = AtomicBool::new(false);
static LOG_REMOVED: AtomicBool = AtomicBool::new(false);
static LOG_ACCEPT: AtomicBool = AtomicBool::new(false);

fn log_once(flag: &AtomicBool, what: &str) {
    if !flag.swap(true, Relaxed) {
        eprintln!("vmmate-d3d: wow64face: {what}");
    }
}

fn switch() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST_SWITCH.with(Cell::get) {
        return v;
    }
    switch_on(std::env::var(abi::SWITCH).ok().as_deref())
}

#[cfg(test)]
thread_local! {
    pub static TEST_SWITCH: Cell<Option<bool>> = const { Cell::new(None) };
    pub static TEST_SHARING: Cell<Option<bool>> = const { Cell::new(None) };
}

/// The shared-resource refusal: latched once true (V4: every later probe refuses too).
fn sharing() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST_SHARING.with(Cell::get) {
        return v;
    }
    if SHARING.load(Relaxed) {
        return true;
    }
    let loaded = SHARING_DLLS.iter().any(|d| {
        let w: Vec<u16> = d.encode_utf16().chain([0]).collect();
        // SAFETY: a NUL-terminated name; GetModuleHandleW takes no reference.
        !unsafe { GetModuleHandleW(w.as_ptr()) }.is_null()
    });
    // SAFETY: the main module's handle is its image base, mapped for the process's life.
    let exe = unsafe { GetModuleHandleW(std::ptr::null()) } as u32;
    let hit = loaded || (exe != 0 && imports_sharing(&InProc, exe));
    if hit {
        SHARING.store(true, Relaxed);
        log_once(
            &LOG_SHARING,
            "the process uses d3d10_1, d2d1, dcomp or d3d11on12: native mode refused (shared resources stay i686)",
        );
    }
    hit
}

/// The creation hook: None continues with today's i686 path; Some(hr) is the call's result (a
/// native object was created, or the mode rule failed the call). `block` is the creation call's whole
/// stdcall argument list as the guest passed it (Probe.args[0] points at it, rev 2).
///
/// # Safety
/// `block` holds the creation export's own arguments.
pub unsafe fn create(kind: u32, block: &[u32]) -> Option<i32> {
    if !switch() {
        return None;
    }
    let adapter = if matches!(kind, probe_kind::FACTORY | probe_kind::FACTORY2) {
        0
    } else {
        block[0]
    };
    let obj = classify(adapter, &dir(), &InProc).unwrap_or(Obj::Other(0));
    let must = match decide(true, sharing(), obj) {
        Decision::I686 => return None,
        Decision::Invalid => {
            return Some(cross_mode(
                "a creation was given a forged face, or a native adapter after native mode was refused",
            ));
        }
        Decision::Probe { must } => must,
    };
    let Some(r) = regions() else {
        return must.then(|| cross_mode("native adapter, but the guest regions are unavailable"));
    };
    ensure_tls_array();
    PROBED.store(true, Relaxed);
    let mut args = [0u32; 8];
    args[0] = block.as_ptr() as u32;
    // rev 2.9: a device that will be created (ppDevice set, 880 row 191 L6) records for an executor
    // this thread attaches through winemagic, so its placement callback is a Wine thread's
    let gpu = (kind == probe_kind::DEVICE && block.get(7).is_some_and(|&p| p != 0))
        .then(offer_gpu)
        .flatten();
    let (hr, p) = run_probe(r, kind, args, (r.readback, READBACK_LEN), gpu);
    if p.mode == probe_mode::NATIVE {
        return Some(hr);
    }
    if !LOG_REFUSED.swap(true, Relaxed) {
        eprintln!(
            "vmmate-d3d: wow64face: the provider refused native mode (reason {}); kind {kind} stays i686",
            p.why
        );
    }
    if must {
        return Some(if hr < 0 {
            hr
        } else {
            cross_mode("a native adapter's device was refused native mode")
        });
    }
    None
}

/// One probe: the request built from the regions (readback: the region Probe::readback names, the
/// d9 block for a D3D9 device), vmm_w64_probe, then what every outcome owes: the regions the
/// provider detached are freed and an attachment it did not take is given back. Native mode latches
/// NATIVE_LIVE.
fn run_probe(
    r: &Regions,
    kind: u32,
    args: [u32; 8],
    (readback, readback_len): (u32, u32),
    gpu: Option<GpuOffer>,
) -> (i32, Probe) {
    let mut modes = Vec::new();
    let display = crate::com::display_block(&mut modes);
    let g = gpu.unwrap_or_default();
    let mut p = Probe {
        contract: abi::CONTRACT,
        kind,
        slab: r.slab,
        slab_len: SLAB_LEN,
        dynpool: r.dynpool,
        dynpool_len: DYNPOOL_LEN,
        readback,
        readback_len,
        args,
        tls: r.tls,
        private_call: entries()[0],
        mode: probe_mode::I686,
        why: refusal::NONE,
        gpu_ring: g.ring,
        gpu_ring_len: g.ring_len,
        gpu_heap: g.heap,
        gpu_heap_len: g.heap_len,
        gpu_handle: [g.handle as u32, (g.handle >> 32) as u32],
        gpu_flags: g.flags,
        display: &raw const display as u32,
        gpu_owned: 0,
        retired: [0; 4],
    };
    // SAFETY: vmm_w64_probe's own signature (stdcall, one pointer, pop 4).
    let probe: extern "stdcall" fn(*mut Probe) -> i32 =
        unsafe { std::mem::transmute(entries()[1] as usize) };
    let hr = probe(&mut p);
    drop(modes);
    // every outcome: free what the provider detached; take back an attachment it did not take
    for region in p.retired.into_iter().filter(|&r| r != 0) {
        // SAFETY: a ring or heap offer_gpu reserved, whose executor the provider detached.
        unsafe { VirtualFree(region as *mut c_void, 0, 0x8000) };
    }
    if let Some(g) = gpu
        && p.gpu_owned != 1
    {
        g.release();
    }
    if p.mode == probe_mode::NATIVE {
        NATIVE_LIVE.store(true, Relaxed);
        log_once(
            &LOG_ACCEPT,
            "native mode (VMMATE_D3D_WOW64_NATIVE=0 turns it off): this device or factory lives in the provider",
        );
    }
    (hr, p)
}

/// D9N §6f S3: the D3D9 family's own switch (VMMATE_D3D9_NATIVE, default on, =0 off; the provider
/// checks it too). Off: no d9 block is allocated and no probe is made.
pub fn d9_switch() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST_SWITCH.with(Cell::get) {
        return v;
    }
    std::env::var("VMMATE_D3D9_NATIVE").map_or(true, |v| v != "0")
}

/// Whether a Direct3D 9 device creation should allocate a d9 block and probe (both switches on).
pub fn wanted9() -> bool {
    switch() && d9_switch()
}

/// D9N §6f S3: the live d9 blocks and who is inside each ([d9::Blocks]).
pub static BLOCKS: d9::Blocks = d9::Blocks::new();
/// d9 blocks given back (tests).
pub static BLOCK_FREES: AtomicU32 = AtomicU32::new(0);

/// A new d9 block (BLOCK_LEN, zeroed, registered in [BLOCKS]); None when the address space is out.
pub fn alloc_block() -> Option<u32> {
    // SAFETY: a fresh private region; MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE.
    let p = unsafe {
        VirtualAlloc(
            std::ptr::null_mut(),
            abi::d9::BLOCK_LEN as usize,
            0x3000,
            0x04,
        )
    };
    let base = (!p.is_null()).then_some(p as u32)?;
    BLOCKS.add(base);
    Some(base)
}

/// Releases a d9 block nobody is inside any more ([d9::Blocks::doom] or leave said so).
pub fn free_block(base: u32) {
    BLOCK_FREES.fetch_add(1, Relaxed);
    // SAFETY: a region alloc_block reserved, whose record left BLOCKS with nobody inside.
    unsafe { VirtualFree(base as usize as *mut c_void, 0, 0x8000) };
}

/// Drops a block that never reached a device (a refused or failed probe).
pub fn drop_block(base: u32) {
    if BLOCKS.remove(base) {
        free_block(base);
    }
}

/// D9N §6f S3: the D3D9 device probe (kind D3D9_DEVICE). args: d9::probe_args, inline. None: the
/// provider refused (today's i686 Device9 is made); Some(hr): native mode, and hr is the
/// creation's (the face is at args[OUT] when it succeeded).
pub fn probe9(args: [u32; 8], block: u32) -> Option<i32> {
    if !switch() || !d9_switch() {
        return None;
    }
    let r = regions()?;
    ensure_tls_array();
    PROBED.store(true, Relaxed);
    let gpu = offer_gpu();
    let (hr, p) = run_probe(
        r,
        probe_kind::D3D9_DEVICE,
        args,
        (block, abi::d9::BLOCK_LEN),
        gpu,
    );
    if p.mode == probe_mode::NATIVE {
        return Some(hr);
    }
    if !LOG_REFUSED9.swap(true, Relaxed) {
        eprintln!(
            "vmmate-d3d: wow64face: the provider refused native mode for a Direct3D 9 device (reason {}); it stays i686",
            p.why
        );
    }
    None
}

static LOG_REFUSED9: AtomicBool = AtomicBool::new(false);

/// D9N §6f S3: an i686 shim's private step through vmm_w64_call: frame is [return, this, args..]
/// as a method's stack would hold it (the provider reads this at frame + 4, the step's argument at
/// frame + 8). Returns eax; a tail (a lock wait, a WAKE with a KICK or a TEARDOWN) runs in the
/// stubs and comes back here.
pub fn private(id: u32, frame: &[u32]) -> u32 {
    let mut res = 0u64;
    forward(id, frame.as_ptr() as u32, &mut res)
}

/// A row's native part through vmm_w64_call with the method's own stack (entry esp), as its plain
/// export would have made it: res takes an f32 or u64 result.
pub fn forward(id: u32, esp: u32, res: &mut u64) -> u32 {
    // SAFETY: vmm_w64_call's own signature (stdcall, three words, pop 12).
    let call: extern "stdcall" fn(u32, u32, u32) -> u32 =
        unsafe { std::mem::transmute(entries()[0] as usize) };
    call(id, esp, std::ptr::from_mut(res) as u32)
}

/// D9N §6f S3 & DXGI fullscreen: the x86 body of every Class::Shim and Class::I686Only export
/// (wow64face::render): id is the row, esp the app's entry esp. Returns the method's eax.
pub(super) unsafe extern "C" fn shim_body(id: u32, esp: u32) -> u32 {
    if id < u32::from(abi::methods::FIRST9) {
        crate::com::fs_w64::shim(id, esp)
    } else {
        crate::d3d9::com::face9::shim(id, esp)
    }
}

/// Rev 2.13: the x86 body of [abi::SWAPCHAIN_RELEASE] once the inline decrement took the count
/// to 0 (esp is the app's entry esp: `[esp + 4]` is `this`).
pub(super) unsafe extern "C" fn swapchain_release_body(esp: u32) -> u32 {
    crate::com::fs_w64::release_zero(esp)
}

/// Rev 2.9: an executor attachment offered to a device probe: the ring and upload heap (the sizes
/// com.rs new_gpu gives a 32-bit device), the ring initialized, attached through winemagic's
/// magic_gpu_attach on this thread.
#[derive(Clone, Copy, Default)]
struct GpuOffer {
    ring: u32,
    ring_len: u32,
    heap: u32,
    heap_len: u32,
    handle: u64,
    flags: u32,
}

type AttachFn = unsafe extern "C" fn(*mut u8, u64, *mut u8, u64) -> u64;
type HandleFn = unsafe extern "C" fn(u64);

fn gpu_proc<T: Copy>(name: windows::core::PCSTR) -> Option<T> {
    let p = crate::com::winemagic_proc(name)?;
    // SAFETY: T is the winemagic.drv spec's signature of this export (the callers' aliases).
    Some(unsafe { std::mem::transmute_copy::<unsafe extern "system" fn() -> isize, T>(&p) })
}

fn offer_gpu() -> Option<GpuOffer> {
    use windows::core::s;
    let attach: AttachFn = gpu_proc(s!("magic_gpu_attach"))?;
    let asynk = crate::com::winemagic_proc(s!("magic_gpu_kick_async")).is_some()
        && crate::com::winemagic_proc(s!("magic_gpu_wait")).is_some()
        && std::env::var("VMMATE_D3D_ASYNC").map_or(true, |v| v != "0");
    let ring_len = vmmate_gpucmd::ring::ring_bytes(crate::recorder::RING_CAPACITY) as u32;
    let heap_len = crate::recorder::HEAP_SIZE as u32;
    let alloc = |len: u32| {
        // SAFETY: a fresh private region; MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE.
        let p = unsafe { VirtualAlloc(std::ptr::null_mut(), len as usize, 0x3000, 0x04) };
        (!p.is_null()).then_some(p as u32)
    };
    let free = |p: u32| {
        // SAFETY: a region alloc reserved; MEM_RELEASE.
        unsafe { VirtualFree(p as *mut c_void, 0, 0x8000) };
    };
    let ring = alloc(ring_len)?;
    let Some(heap) = alloc(heap_len) else {
        free(ring);
        return None;
    };
    // SAFETY: ring_len fresh zeroed bytes, attached to nothing yet.
    if unsafe { vmmate_gpucmd::ring::init(ring as *mut u8, ring_len as usize) }.is_err() {
        free(ring);
        free(heap);
        return None;
    }
    // SAFETY: vmm_gpu_attach's contract: both regions valid until detach, untouched during the call.
    let handle = unsafe {
        attach(
            ring as *mut u8,
            u64::from(ring_len),
            heap as *mut u8,
            u64::from(heap_len),
        )
    };
    if handle == 0 {
        free(ring);
        free(heap);
        return None;
    }
    Some(GpuOffer {
        ring,
        ring_len,
        heap,
        heap_len,
        handle,
        flags: if asynk { abi::gpu_flags::ASYNC } else { 0 },
    })
}

impl GpuOffer {
    /// Detaches the executor (on this Wine thread), then frees both regions.
    fn release(self) {
        let Some(detach) = gpu_proc::<HandleFn>(windows::core::s!("magic_gpu_detach")) else {
            return;
        };
        // SAFETY: the handle offer_gpu attached; the provider never took it (gpu_owned != 1).
        unsafe { detach(self.handle) };
        for r in [self.ring, self.heap] {
            // SAFETY: regions offer_gpu reserved, their executor detached just now.
            unsafe { VirtualFree(r as *mut c_void, 0, 0x8000) };
        }
    }
}

fn cross_mode(what: &str) -> i32 {
    CROSS_MODE.fetch_add(1, Relaxed);
    log_once(
        &LOG_CROSS,
        &format!("E_INVALIDARG: {what} (a native object never meets an i686 one)"),
    );
    0x8007_0057u32 as i32
}

fn pack(lo: u32, hi: u32) -> u64 {
    u64::from(lo) | u64::from(hi) << 32
}

/// vmm_w64_call's x86 body: `entry` is its entry esp ([entry] return, +4 id, +8 the method's entry
/// esp, +12 the result buffer). Returns eax in the low half and, when non-zero, a TAIL target in the
/// high half (the asm jumps there with this stack untouched).
pub(super) unsafe extern "C" fn call_body(entry: u32) -> u64 {
    // SAFETY: our own stack: whoever called vmm_w64_call pushed its three arguments.
    let w = |o: u32| unsafe { *((entry + o) as *const u32) };
    let (id, esp, res) = (w(4), w(8), w(12));
    #[cfg(any(test, feature = "w64-mock"))]
    if let Some(r) = super::mock::provider_call(id, esp, res, entry) {
        return r;
    }
    let _ = esp;
    if NATIVE_LIVE.load(Relaxed) && missing_tls_array() {
        ensure_tls_array();
        if !missing_tls_array() {
            return pack(0, entries()[0]);
        }
    }
    unbound(id, res)
}

/// The private call ran its x86 body: T1 did not serve it. A decline for a missing TlsExpansionSlots
/// array (rev 2.5) is handled before this: call_body creates the array and re-issues the call by
/// jumping back to vmm_w64_call's entry on the same frame, once per thread. With native mode live that is the landed
/// case (the provider stopped serving: answer as it would, DXGI_ERROR_DEVICE_REMOVED); without it no
/// native face can exist, so the caller forged one: stop with a logged reason, never reading native
/// state.
fn unbound(id: u32, res: u32) -> u64 {
    let Some(m) = METHODS.get(id as usize) else {
        return pack(0x8007_0057, 0);
    };
    if !NATIVE_LIVE.load(Relaxed) {
        eprintln!(
            "vmmate-d3d: wow64face: {} reached the unbound private call without native mode; exiting",
            export_name(m)
        );
        // SAFETY: ends the process.
        unsafe { ExitProcess(0xe0d3_0064) }
    }
    log_once(
        &LOG_REMOVED,
        &format!(
            "the provider did not serve {} (landed): answering DXGI_ERROR_DEVICE_REMOVED",
            export_name(m)
        ),
    );
    if matches!(m.ret, Ret::U64 | Ret::F32) && res != 0 {
        let _ = InProc.write(res, &0u64.to_le_bytes());
    }
    pack(removed_value(m), 0)
}

/// vmm_w64_probe's x86 body: unbound, so native mode is refused (NOT_BOUND).
pub(super) unsafe extern "C" fn probe_body(entry: u32) -> u32 {
    // SAFETY: our own stack: the caller pushed one argument.
    let req = unsafe { *((entry + 4) as *const u32) };
    #[cfg(any(test, feature = "w64-mock"))]
    if let Some(hr) = super::mock::provider_probe(req) {
        return hr;
    }
    let mut b = [0u8; 4];
    b.copy_from_slice(&probe_mode::I686.to_le_bytes());
    let _ = InProc.write(req.wrapping_add(76), &b);
    let _ = InProc.write(req.wrapping_add(80), &refusal::NOT_BOUND.to_le_bytes());
    0x8000_4001
}

/// The calling thread's TLS word for `index`, where the provider writes the tail record (rev 2.4):
/// TEB32 TlsSlots at TEB + 0xE10 for indices < 64, else element index - 64 of TlsExpansionSlots
/// (its address at TEB + 0xF94; created here with TlsSetValue on a thread that has none yet, which
/// the thread-attach callback already did for threads started after the DLL loaded).
pub fn tls_word(index: u32) -> *mut u32 {
    let teb = teb();
    if index < 64 {
        return (teb + 0xe10 + 4 * index) as *mut u32;
    }
    let exp = (teb + 0xf94) as *const u32;
    // SAFETY: TEB32's TlsExpansionSlots pointer, this thread's own.
    if unsafe { *exp } == 0 {
        // SAFETY: an index this DLL allocated; TlsSetValue creates the expansion array.
        unsafe { TlsSetValue(index, std::ptr::null_mut()) };
    }
    // SAFETY: as above.
    let array = unsafe { *exp };
    if array == 0 {
        fatal("no TlsExpansionSlots array for the tail record");
    }
    // SAFETY: the array holds 1024 slots, index < 1088 (checked when allocated).
    (array + 4 * (index - 64)) as *mut u32
}

/// Indices TlsAlloc may give for the tail record: TlsSlots and TlsExpansionSlots (64 + 1024).
const TLS_LIMIT: u32 = 1088;

thread_local! {
    /// A record a nested stub (a re-issue that tailed again) hands back to the running stub's loop.
    static NESTED: Cell<Option<Tail>> = const { Cell::new(None) };
}

/// Waits the stubs did (tests).
pub static WAITS: AtomicU32 = AtomicU32::new(0);
/// AV touches the stubs did (tests).
pub static TOUCHES: AtomicU32 = AtomicU32::new(0);

/// The wait, AV and wake stubs' body. `entry` is the stub's entry esp. The record's VIA_PRIVATE bit
/// names the frame: set, the stub runs on vmm_w64_call's (+4 id, +8 the method's entry esp, +12 the
/// result; pop 12); clear, on the method's own (a TAIL at a method export). Returns eax low and the
/// bytes to pop high.
pub(super) unsafe extern "C" fn tail_body(entry: u32) -> u64 {
    // SAFETY: the stub's caller frame: a return address and at least one argument word.
    let w = |o: u32| unsafe { *((entry + o) as *const u32) };
    let Some(r) = regions_if_made() else {
        fatal("a tail stub ran before any probe")
    };
    // SAFETY: TLS words of this thread (TlsSlots or TlsExpansionSlots, index < 1088).
    let (w0, w1) = unsafe { (*tls_word(r.tls[0]), *tls_word(r.tls[1])) };
    // SAFETY: as above; the record is consumed.
    unsafe { *tls_word(r.tls[0]) = 0 };
    let Some((mut rec, via)) = tail_record(w0, w1) else {
        fatal("a tail stub ran without a valid tail record")
    };
    let id = u32::from(rec.method());
    if via && w(4) != id {
        fatal("a VIA_PRIVATE tail record's method is not the private call's");
    }
    if !via && !METHODS[id as usize].exported() {
        fatal("a tail record outside the private call names a method with no export");
    }
    let pop = if via {
        12
    } else {
        u32::from(METHODS[id as usize].pop)
    };
    if let Tail::Wake { slot, eax, .. } = rec {
        wake(r, slot);
        return pack(eax, pop);
    }
    if via && w(0) == entries()[6] {
        NESTED.set(Some(rec));
        return pack(0, 12);
    }
    let mut local = 0u64;
    let (esp, res) = if via { (w(8), w(12)) } else { (entry, 0) };
    let res = if res == 0 { &raw mut local as u32 } else { res };
    // SAFETY: the re-issue helper's own signature (cdecl, three words).
    let reissue: extern "C" fn(u32, u32, u32) -> u32 =
        unsafe { std::mem::transmute(entries()[5] as usize) };
    let mut repeat: Option<(u16, u32)> = None;
    let mut tries = 0u32;
    loop {
        match rec {
            Tail::Wait { token, method } => wait(r, token, tries, method),
            Tail::Av { access, addr, .. } => {
                if repeat == Some((access, addr)) {
                    raise_av(addr, access);
                    return pack(removed_failure(id), pop);
                }
                repeat = Some((access, addr));
                touch(addr, access);
            }
            Tail::Wake { .. } => unreachable!("handled before the loop and by the nested stub"),
        }
        tries += 1;
        let eax = reissue(id, esp, res);
        match NESTED.take() {
            Some(next) if next.method() == rec.method() => rec = next,
            Some(_) => fatal("a re-issued call tailed with another method's record"),
            None => return pack(eax, pop),
        }
    }
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlWaitOnAddress(
        addr: *const c_void,
        cmp: *const c_void,
        size: usize,
        timeout: *const i64,
    ) -> i32;
    fn RtlWakeAddressAll(addr: *const c_void);
}

/// Stale waits (the slot's seq is not the token's): retried at once (tests).
pub static STALE: AtomicU32 = AtomicU32::new(0);
/// Lock waits (RtlWaitOnAddress) and wakes the stubs did (tests).
pub static LOCK_WAITS: AtomicU32 = AtomicU32::new(0);
pub static WAKES: AtomicU32 = AtomicU32::new(0);

/// One wait for a WAIT record, from the thread's WaitSlot: FENCE and ROOM through today's executor
/// wait (magic_gpu_wait(handle, value), bounded, and a backoff once it reports the executor gone), LOCK on
/// the lock word (RtlWaitOnAddress while it holds the slot's value). A stale slot retries at once (with
/// a backoff after four in a row; Token::STALE, no free slot, yields first: rev 2.6); a fence wait that
/// comes back short also backs off;
/// without winemagic's executor (plain Wine, tests) a fence wait backs off instead.
fn wait(r: &Regions, token: Token, tries: u32, method: u16) {
    WAITS.fetch_add(1, Relaxed);
    if token == Token::STALE {
        STALE.fetch_add(1, Relaxed);
        // SAFETY: no preconditions. Checked before any slot read: Token(0) would match a zeroed slot 0.
        unsafe { SwitchToThread() };
        return;
    }
    let Some(s) = wait_slot(&InProc, r.slab, token.slot())
        .filter(|s| s.seq == token.seq() && s.kind == token.kind())
    else {
        STALE.fetch_add(1, Relaxed);
        if tries >= 4 {
            backoff(tries);
        }
        return;
    };
    match s.kind {
        abi::token_kind::LOCK if s.word != 0 && s.word < 1 << 32 && s.word % 4 == 0 => {
            // D9N (S1's gap): a word in a d9 block is waited on only from inside
            // the live block, so its final teardown frees it after the last such waiter; a word in
            // neither the slab nor a live block is never read (a retry finds the device gone)
            let word = s.word as u32;
            let in_slab = word >= r.slab && word - r.slab <= SLAB_LEN - 4;
            let block = if in_slab {
                None
            } else {
                let Some(b) = BLOCKS.enter(word) else {
                    STALE.fetch_add(1, Relaxed);
                    backoff(tries);
                    return;
                };
                Some(b)
            };
            LOCK_WAITS.fetch_add(1, Relaxed);
            let value = s.value as u32;
            let wait_for = |ticks: i64| {
                let timeout = -ticks;
                // SAFETY: a lock word (guest memory, 4-aligned; a d9 word inside its entered block);
                // RtlWaitOnAddress only reads it (a compare-wait: it returns at once unless the word
                // still holds value).
                unsafe {
                    RtlWaitOnAddress(
                        s.word as usize as *const c_void,
                        (&raw const value).cast(),
                        4,
                        &timeout,
                    )
                };
            };
            if block.is_some() {
                // A d9 word may be RESETTING's or the lock a Reset holds while its fs.apply sends
                // this thread's windows messages, and a sent message does not end the wait: the
                // same 100 ms bound in D9_SLICES slices, delivering sent messages before each.
                // A WndProc they run may call D3D back on this thread
                // between slices: nothing of this call is live across a LOCK tail (the tail
                // record was consumed above, a LOCK wait writes no answer word, the provider's
                // per-call HOST answer is taken at each call's start and gated by host_asked, which
                // a LOCK tail does not set, and NESTED belongs to the re-issue below, not yet made).
                for _ in 0..D9_SLICES {
                    pump_sent_messages();
                    // SAFETY: as above; an atomic read of the word.
                    let now = unsafe {
                        (*(s.word as usize as *const AtomicU32))
                            .load(std::sync::atomic::Ordering::Acquire)
                    };
                    if now != value {
                        break;
                    }
                    wait_for(1_000_000 / i64::from(D9_SLICES));
                }
            } else {
                // Bounded at 100 ms so a lost wake costs one retry, never a hang.
                wait_for(1_000_000);
            }
            if let Some(b) = block
                && BLOCKS.leave(b)
            {
                free_block(b);
            }
        }
        // rev 2.9: a query only Win32 answers; the answer goes into the TLS words for the re-issue
        abi::token_kind::HOST if s.value == u64::from(abi::host_query::CLIENT_SIZE) => {
            let value = client_size(s.word as u32);
            let w0 = abi::answer::word0(abi::host_query::CLIENT_SIZE, method, token.seq());
            // SAFETY: this thread's TLS words of the tail record (the record was consumed).
            unsafe {
                *tls_word(r.tls[1]) = value;
                *tls_word(r.tls[0]) = w0;
            }
        }
        // D9N W1: a guest arena region (64 KiB multiples, at most 1 GiB); base 0 when refused or failed
        abi::token_kind::HOST if s.value == u64::from(abi::host_query::ALLOC) => {
            let bytes = s.word;
            let base = if bytes != 0 && bytes % (64 << 10) == 0 && bytes <= 1 << 30 {
                // SAFETY: a fresh private region; MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE.
                unsafe { VirtualAlloc(std::ptr::null_mut(), bytes as usize, 0x3000, 0x04) as u32 }
            } else {
                0
            };
            let w0 = abi::answer::word0(abi::host_query::ALLOC, method, token.seq());
            // SAFETY: this thread's TLS words of the tail record (the record was consumed).
            unsafe {
                *tls_word(r.tls[1]) = base;
                *tls_word(r.tls[0]) = w0;
            }
        }
        // rev 2.10 (G24): RegisterVideoMemoryBudgetChangeNotificationEvent's duplicate of the event
        abi::token_kind::HOST if s.value == u64::from(abi::host_query::DUP_EVENT) => {
            let value = dup_event(s.word as u32);
            let w0 = abi::answer::word0(abi::host_query::DUP_EVENT, method, token.seq());
            // SAFETY: this thread's TLS words of the tail record (the record was consumed).
            unsafe {
                *tls_word(r.tls[1]) = value;
                *tls_word(r.tls[0]) = w0;
            }
        }
        abi::token_kind::FENCE | abi::token_kind::ROOM => match gpu_wait() {
            Some(f) => {
                // SAFETY: winemagic's magic_gpu_wait (handle, fence, timeout ms) -> completed fence.
                let done = unsafe { f(s.handle, s.value, 100) };
                if done >= vmmate_gpucmd::ring::WAIT_REMOVED || done < s.value {
                    backoff(tries);
                }
            }
            None => backoff(tries),
        },
        _ => backoff(tries),
    }
}

/// D9N: a wait on a d9 word is cut into this many slices of its 100 ms (5 ms each), with this
/// thread's sent messages delivered before each.
pub const D9_SLICES: u32 = 20;

/// Delivers the messages other threads sent to this thread's windows (PeekMessage with
/// PM_QS_SENDMESSAGE removes nothing from the queue).
fn pump_sent_messages() {
    use windows::Win32::UI::WindowsAndMessaging::{
        MSG, PM_NOREMOVE, PM_QS_SENDMESSAGE, PeekMessageW,
    };
    let mut m = MSG::default();
    // SAFETY: a local out structure; no window filter.
    let _ = unsafe { PeekMessageW(&mut m, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE) };
}

type GpuWait = unsafe extern "C" fn(u64, u64, u32) -> u64;

fn gpu_wait() -> Option<GpuWait> {
    static F: OnceLock<Option<GpuWait>> = OnceLock::new();
    *F.get_or_init(|| {
        let p = crate::com::winemagic_proc(windows::core::s!("magic_gpu_wait"))?;
        // SAFETY: signature fixed by the winemagic.drv spec (com.rs GpuWaitFn).
        Some(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, GpuWait>(p) })
    })
}

/// A WAKE record: the provider released a lock word with CONTENDED set; wake its waiters. Rev 2.9:
/// a KICK slot (a Present the provider committed) also kicks its executor here, on this Wine thread,
/// so winemagic looks the window's placement up as it does for an i686 device. Rev 2.10 (G24): an
/// EVENT slot (a video memory budget change) sets the provider's duplicate of the app's event, a
/// CLOSE slot closes one the provider no longer needs.
fn wake(r: &Regions, slot: u8) {
    let Some(s) = wait_slot(&InProc, r.slab, u32::from(slot)) else {
        return;
    };
    if matches!(s.kind, abi::slot_kind::EVENT | abi::slot_kind::CLOSE) {
        if s.value != 0 && s.value < 1 << 32 {
            let h = windows::Win32::Foundation::HANDLE(s.value as usize as *mut c_void);
            if s.kind == abi::slot_kind::EVENT {
                BUDGET_EVENTS.fetch_add(1, Relaxed);
                // SAFETY: a duplicate this process made at Register; the provider closes it only
                // once no EVENT slot carrying it can still be read.
                let _ = unsafe { windows::Win32::System::Threading::SetEvent(h) };
            } else {
                // SAFETY: as above; the provider hands each duplicate to one CLOSE.
                let _ = unsafe { windows::Win32::Foundation::CloseHandle(h) };
            }
        }
        return;
    }
    if s.kind == abi::slot_kind::TEARDOWN && s.value != 0 && s.value < 1 << 32 {
        teardown(s.value as u32);
    }
    if !matches!(
        s.kind,
        abi::token_kind::LOCK | abi::slot_kind::KICK | abi::slot_kind::TEARDOWN
    ) {
        return;
    }
    if s.word != 0 && s.word < 1 << 32 {
        WAKES.fetch_add(1, Relaxed);
        // SAFETY: wakes the waiters of a guest address; nothing is dereferenced.
        unsafe { RtlWakeAddressAll(s.word as usize as *const c_void) };
    }
    if s.kind == abi::slot_kind::KICK
        && s.handle != 0
        && let Some(k) = gpu_kick_async()
    {
        KICKS.fetch_add(1, Relaxed);
        // SAFETY: winemagic's magic_gpu_kick_async(handle, hwnd); a detached handle is ignored.
        unsafe { k(s.handle, s.value) };
    }
}

/// Present kicks the wake stub did (tests).
pub static KICKS: AtomicU32 = AtomicU32::new(0);

/// Budget change events the wake stub set (tests).
pub static BUDGET_EVENTS: AtomicU32 = AtomicU32::new(0);

/// D9N W3a: guest arena regions given back (teardown entries of kind FREE).
pub static ARENA_FREES: AtomicU32 = AtomicU32::new(0);

/// D9N W3a: runs the teardown queue of the device's d9 block at block (a WAKE of slot kind
/// TEARDOWN): each FREE entry's region is VirtualFreed. Every entry is claimed by moving the tail
/// past it with a CAS, so two threads' wake stubs never run one entry twice. A queue the app
/// scribbled on (more entries than slots) is dropped, never run.
fn teardown(block: u32) {
    // inside the live block while its queue is read; a block already doomed or freed is not ours
    // to touch (its final teardown drained it)
    match BLOCKS.enter(block) {
        Some(b) if b == block => {}
        Some(other) => {
            // an address inside another device's block: not a block base, leave it untouched
            if BLOCKS.leave(other) {
                free_block(other);
            }
            return;
        }
        None => return,
    }
    let mut device = false;
    let q = block.wrapping_add(abi::d9::TEARDOWN);
    // SAFETY: the head and tail words of a d9 block this DLL VirtualAlloc'd (4-aligned guest memory
    // that lives as long as its device; the provider names only a live device's block).
    let (head, tail) = unsafe {
        (
            &*(q as usize as *const AtomicU32),
            &*(q.wrapping_add(4) as usize as *const AtomicU32),
        )
    };
    let entry = |i: u32| {
        let e = q.wrapping_add(8 + i * 8) as usize;
        // SAFETY: slot i of the same queue (two words); the provider rewrites it only after the tail
        // has moved past it.
        unsafe {
            (
                std::ptr::read_volatile(e as *const u32),
                std::ptr::read_volatile((e + 4) as *const u32),
            )
        }
    };
    abi::d9::drain_teardown(head, tail, entry, |kind, id| match kind {
        abi::d9::teardown::FREE if id != 0 => {
            ARENA_FREES.fetch_add(1, Relaxed);
            // SAFETY: a region the HOST ALLOC answer made (MEM_RELEASE of its base), claimed by this
            // thread alone.
            unsafe { VirtualFree(id as usize as *mut c_void, 0, 0x8000) };
        }
        // D9N §6f S3: the device's i686 parts (its companion: the focus watch and display mode,
        // the cursor, the IDirect3D9 reference), on this Wine thread
        abi::d9::teardown::DEVICE => {
            device = true;
            crate::d3d9::com::face9::teardown_device(id);
        }
        abi::d9::teardown::SURFACE_DC => crate::d3d9::com::face9::teardown_dc(id),
        _ => {}
    });
    // the DEVICE entry is the block's last: nobody enters it from now on, and the last thread
    // inside (this one, or a lock waiter still in RtlWaitOnAddress) releases it
    if device {
        let _ = BLOCKS.doom(block);
    }
    if BLOCKS.leave(block) {
        free_block(block);
    }
}

type GpuKickAsync = unsafe extern "C" fn(u64, u64);

fn gpu_kick_async() -> Option<GpuKickAsync> {
    static F: OnceLock<Option<GpuKickAsync>> = OnceLock::new();
    *F.get_or_init(|| {
        let p = crate::com::winemagic_proc(windows::core::s!("magic_gpu_kick_async"))?;
        // SAFETY: signature fixed by the winemagic.drv spec (com.rs GpuKickAsyncFn).
        Some(unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, GpuKickAsync>(p)
        })
    })
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetClientRect(hwnd: *mut c_void, rect: *mut [i32; 4]) -> i32;
}

/// Rev 2.9: GetClientRect(hwnd) as a HOST answer: width | height << 16 (each 1..65535), 0 on failure.
fn client_size(hwnd: u32) -> u32 {
    let mut rc = [0i32; 4];
    // SAFETY: writes the RECT.
    if unsafe { GetClientRect(hwnd as usize as *mut c_void, &mut rc) } == 0 {
        return 0;
    }
    abi::answer::client_size((rc[2] - rc[0]).max(0) as u32, (rc[3] - rc[1]).max(0) as u32)
}

/// Rev 2.10: a duplicate of event within this process (same access), 0 on failure.
fn dup_event(event: u32) -> u32 {
    use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
    use windows::Win32::System::Threading::GetCurrentProcess;
    if event == 0 {
        return 0;
    }
    let mut dup = HANDLE::default();
    // SAFETY: duplicating a handle within this process into a local out value.
    let ok = unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(
            me,
            HANDLE(event as usize as *mut c_void),
            me,
            &mut dup,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok.is_err() {
        return 0;
    }
    dup.0 as usize as u32
}

fn removed_failure(id: u32) -> u32 {
    match METHODS.get(id as usize).map_or(Ret::Hresult, |m| m.ret) {
        Ret::Hresult => 0x8000_4005,
        _ => 0,
    }
}

/// Without an executor wait (plain Wine): spin, yield, then sleep 1 ms; the retry re-checks, so no
/// wake is lost.
fn backoff(tries: u32) {
    if tries < 8 {
        for _ in 0..64 {
            std::hint::spin_loop();
        }
    } else if tries < 32 {
        // SAFETY: no preconditions.
        unsafe { SwitchToThread() };
    } else {
        // SAFETY: no preconditions.
        unsafe { Sleep(1) };
    }
}

/// Touches the faulting address the way the provider's copy did, so a guard page, a write watch or
/// a missing commit resolves through the guest's own handlers, or the guest gets its own AV here.
fn touch(addr: u32, access: u16) {
    TOUCHES.fetch_add(1, Relaxed);
    if access == abi::access::WRITE {
        // SAFETY: deliberately the app's address: a fault here is the app's access violation.
        unsafe { std::arch::asm!("lock or byte ptr [{a}], 0", a = in(reg) addr, options(nostack)) };
    } else {
        // SAFETY: as above, a read.
        unsafe { std::ptr::read_volatile(addr as *const u8) };
    }
}

/// The second fault at one address within a repeat: STATUS_ACCESS_VIOLATION with that address
/// (ExceptionInformation: 0 read / 1 write, the address), so it never loops.
fn raise_av(addr: u32, access: u16) {
    let info = [usize::from(access == abi::access::WRITE), addr as usize];
    // SAFETY: a continuable software exception; the guest's handlers decide.
    unsafe { RaiseException(0xc000_0005, 0, 2, info.as_ptr()) };
}

fn fatal(what: &str) -> ! {
    eprintln!("vmmate-d3d: wow64face: {what}; exiting");
    // SAFETY: ends the process.
    unsafe { ExitProcess(0xe0d3_0065) }
}
