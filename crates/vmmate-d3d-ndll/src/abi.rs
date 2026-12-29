//! The provider's C ABI (NDLL ABI v2, slot 1; contract rev 2.3): vmm_ndll_abi / host / exports /
//! call, the probe (vmm_w64_probe) and the private call (vmm_w64_call). Native mode is on unless
//! VMMATE_D3D_WOW64_NATIVE=0: then the probe answers I686 and the i686 front runs as before.
//!
//! TAIL targets come from the export rows' aux names (rev 2.3): the probe row carries
//! [vmm_w64_wait, vmm_w64_av], every method row and the private-call row [vmm_w64_wake, 0]; the
//! first method call after the first native probe hands all three to ctx::call::set_tails.

use std::ffi::{CString, c_char};
use std::sync::{Arc, Mutex, Once, OnceLock};

use vmmate_d3d_w64abi::methods::{METHODS, VTABLES};
use vmmate_d3d_w64abi::{
    self as abi, NdllCallV2, NdllHost, Ret, probe_kind, probe_mode, refusal, ret_code,
    slab as layout, token_kind,
};

use crate::call::{Stop, hr};
use crate::ctx::call::{self as cc, Site, Tails};
use crate::ctx::methods::Dispatch;
use crate::device::{self, REFUSED_FLAGS, pick_level};
use crate::dispatch::{self, Handler};
use crate::exec::{Executor, Gpu};
use crate::guest::{Guest, Host};
use crate::slab::Slab;
use crate::table::{TABLE, Table};

/// vmm_ndll_call ids of the two non-method exports (method rows use the method id).
pub const PROBE_ID: u32 = 0xf000;
pub const PRIVATE_ID: u32 = 0xf001;
/// Probe's size (rev 2.9) and the offsets of its outputs.
const PROBE_LEN: usize = std::mem::size_of::<abi::Probe>();
const PROBE_MODE: u32 = abi::probe_out::MODE;
/// stdcall pops: the probe (req) and the private call (id, entry_esp, result).
const PROBE_POP: u32 = 4;
const PRIVATE_POP: u32 = 12;
/// TLS indices the tail record can use (rev 2.4): TlsSlots 0-63, TlsExpansionSlots 64-1087.
const TLS_INDICES: u32 = 1088;
/// TEB32's TlsExpansionSlots pointer.
const TEB32_TLS_EXPANSION: u32 = 0xf94;

/// Feature levels a probe reads at most (D3D11CreateDevice takes 7 today).
const MAX_LEVELS: u32 = 16;

/// What the first native probe of the process fixed: its one slab and the tail stubs.
pub struct Process {
    slab: OnceLock<(u32, Arc<Mutex<Slab>>)>,
    /// (wait stub, AV stub, the TLS indices, guest address of WaitSlot 0).
    stubs: OnceLock<(u32, u32, [u32; 2], u32)>,
    tails: Once,
}

impl Process {
    pub const fn new() -> Process {
        Process {
            slab: OnceLock::new(),
            stubs: OnceLock::new(),
            tails: Once::new(),
        }
    }

    /// The process's slab: built from the first probe's (its vtable directory read once), the
    /// same one for every later probe (None: a different slab, or an unreadable directory).
    fn slab(&self, g: &impl Guest, base: u32, len: u32) -> Option<Arc<Mutex<Slab>>> {
        if let Some((b, s)) = self.slab.get() {
            return (*b == base).then(|| s.clone());
        }
        let mut dir = vec![0u8; 4 * VTABLES.len()];
        g.read(base.checked_add(layout::VTBL_DIR)?, &mut dir).ok()?;
        let dir = dir
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        let s = Arc::new(Mutex::new(Slab::new(
            base.checked_add(layout::FACES)?,
            len - layout::FACES,
            dir,
        )?));
        let (b, s) = self.slab.get_or_init(|| (base, s));
        (*b == base).then(|| s.clone())
    }
}

impl Default for Process {
    fn default() -> Process {
        Process::new()
    }
}

/// Log each refusal reason once (the i686 side logs its own line too).
fn note_refusal(why: u32) {
    static SEEN: Mutex<u32> = Mutex::new(0);
    let mut s = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if why < 32 && *s & 1 << why == 0 {
        *s |= 1 << why;
        eprintln!("vmmate-d3d-ndll: probe refused native mode (refusal {why})");
    }
}

/// Little-endian u32 i of b.
fn word(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]])
}

/// vmm_w64_probe(req): decide the mode of one creation and, when NATIVE, create it and write its
/// outs (the HRESULT is the creation's). I686: S_OK and nothing written but the mode and why.
#[allow(clippy::too_many_arguments, reason = "the ABI call record, unpacked")]
pub fn probe<G: Guest>(
    t: &'static Table,
    g: &G,
    p: &Process,
    exec: Option<&dyn Executor>,
    req: u32,
    aux: [u64; 2],
    bound: &dyn Fn(u32) -> bool,
    switch: bool,
) -> u32 {
    // The contract word before the grown record (an older DLL's is shorter)
    match g.read_u32(req) {
        Ok(c) if c == abi::CONTRACT => {}
        Ok(_) => {
            note_refusal(refusal::CONTRACT);
            let mut o = [0u8; 8];
            o[..4].copy_from_slice(&probe_mode::I686.to_le_bytes());
            o[4..].copy_from_slice(&refusal::CONTRACT.to_le_bytes());
            let _ = g.write(req.wrapping_add(PROBE_MODE), &o);
            return hr::S_OK;
        }
        Err(_) => return hr::S_OK,
    }
    let mut b = [0u8; PROBE_LEN];
    if g.read(req, &mut b).is_err() {
        return hr::S_OK;
    }
    hand_back_retired(g, req);
    let decide = |mode: u32, why: u32| {
        let mut o = [0u8; 8];
        o[..4].copy_from_slice(&mode.to_le_bytes());
        o[4..].copy_from_slice(&why.to_le_bytes());
        let _ = g.write(req.wrapping_add(PROBE_MODE), &o);
    };
    let refuse = |why: u32| {
        note_refusal(why);
        decide(probe_mode::I686, why);
        hr::S_OK
    };
    let (contract, kind, slab, slab_len) = (word(&b, 0), word(&b, 1), word(&b, 2), word(&b, 3));
    let (args, tls, private_call) = (word(&b, 8), [word(&b, 16), word(&b, 17)], word(&b, 18));
    if !switch {
        return refuse(refusal::SWITCH_OFF);
    }
    let (Ok(wait), Ok(av)) = (u32::try_from(aux[0]), u32::try_from(aux[1])) else {
        return refuse(refusal::CONTRACT);
    };
    if contract != abi::CONTRACT
        || slab_len < layout::MIN_LEN
        || wait == 0
        || av == 0
        || tls.iter().any(|&i| i >= TLS_INDICES)
    {
        return refuse(refusal::CONTRACT);
    }
    if !bound(private_call) {
        return refuse(refusal::NOT_BOUND);
    }
    let Some(exec) = exec else {
        return refuse(refusal::UNCOVERED);
    };
    if word(&b, 28) != 0 {
        crate::dxgi::load_display(g, word(&b, 28));
    }
    let Some(slab) = p.slab(g, slab, slab_len) else {
        return refuse(refusal::CONTRACT);
    };
    let _ = p.stubs.set((wait, av, tls, layout_slots(p)));
    match kind {
        probe_kind::DEVICE => {
            let regions = [(word(&b, 4), word(&b, 5)), (word(&b, 6), word(&b, 7))];
            let gpu = gpu_of(g, &b);
            probe_device(
                t, g, &slab, exec, &gpu, req, args, regions, &decide, &refuse,
            )
        }
        probe_kind::D3D9_DEVICE => {
            let gpu = gpu_of(g, &b);
            let block = (word(&b, 6), word(&b, 7));
            let a = std::array::from_fn(|i| word(&b, 8 + i));
            probe_d9(t, g, &slab, exec, &gpu, req, a, block, &decide, &refuse)
        }
        probe_kind::FACTORY => probe_factory(t, g, &slab, 0, args, &decide, &refuse),
        probe_kind::FACTORY2 => match g.read_u32(args) {
            Ok(flags) => probe_factory(t, g, &slab, flags, args + 4, &decide, &refuse),
            Err(_) => refuse(refusal::CONTRACT),
        },
        _ => refuse(refusal::UNCOVERED),
    }
}

/// Guest address of WaitSlot 0 of the process's slab.
fn layout_slots(p: &Process) -> u32 {
    p.slab
        .get()
        .map_or(0, |(b, _)| b.wrapping_add(layout::WAIT_SLOTS))
}

/// D3D11CreateDevice(adapter, driver, software, flags, levels, n, sdk, ppDevice, pLevel, ppCtx).
/// Anything today's i686 device would answer differently (an i686 adapter, a software or WARP
/// driver, DEBUG or VIDEO_SUPPORT with a NULL adapter, an uncovered level, an unreadable
/// argument) stays I686. With a native adapter there is no i686 fallback, so DEBUG and
/// VIDEO_SUPPORT are accepted (and returned by GetCreationFlags, as com.rs does). regions: the
/// probe's dynpool and readback memory, attached to the new device's transfer state.
#[allow(clippy::too_many_arguments, reason = "the probe record, unpacked")]
fn probe_device<G: Guest>(
    t: &'static Table,
    g: &G,
    slab: &Arc<Mutex<Slab>>,
    exec: &dyn Executor,
    gpu: &Gpu,
    req: u32,
    args: u32,
    regions: [(u32, u32); 2],
    decide: &dyn Fn(u32, u32),
    refuse: &dyn Fn(u32) -> u32,
) -> u32 {
    let mut b = [0u8; 40];
    if g.read(args, &mut b).is_err() {
        return refuse(refusal::CONTRACT);
    }
    let a = |i| word(&b, i);
    let (adapter_face, driver, flags, levels, n) = (a(0), a(1), a(3), a(4), a(5));
    let (pp_device, p_level, pp_ctx) = (a(7), a(8), a(9));
    let adapter = if adapter_face == 0 {
        None
    } else {
        match t.resolve(g, adapter_face) {
            Some((h, p)) if p.kind == crate::table::Kind::Adapter => Some(h),
            Some(_) => return refuse(refusal::UNCOVERED),
            None => return refuse(refusal::CROSS_MODE),
        }
    };
    if (adapter_face == 0 && driver != 1) || (adapter_face != 0 && driver != 0) {
        return refuse(refusal::UNCOVERED);
    }
    if (adapter.is_none() && flags & REFUSED_FLAGS != 0)
        || n > MAX_LEVELS
        || (n != 0 && levels == 0)
    {
        return refuse(refusal::UNCOVERED);
    }
    let mut lv = vec![0u8; 4 * n as usize];
    if g.read(levels, &mut lv).is_err() {
        return refuse(refusal::CONTRACT);
    }
    let lv: Vec<u32> = (0..n as usize).map(|i| word(&lv, i)).collect();
    let Some(level) = pick_level(&lv) else {
        return refuse(refusal::UNCOVERED);
    };
    // rev 2.9: a device records for the executor the i686 side attached (validate-only creation
    // needs none: the i686 side attaches only when ppDevice is set, 880 row 191 L6)
    let bound = if pp_device == 0 {
        None
    } else {
        match exec.bind(gpu) {
            Err(crate::exec::Uncovered) => return refuse(refusal::UNCOVERED),
            Ok(b) => b,
        }
    };
    for out in [pp_device, p_level, pp_ctx] {
        if out != 0 && g.write_u32(out, 0).is_err() {
            return refuse(refusal::CONTRACT);
        }
    }
    decide(probe_mode::NATIVE, refusal::NONE);
    if p_level != 0 {
        let _ = g.write_u32(p_level, level);
    }
    if pp_device == 0 {
        return hr::S_FALSE;
    }
    let dev: &dyn Executor = bound.as_deref().unwrap_or(exec);
    // 880 row 191 M1: ownership moves at one point, the copy_out of gpu_owned = 1, before anything
    // records into the ring; from there every exit detaches and retires through Owned's drop
    let owned = match dev.owned() {
        Some(o) => {
            if g.write_u32(req.wrapping_add(abi::probe_out::GPU_OWNED), 1)
                .is_err()
            {
                // still the i686 side's: it detaches and frees the regions itself
                std::mem::forget(o);
                return hr::E_OUTOFMEMORY;
            }
            Some(o)
        }
        None => None,
    };
    match device::create_device_owning(t, g, slab, dev, level, flags, pp_ctx != 0, owned, adapter) {
        Err(e) => e,
        Ok(c) => {
            attach_regions(t, g, c.device, level, regions);
            let _ = g.write_u32(pp_device, c.device_face);
            if let Some((_, f)) = c.context {
                let _ = g.write_u32(pp_ctx, f);
            }
            hr::S_OK
        }
    }
}

/// D9N §6f S1: IDirect3D9::CreateDevice and IDirect3D9Ex::CreateDeviceEx, after the i686 shim ran
/// new_device's checks and filled the present parameters (GetClientRect). Stays I686 for: the
/// D3D9 family off (VMMATE_D3D9_NATIVE=0), a row with no native handler yet (UNCOVERED, the run-time
/// coverage: every device stays i686 until S2), an adapter other than 0, a device type other than
/// HAL, ADAPTERGROUP_DEVICE or a behaviour flag com.rs does not run with
/// ([crate::d9dev::HANDLED_FLAGS]), present parameters the portable rules refuse, and an executor
/// it cannot bind. The device's d9 block is Probe::readback (base, length); its face goes to OUT.
/// a: Probe::args itself, inline ([abi::d9::probe_args]), not a pointer to an argument block.
#[allow(clippy::too_many_arguments, reason = "the probe record, unpacked")]
fn probe_d9<G: Guest>(
    t: &'static Table,
    g: &G,
    slab: &Arc<Mutex<Slab>>,
    exec: &dyn Executor,
    gpu: &Gpu,
    req: u32,
    a: [u32; 8],
    (block, block_len): (u32, u32),
    decide: &dyn Fn(u32, u32),
    refuse: &dyn Fn(u32) -> u32,
) -> u32 {
    use crate::d9dev::{self, DEVTYPE_HAL, HANDLED_FLAGS};
    use abi::d9::probe_args as pa;
    if !crate::d9arena::native_on() {
        return refuse(refusal::SWITCH_OFF);
    }
    if !crate::d9dispatch::covered() {
        return refuse(refusal::UNCOVERED);
    }
    if block == 0 || block_len < abi::d9::BLOCK_LEN || !block.is_multiple_of(16) || a[pa::OUT] == 0
    {
        return refuse(refusal::CONTRACT);
    }
    let flags = a[pa::BEHAVIOR_FLAGS];
    if a[pa::ADAPTER] != 0 || a[pa::DEVICE_TYPE] != DEVTYPE_HAL || flags & !HANDLED_FLAGS != 0 {
        return refuse(refusal::UNCOVERED);
    }
    let ex = a[pa::EX] != 0;
    let Ok(params) = d9dev::read_present_params(g, a[pa::PRESENT_PARAMS]) else {
        return refuse(refusal::CONTRACT);
    };
    let pp = d9dev::present_params(&params);
    if pp.width == 0
        || pp.height == 0
        || crate::d3d9::rules9::check_present_params(&pp, ex).is_err()
    {
        return refuse(refusal::UNCOVERED);
    }
    let bound = match exec.bind(gpu) {
        Err(crate::exec::Uncovered) => return refuse(refusal::UNCOVERED),
        Ok(b) => b,
    };
    if g.write_u32(a[pa::OUT], 0).is_err() {
        return refuse(refusal::CONTRACT);
    }
    let dev: &dyn Executor = bound.as_deref().unwrap_or(exec);
    // 880 row 548 L2: what can fail for want of resources is taken before NATIVE is decided, so
    // such a failure refuses and the app gets today's i686 device instead of E_OUTOFMEMORY
    let Ok(prep) = d9dev::prepare(g, slab, dev, block) else {
        return refuse(refusal::UNCOVERED);
    };
    decide(probe_mode::NATIVE, refusal::NONE);
    let owned = match dev.owned() {
        Some(o) => {
            if g.write_u32(req.wrapping_add(abi::probe_out::GPU_OWNED), 1)
                .is_err()
            {
                std::mem::forget(o);
                prep.cancel(g, slab);
                return hr::E_OUTOFMEMORY;
            }
            Some(o)
        }
        None => None,
    };
    let c = d9dev::Create9 {
        block,
        companion: a[pa::COMPANION],
        ex,
        creation: [
            a[pa::ADAPTER],
            a[pa::DEVICE_TYPE],
            a[pa::FOCUS_WINDOW],
            flags,
        ],
        params,
        gpu: owned,
    };
    match d9dev::create_prepared(t, g, slab, dev, prep, c) {
        Err(e) => e,
        Ok(c) => {
            let _ = g.write_u32(a[pa::OUT], c.face);
            static LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "vmmate-d3d-ndll: a Direct3D 9{} device runs native (D9N)",
                    if ex { "Ex" } else { "" }
                );
            }
            hr::S_OK
        }
    }
}

/// Rev 2.9: the probe's executor attachment (Probe words 21-27).
fn gpu_of<G: Guest>(g: &G, b: &[u8]) -> Gpu {
    let (ring, ring_len, heap, heap_len) = (word(b, 21), word(b, 22), word(b, 23), word(b, 24));
    Gpu {
        ring,
        ring_len,
        heap,
        heap_len,
        ring_host: if ring == 0 { 0 } else { g.host(ring) },
        heap_host: if heap == 0 { 0 } else { g.host(heap) },
        handle: u64::from(word(b, 25)) | u64::from(word(b, 26)) << 32,
        flags: word(b, 27),
    }
}

/// Rev 2.9: up to two detached (ring, heap) pairs into Probe::retired at every probe; pairs whose
/// copy_out failed go back to the queue (880 row 191 M2).
fn hand_back_retired<G: Guest>(g: &G, req: u32) {
    let pairs = crate::exec::take_retired();
    if pairs.is_empty() {
        return;
    }
    let mut o = [0u8; 16];
    for (i, (ring, heap)) in pairs.iter().enumerate() {
        o[8 * i..8 * i + 4].copy_from_slice(&ring.to_le_bytes());
        o[8 * i + 4..8 * i + 8].copy_from_slice(&heap.to_le_bytes());
    }
    if g.write(req.wrapping_add(abi::probe_out::RETIRED), &o)
        .is_err()
    {
        crate::exec::unretire(&pairs);
    }
}

/// Hand the probe's guest regions (Map's DYNAMIC pool and readback memory) to the device's
/// transfer state. A region another device already holds is refused there (logged once): that
/// device's Maps then take the shadow path.
fn attach_regions<G: Guest>(
    t: &Table,
    g: &G,
    dev: crate::table::Handle,
    level: u32,
    r: [(u32, u32); 2],
) {
    use crate::ctx::xfer::xfer_mem::Region;
    let region = |(base, len): (u32, u32)| match (base, len) {
        (0, _) | (_, 0) => Region {
            base: 0,
            len: 0,
            host: 0,
        },
        _ => Region {
            base,
            len,
            host: g.host(base) as usize,
        },
    };
    let Ok(Some(mut guard)) = device::lock_of(t, dev) else {
        return;
    };
    let Some((st, _)) = device::parts(&mut guard) else {
        return;
    };
    // SAFETY: the i686 side reserved both regions committed read/write for the life of the
    // process and hands them to nothing but the provider (Probe::dynpool, Probe::readback).
    let ok = unsafe {
        st.ctx.xfer.attach(
            region(r[0]),
            region(r[1]),
            level,
            crate::devquery::caps11_next(),
        )
    };
    if !ok {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            eprintln!("vmmate-d3d-ndll: a device's transfer regions overlap another's")
        });
    }
}

/// CreateDXGIFactory / 1 (riid, ppFactory) and, after its flags, CreateDXGIFactory2.
fn probe_factory<G: Guest>(
    t: &'static Table,
    g: &G,
    slab: &Arc<Mutex<Slab>>,
    flags: u32,
    args: u32,
    decide: &dyn Fn(u32, u32),
    refuse: &dyn Fn(u32) -> u32,
) -> u32 {
    let (Ok(riid), Ok(out)) = (g.read_u32(args), g.read_u32(args.wrapping_add(4))) else {
        return refuse(refusal::CONTRACT);
    };
    if out == 0 || g.write_u32(out, 0).is_err() {
        return refuse(refusal::CONTRACT);
    }
    decide(probe_mode::NATIVE, refusal::NONE);
    let c = match crate::dxgi::factory_create(t, g, slab, flags) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let answer = match crate::dxgi::query(t, g, c.factory, riid, out) {
        Ok(h) => h,
        Err(_) => hr::E_INVALIDARG,
    };
    if let Ok(Some(mut guard)) = device::lock_of(t, c.factory)
        && guard.objs().release(c.factory) == Some(0)
    {
        crate::dxgi::release_locked(g, &mut guard, c.factory);
    }
    crate::dxgi::run_deferred(crate::calltls::CallTls::here(), t, g);
    answer
}

/// Run method id (a method export, or the private call's method): W3a's context rows first, then
/// W3b's; a Stop becomes the AV, LOCK or FENCE tail.
#[allow(clippy::too_many_arguments, reason = "the ABI call record, unpacked")]
pub fn method<G: Dispatch>(
    t: &Table,
    g: &G,
    p: &Process,
    id: u16,
    call: &mut NdllCallV2,
    via_private: bool,
    h: Option<Handler<G>>,
) -> u32 {
    if let Some(&(wait, av, tls, slots)) = p.stubs.get() {
        if !tail_record_reachable(g, call, tls) {
            return ret_code::DECLINE;
        }
        let wake = u32::try_from(call.aux[0]).unwrap_or(0);
        if wake != 0 {
            p.tails.call_once(|| {
                cc::set_tails(Tails {
                    wait,
                    av,
                    wake,
                    tls,
                    slots,
                })
            });
        }
    }
    let th = crate::calltls::CallTls::of(call);
    let outer = th.method.replace(id);
    let rc = method_inner(th, t, g, id, call, via_private, h);
    crate::dxgi::run_deferred(th, t, g);
    th.method.set(outer);
    rc
}

/// [method] before the factory crossings its unlocks queued.
fn method_inner<G: Dispatch>(
    th: &crate::calltls::CallTls,
    t: &Table,
    g: &G,
    id: u16,
    call: &mut NdllCallV2,
    via_private: bool,
    h: Option<Handler<G>>,
) -> u32 {
    cc::take_host_answer(th, g, Site::of(id, call, via_private), call);
    crate::budget::landed(th, call.teb32 as u32);
    if let Some(rc) = crate::ctx::methods::call::<G>(g, id, call, via_private) {
        return rc;
    }
    if id == abi::DXGI_DISPLAY {
        let site = Site::of(id, call, via_private);
        let r = if !via_private {
            Ok(hr::E_INVALIDARG)
        } else {
            match u32::try_from(call.esp) {
                Ok(esp) => g
                    .read_u32(esp.wrapping_add(4))
                    .map(|blk| crate::dxgi::refresh_display(g, blk))
                    .map_err(Stop::from),
                Err(_) => Ok(hr::E_INVALIDARG),
            }
        };
        return ended(g, site, call, r, Ret::Hresult);
    }
    if (abi::d9::private::FIRST..=abi::d9::private::LAST).contains(&id) {
        let site = Site::of(id, call, via_private);
        let r = match u32::try_from(call.esp) {
            Ok(esp) => crate::d9dispatch::private(t, g, id, esp),
            Err(_) => Ok(crate::d9dev::D3DERR_INVALIDCALL),
        };
        return ended(g, site, call, r, Ret::Hresult);
    }
    let Some(m) = METHODS.get(usize::from(id)) else {
        call.eax = hr::E_NOTIMPL;
        return ret_code::RETURN;
    };
    call.pop = u32::from(m.pop);
    let site = Site::of(id, call, via_private);
    let Ok(esp) = u32::try_from(call.esp) else {
        call.eax = dispatch::bad_this(m);
        return ret_code::RETURN;
    };
    ended(
        g,
        site,
        call,
        dispatch::call_via(t, g, id, esp, h, via_private),
        m.ret,
    )
}

/// A call's outcome: RETURN with eax, or a Stop as the AV, LOCK, FENCE or HOST tail.
fn ended<G: Guest>(g: &G, site: Site, call: &mut NdllCallV2, r: crate::call::Res, ret: Ret) -> u32 {
    match r {
        Ok(eax) => cc::finish(g, site, call, eax),
        Err(Stop::Av(f)) => cc::tail_av(g, site, call, f),
        Err(Stop::Lock(c)) => cc::tail_lock(g, site, call, c),
        Err(Stop::Fence(v, handle)) => {
            let token = cc::register(g, site.teb32, token_kind::FENCE, v, handle);
            cc::tail_wait(g, site, call, token)
        }
        Err(Stop::Host { hwnd, query }) => cc::tail_host(g, site, call, hwnd, query),
        Err(Stop::Room) => {
            let eax = if ret == Ret::Hresult {
                hr::E_OUTOFMEMORY
            } else {
                0
            };
            cc::finish(g, site, call, eax)
        }
    }
}

/// Rev 2.5: a tail record index past TlsSlots needs the thread's TlsExpansionSlots; a thread that
/// has none yet declines before any state change (its x86 body sets both indices and re-issues).
fn tail_record_reachable<G: Guest>(g: &G, call: &NdllCallV2, tls: [u32; 2]) -> bool {
    if tls.iter().all(|&i| i < 64) {
        return true;
    }
    let Ok(teb) = u32::try_from(call.teb32) else {
        return false;
    };
    g.read_u32(teb.wrapping_add(TEB32_TLS_EXPANSION))
        .is_ok_and(|w| w != 0)
}

/// The F32 and U64 methods (GetResourceMinLOD, ID3D11Fence::GetCompletedValue) always come through
/// the private call, whose x86 body loads st0 or edx:eax from its 8-byte result buffer (args[2]):
/// the method's eax as the low word (an f32's bits), 0 above it; 0 when nothing served it. Written
/// on every answer but DECLINE: a WAKE tail returns through the same x86 frame (880 row 187 M3),
/// and the re-issue after any other tail writes it again.
fn write_result<G: Guest>(g: &G, id: u16, call: &NdllCallV2) {
    let Some(m) = METHODS.get(usize::from(id)) else {
        return;
    };
    let Ok(at) = u32::try_from(call.args[2]) else {
        return;
    };
    if matches!(m.ret, Ret::F32 | Ret::U64) && at != 0 {
        let _ = g.write(at, &u64::from(call.eax).to_le_bytes());
    }
}

/// What every call answers once a slot-1 call never returned (NdllHost::landed): its locks may be
/// held, so nothing is touched.
fn landed(id: u32, call: &mut NdllCallV2) -> u32 {
    let (m, pop) = match id {
        PROBE_ID => {
            call.eax = hr::S_OK;
            call.pop = PROBE_POP;
            return ret_code::RETURN;
        }
        PRIVATE_ID => (call.args[0], PRIVATE_POP),
        id => (u64::from(id), 0),
    };
    let m = usize::try_from(m).ok().and_then(|m| METHODS.get(m));
    call.eax = m.map_or(0, |m| {
        if m.ret == Ret::Hresult {
            hr::DXGI_ERROR_DEVICE_REMOVED
        } else {
            0
        }
    });
    call.pop = if pop != 0 {
        pop
    } else {
        m.map_or(0, |m| u32::from(m.pop))
    };
    ret_code::RETURN
}

/// vmm_ndll_call for guest type G: the probe, the private call or a method export.
#[allow(clippy::too_many_arguments, reason = "the ABI call record, unpacked")]
pub fn entry<G: Dispatch>(
    t: &'static Table,
    g: &G,
    p: &Process,
    exec: Option<&dyn Executor>,
    id: u32,
    call: &mut NdllCallV2,
    bound: &dyn Fn(u32) -> bool,
    switch: bool,
    handler: impl Fn(u16) -> Option<Handler<G>>,
) -> u32 {
    match id {
        PROBE_ID => {
            call.pop = PROBE_POP;
            call.eax = probe(t, g, p, exec, call.args[0] as u32, call.aux, bound, switch);
            ret_code::RETURN
        }
        PRIVATE_ID => {
            let Ok(mid) = u16::try_from(call.args[0]) else {
                call.eax = hr::E_NOTIMPL;
                call.pop = PRIVATE_POP;
                return ret_code::RETURN;
            };
            call.esp = call.args[1] & 0xffff_ffff;
            let rc = method(t, g, p, mid, call, true, handler(mid));
            if rc == ret_code::RETURN {
                call.pop = PRIVATE_POP;
            }
            if rc != ret_code::DECLINE {
                write_result(g, mid, call);
            }
            rc
        }
        id => match u16::try_from(id) {
            Ok(mid) if usize::from(mid) < METHODS.len() => {
                method(t, g, p, mid, call, false, handler(mid))
            }
            _ => ret_code::DECLINE,
        },
    }
}

// ---------------------------------------------------------------- the C exports (engine)

static HOST: OnceLock<Host> = OnceLock::new();
static PROCESS: Process = Process::new();
static EXEC: OnceLock<Box<dyn Executor>> = OnceLock::new();

/// The executor native devices record for (W4 installs the Mac's before the first probe; until
/// then every probe stays I686).
pub fn set_executor(e: Box<dyn Executor>) {
    let _ = EXEC.set(e);
}

fn switch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| abi::switch_on(std::env::var(abi::SWITCH).ok().as_deref()))
}

/// One vmm_ndll_exports row (ABI 1's 40 bytes).
#[repr(C)]
pub struct NdllExport {
    pub module: *const c_char,
    pub name: *const c_char,
    pub id: u32,
    pub aux: [*const c_char; 2],
}

// SAFETY: the rows point at strings that live for the process (static or leaked CStrings).
unsafe impl Sync for NdllExport {}
// SAFETY: as above.
unsafe impl Send for NdllExport {}

/// The rows: every exported method, the probe and the private call.
pub fn exports() -> &'static [NdllExport] {
    static ROWS: OnceLock<Vec<NdllExport>> = OnceLock::new();
    ROWS.get_or_init(|| {
        let name =
            |s: &[u8]| CString::new(s).map_or(std::ptr::null(), |c| c.into_raw().cast_const());
        let module = c"vmmate_d3d.dll".as_ptr();
        let wake = c"vmm_w64_wake".as_ptr();
        let mut rows: Vec<NdllExport> = METHODS
            .iter()
            .filter(|m| m.exported())
            .map(|m| {
                let mut b = [0u8; 160];
                let n = m.export(&mut b).min(b.len());
                NdllExport {
                    module,
                    name: name(&b[..n]),
                    id: u32::from(m.id),
                    aux: [wake, std::ptr::null()],
                }
            })
            .collect();
        rows.push(NdllExport {
            module,
            name: c"vmm_w64_probe".as_ptr(),
            id: PROBE_ID,
            aux: [c"vmm_w64_wait".as_ptr(), c"vmm_w64_av".as_ptr()],
        });
        rows.push(NdllExport {
            module,
            name: c"vmm_w64_call".as_ptr(),
            id: PRIVATE_ID,
            aux: [wake, std::ptr::null()],
        });
        rows
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_ndll_abi() -> u32 {
    abi::NDLL_ABI
}

/// # Safety
/// host is null or points at an NdllHost that lives for the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_ndll_host(host: *const NdllHost) -> u32 {
    if host.is_null() {
        return 1;
    }
    // SAFETY: caller's contract.
    let h = unsafe { *host };
    if (h.size as usize) < std::mem::size_of::<NdllHost>() || h.abi != abi::NDLL_ABI {
        return 1;
    }
    let _ = HOST.set(Host(h));
    mac_executor();
    #[cfg(all(vmmate_pgo_gen, target_os = "macos"))]
    crate::pgodump::start();
    0
}

/// Instrumented builds only: write this provider's PGO profile now (xtajit's ProcessTerm calls it; the
/// symbol is absent from use and off builds, scripts/check-build-flags.py --no-pgo-dumper).
#[cfg(all(vmmate_pgo_gen, target_os = "macos"))]
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ndll_pgo_dump() {
    crate::pgodump::dump();
}

/// Rev 2.9: the Mac's executor library, resolved at provider init (vmm_ndll_host, which xtajit
/// calls from its unix side) and, if winemagic had not loaded it yet, once more at the first probe
/// (dyld's lock is never taken on every probe).
#[cfg(target_os = "macos")]
fn mac_executor() -> Option<&'static dyn Executor> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static MAC: OnceLock<crate::exec::MacLib> = OnceLock::new();
    static TRIES: AtomicU32 = AtomicU32::new(0);
    if MAC.get().is_none()
        && switch()
        && TRIES.fetch_add(1, Ordering::Relaxed) < 2
        && let Some(m) = crate::exec::MacLib::open()
    {
        let _ = MAC.set(m);
    }
    MAC.get().map(|m| m as &dyn Executor)
}

#[cfg(not(target_os = "macos"))]
fn mac_executor() -> Option<&'static dyn Executor> {
    None
}

/// # Safety
/// count is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_ndll_exports(count: *mut u32) -> *const NdllExport {
    let rows = exports();
    // SAFETY: caller's contract.
    unsafe { *count = rows.len() as u32 };
    rows.as_ptr()
}

/// # Safety
/// call points at a valid NdllCallV2 for the length of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_ndll_call(id: u32, call: *mut NdllCallV2) -> u32 {
    let Some(host) = HOST.get() else {
        return ret_code::DECLINE;
    };
    // SAFETY: caller's contract.
    let call = unsafe { &mut *call };
    // SAFETY: an NdllHost routine with no arguments.
    if unsafe { (host.0.landed)() } != 0 {
        return landed(id, call);
    }
    // SAFETY: an NdllHost routine taking a guest address.
    let bound = |a: u32| unsafe { (host.0.bound)(u64::from(a)) } == 1;
    entry(
        &TABLE,
        host,
        &PROCESS,
        EXEC.get().map(|e| &**e).or_else(mac_executor),
        id,
        call,
        &bound,
        switch(),
        dispatch::host_handler,
    )
}

#[cfg(test)]
#[path = "abi_tests.rs"]
mod tests;
