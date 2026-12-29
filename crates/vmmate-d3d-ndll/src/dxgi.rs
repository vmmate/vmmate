//! DXGI (W3b): factories, adapters and outputs, from their 32-bit guest arguments. The behaviour
//! reference is com.rs's Factory_Impl, Adapter_Impl and Output_Impl (one adapter, the VMMate
//! GPU, with one output) and com/retval_guards.rs (a null out pointer of a guarded method is
//! DXGI_ERROR_INVALID_CALL).
//!
//! - **Lock domains.** A factory is a lock domain of its own; its adapters and outputs are objects
//!   of that domain. Lock order: a factory before a device, never the reverse (table.rs).
//! - **Reference counts** (device.rs's model, one level up): an adapter holds one public count on
//!   its factory, an output one on its adapter, as com.rs's Adapter and Output hold an
//!   IDXGIFactory2 and an IDXGIAdapter1. A release reaching 0 destroys the object and gives its
//!   count back, which may destroy the parent in turn ([release_locked]).
//! - **Cross-domain holds.** A swap chain (a device-domain object) holds one public count on its
//!   factory, and a device holds one public count on its adapter, as com.rs's SwapChain holds an
//!   IDXGIFactory2 and Device holds an IDXGIAdapter1, so Release counts stay com.rs's. The count is
//!   taken under the factory lock (creation takes the factory lock before the device lock, or
//!   without a device lock). It is given back under the device lock, where a factory lock must not
//!   be taken: by a lock-free decrement of the target's count word ([give_back]). A decrement to 0
//!   is a Release reaching 0, so it queues the factory-domain handle for this thread
//!   ([defer_release]) and the crossing ([crate::device::release_zero], or the caller of
//!   [crate::device::destroy_device]) runs [run_deferred] once the device lock is released, which
//!   re-checks the count under the factory lock like any other crossing (a GetParent or GetAdapter
//!   may have raised it meanwhile).
//! - **The display.** Natively there is no Win32 monitor API: modes, the vblank clock, the
//!   identity and window sizes come from a [Display] the probe installs ([set_display]; W4 fills
//!   it on the Mac). [Fixed] is the default and the tests' display.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use vmmate_d3d_w64abi::host_query;

use crate::call::{Res, Stop, hr};
use crate::calltls::CallTls;
use crate::device::{lock_of, parts};
use crate::faces::vtable_index;
use crate::gpuident::Ident;
use crate::guest::{Fault, Guest};
use crate::modes::Mode;
use crate::objects::{Adapter, Factory, FactoryState, Obj, Output};
use crate::resource::{probe_out, put_out};
use crate::slab::Slab;
use crate::table::{DomainState, Faces, Guard, Handle, Kind, LockWord, Objs, Table};

/// The adapter's LUID (com.rs: the fallback when no Wine adapter is routed).
pub const LUID_LOW: u32 = 0x766d_6d00;
pub const LUID_HIGH: u32 = 0;
/// DXGI_FORMAT_B8G8R8A8_UNORM.
pub const FORMAT_BGRA8: u32 = 87;

/// What natively replaces the Win32 display APIs com.rs calls (sysmodes, display_clock,
/// MonitorFromPoint, GetClientRect, gpuident's registry and hostcaps' video memory).
pub trait Display: Send + Sync {
    /// The GPU identity (com.rs: crate::gpuident::get()).
    fn ident(&self) -> Ident;
    /// (dedicated, shared) video memory in bytes (com/hostcaps.rs video_memory).
    fn video_memory(&self) -> (u64, u64);
    /// The system's display modes (com/sysmodes.rs all()).
    fn modes(&self) -> Vec<Mode>;
    /// The current mode (sysmodes::current()).
    fn current(&self) -> Mode;
    /// The display's refresh rate in Hz (display_clock().hz()).
    fn hz(&self) -> u32;
    /// Now on the clock vblanks are counted on, in ns.
    fn now_ns(&self) -> u64;
    /// The HMONITOR of the display, as a 32-bit guest value.
    fn monitor(&self) -> u32;
    /// GetClientRect's size of window hwnd, each at least 1. None (rev 2.9, the Mac's display):
    /// only the i686 side can ask Win32, through a HOST query ([crate::swapchain::window_size]).
    fn client_size(&self, hwnd: u32) -> Option<(u32, u32)>;
    /// QueryPerformanceFrequency.
    fn qpc_frequency(&self) -> u64 {
        10_000_000
    }
    /// The vblank count at now and that vblank's time in ns (display_clock count_at, time_of).
    fn vblank(&self, now: u64) -> (u64, u64) {
        let hz = u128::from(self.hz().max(1));
        let count = (u128::from(now) * hz / 1_000_000_000) as u64;
        (count, (u128::from(count) * 1_000_000_000 / hz) as u64)
    }
}

/// ns as a QPC value (com.rs ns_to_qpc).
pub fn ns_to_qpc(d: &dyn Display, ns: u64) -> u64 {
    (u128::from(ns) * u128::from(d.qpc_frequency()) / 1_000_000_000) as u64
}

/// A fixed display: 1920x1080 at 60 Hz, modes::fallback's list, gpuident's fallback identity,
/// a clock standing at 1 s. The default until the probe installs the Mac's (W4).
pub struct Fixed;

impl Display for Fixed {
    fn ident(&self) -> Ident {
        Ident::fallback()
    }
    fn video_memory(&self) -> (u64, u64) {
        (2 << 30, 4 << 30)
    }
    fn modes(&self) -> Vec<Mode> {
        crate::modes::fallback(1920, 1080, 60)
    }
    fn current(&self) -> Mode {
        Mode {
            width: 1920,
            height: 1080,
            bpp: 32,
            hz: 60,
        }
    }
    fn hz(&self) -> u32 {
        60
    }
    fn now_ns(&self) -> u64 {
        1_000_000_000
    }
    fn monitor(&self) -> u32 {
        0x0001_0001
    }
    fn client_size(&self, _hwnd: u32) -> Option<(u32, u32)> {
        Some((1280, 720))
    }
}

#[cfg(not(test))]
static DISPLAY: std::sync::RwLock<Option<Arc<dyn Display>>> = std::sync::RwLock::new(None);

#[cfg(test)]
thread_local! {
    /// Per-thread display in tests so refresh_display tests never race parallel Fixed tests.
    static TEST_DISPLAY: RefCell<Option<Arc<dyn Display>>> = const { RefCell::new(None) };
}

/// Install the process's display (the probe, once, or refresh_display after a mode change).
pub fn set_display(d: Arc<dyn Display>) {
    #[cfg(test)]
    TEST_DISPLAY.with(|t| *t.borrow_mut() = Some(d));
    #[cfg(not(test))]
    {
        *DISPLAY.write().unwrap_or_else(|e| e.into_inner()) = Some(d);
    }
}

#[cfg(test)]
pub(crate) fn reset_display_for_tests() {
    TEST_DISPLAY.with(|t| *t.borrow_mut() = None);
}

/// Rev 2.9: the display the i686 side described in a probe's DisplayBlock. Window sizes
/// are not in it (they change): [Display::client_size] is None, so swap chains ask the i686 side.
#[derive(Clone, Debug)]
pub struct Described {
    pub ident: Ident,
    pub memory: (u64, u64),
    pub modes: Vec<Mode>,
    pub current: Mode,
    pub hz: u32,
    pub monitor: u32,
    pub qpc_frequency: u64,
}

impl Display for Described {
    fn ident(&self) -> Ident {
        self.ident.clone()
    }
    fn video_memory(&self) -> (u64, u64) {
        self.memory
    }
    fn modes(&self) -> Vec<Mode> {
        self.modes.clone()
    }
    fn current(&self) -> Mode {
        self.current
    }
    fn hz(&self) -> u32 {
        self.hz
    }
    fn now_ns(&self) -> u64 {
        qpc_now() * 100
    }
    fn monitor(&self) -> u32 {
        self.monitor
    }
    fn client_size(&self, _hwnd: u32) -> Option<(u32, u32)> {
        None
    }
    fn qpc_frequency(&self) -> u64 {
        self.qpc_frequency
    }
}

/// QueryPerformanceCounter's value now, in 100 ns units, computed as Wine's ntdll computes it on
/// macOS (mach_continuous_time scaled by the timebase, then / 100), so present
/// statistics never land a tick away from the app's own QPC reads.
#[cfg(target_os = "macos")]
fn qpc_now() -> u64 {
    #[repr(C)]
    #[derive(Default)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_continuous_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }
    static TB: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    let &(n, d) = TB.get_or_init(|| {
        let mut t = Timebase::default();
        // SAFETY: writes the struct.
        unsafe { mach_timebase_info(&mut t) };
        (u64::from(t.numer.max(1)), u64::from(t.denom.max(1)))
    });
    // SAFETY: no preconditions.
    let ticks = unsafe { mach_continuous_time() };
    (u128::from(ticks) * u128::from(n) / u128::from(d) / 100) as u64
}

#[cfg(not(target_os = "macos"))]
fn qpc_now() -> u64 {
    let mut t = std::mem::MaybeUninit::<[i64; 2]>::uninit();
    unsafe extern "C" {
        fn clock_gettime(clock: i32, t: *mut [i64; 2]) -> i32;
    }
    // SAFETY: CLOCK_MONOTONIC (1) fills the timespec.
    let [s, ns] = unsafe {
        clock_gettime(1, t.as_mut_ptr());
        t.assume_init()
    };
    (s as u64) * 10_000_000 + (ns as u64) / 100
}

/// Rev 2.9: installs the display a probe's DisplayBlock at block describes (copy_in, whole). A
/// fault, an over-long mode list or a block with no current mode keeps the display as it was and
/// logs once.
pub fn load_display(g: &impl Guest, block: u32) {
    match read_display(g, block) {
        Some(d) => set_display(Arc::new(d)),
        None => {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                eprintln!("vmmate-d3d-ndll: unreadable DisplayBlock: fixed display kept")
            });
        }
    }
}

/// Replace the process's display from the DisplayBlock at block (called after a mode change so
/// output_get_desc reports the new current mode). Returns S_OK on success or E_INVALIDARG when
/// block is null, unreadable or invalid (the previous display is kept).
pub fn refresh_display(g: &impl Guest, block: u32) -> u32 {
    if block == 0 {
        return hr::E_INVALIDARG;
    }
    match read_display(g, block) {
        Some(d) => {
            set_display(Arc::new(d));
            hr::S_OK
        }
        None => hr::E_INVALIDARG,
    }
}

fn read_display(g: &impl Guest, block: u32) -> Option<Described> {
    use vmmate_d3d_w64abi::{DisplayBlock, MAX_MODES};
    let mut b = vec![0u8; std::mem::size_of::<DisplayBlock>()];
    g.read(block, &mut b).ok()?;
    let w = |i: usize| u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    let wide = |i: usize| u64::from(w(i)) | u64::from(w(i + 1)) << 32;
    let mode = |m: &[u8]| {
        let v = |i: usize| u32::from_le_bytes([m[4 * i], m[4 * i + 1], m[4 * i + 2], m[4 * i + 3]]);
        Mode {
            width: v(0),
            height: v(1),
            bpp: v(2),
            hz: v(3),
        }
    };
    let current = mode(&b[40..56]);
    let (modes_at, count) = (w(18), w(19));
    if count > MAX_MODES || current.width == 0 || current.height == 0 {
        return None;
    }
    let mut m = vec![0u8; 16 * count as usize];
    if count != 0 {
        g.read(modes_at, &mut m).ok()?;
    }
    let raw = &b[80..80 + 128];
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    let name = String::from_utf8_lossy(&raw[..end]).into_owned();
    Some(Described {
        ident: Ident {
            vendor: w(0),
            device: w(1),
            subsys: w(2),
            revision: w(3),
            name: if name.is_empty() {
                Ident::fallback().name
            } else {
                name
            },
            driver_version: wide(4),
        },
        memory: (wide(6), wide(8)),
        modes: m.as_chunks::<16>().0.iter().map(|c| mode(c)).collect(),
        current,
        hz: w(14).max(1),
        monitor: w(15),
        qpc_frequency: wide(16).max(1),
    })
}

/// The process's display ([Fixed] until one is installed).
pub fn display() -> Arc<dyn Display> {
    #[cfg(test)]
    let cur = TEST_DISPLAY.with(|t| t.borrow().clone());
    #[cfg(not(test))]
    let cur = DISPLAY.read().unwrap_or_else(|e| e.into_inner()).clone();
    cur.unwrap_or_else(|| Arc::new(Fixed))
}

// ---------------------------------------------------------------- interfaces by IID

/// The IIDs QueryInterface-style methods here answer (windows-rs 0.62.2's values).
const IIDS: &[(u128, &str)] = &[
    (0x0000_0000_0000_0000_c000_0000_0000_0046, "IUnknown"),
    (0xaec22fb8_76f3_4639_9be0_28eb43a67a2e, "IDXGIObject"),
    (
        0x3d3e0379_f9de_4d58_bb6c_18d62992f1a6,
        "IDXGIDeviceSubObject",
    ),
    (0x7b7166ec_21c7_44ae_b21a_c9ae321ae369, "IDXGIFactory"),
    (0x770aae78_f26f_4dba_a829_253c83d1b387, "IDXGIFactory1"),
    (0x50c83a1c_e072_4c48_87b0_3630fa36a6d0, "IDXGIFactory2"),
    (0x25483823_cd46_4c7d_86ca_47aa95b837bd, "IDXGIFactory3"),
    (0x1bc6ea02_ef36_464f_bf0c_21ca39e5168a, "IDXGIFactory4"),
    (0x7632e1f5_ee65_4dca_87fd_84cd75f8838d, "IDXGIFactory5"),
    (0xc1b6694f_ff09_44a9_b03c_77900a0a1d17, "IDXGIFactory6"),
    (0xa4966eed_76db_44da_84c1_ee9a7afb20a8, "IDXGIFactory7"),
    (0x2411e7e1_12ac_4ccf_bd14_9798e8534dc0, "IDXGIAdapter"),
    (0x29038f61_3839_4626_91fd_086879011a05, "IDXGIAdapter1"),
    (0x0aa1ae0a_fa0e_4b84_8644_e05ff8e5acb5, "IDXGIAdapter2"),
    (0x645967a4_1392_4310_a798_8053ce3e93fd, "IDXGIAdapter3"),
    (0x3c8d99d1_4fbf_4181_a82c_af66bf7bd24e, "IDXGIAdapter4"),
    (0xae02eedb_c735_4690_8d52_5a8dc20213aa, "IDXGIOutput"),
    (0x00cddea8_939b_4b83_a340_a685226666cc, "IDXGIOutput1"),
    (0x595e39d1_2724_4663_99b1_da969de28364, "IDXGIOutput2"),
    (0x8a6bb301_7e7e_41f4_a8e0_5b32f7f99b18, "IDXGIOutput3"),
    (0xdc7dca35_2196_414d_9f53_617884032a60, "IDXGIOutput4"),
    (0x80a07424_ab52_42eb_833c_0c42fd282d98, "IDXGIOutput5"),
    (0x068346e8_aaec_4b84_add7_137f513f77a1, "IDXGIOutput6"),
    (0x310d36a0_d2e7_4c0a_aa04_6a9d23b8886a, "IDXGISwapChain"),
    (0x790a45f7_0d42_4876_983a_0a55cfe6f4aa, "IDXGISwapChain1"),
    (0xa8be2ac4_199f_4946_b331_79599fb98de7, "IDXGISwapChain2"),
    (0x94d99bdb_f1f8_4ab0_b236_7da0170edab1, "IDXGISwapChain3"),
    (0x3d585d5a_bd4a_489e_b1f4_3dbcb6452ffb, "IDXGISwapChain4"),
    (0x035f3ab4_482e_4e50_b41f_8a7f8bd8960b, "IDXGIResource"),
    (0x30961379_4609_4a41_998e_54fe567ee0c1, "IDXGIResource1"),
    (0xcafcb56c_6ac3_4889_bf47_9e23bbd260ec, "IDXGISurface"),
    (0x4ae63092_6327_4c1b_80ae_bfe12ea32b86, "IDXGISurface1"),
    (0x54ec77fa_1377_44e6_8c32_88fd5f44c84c, "IDXGIDevice"),
    (0x1841e5c8_16b0_489b_bcc8_44cfb0d5deae, "ID3D11DeviceChild"),
    (0xdc8e63f3_d12b_4952_b47b_5e45026a862d, "ID3D11Resource"),
    (0x6f15aaf2_d208_4e89_9ab4_489535d34f9c, "ID3D11Texture2D"),
    (0x51218251_1e33_4617_9ccb_4d3a4367e7bb, "ID3D11Texture2D1"),
    (0x9b7e4c0f_342c_4106_a19f_4f2704f689f0, "ID3D10Device"),
    (0x9b7e4c8f_342c_4106_a19f_4f2704f689f0, "ID3D10Device1"),
];

/// A GUID as it lies in memory (Data1-3 little-endian, Data4 in order).
pub fn guid_bytes(u: u128) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..4].copy_from_slice(&((u >> 96) as u32).to_le_bytes());
    b[4..6].copy_from_slice(&((u >> 80) as u16).to_le_bytes());
    b[6..8].copy_from_slice(&((u >> 64) as u16).to_le_bytes());
    b[8..].copy_from_slice(&(u as u64).to_be_bytes());
    b
}

/// The interface name of an IID, None for one this module does not know.
pub fn iface_of(iid: &[u8; 16]) -> Option<&'static str> {
    IIDS.iter()
        .find(|(u, _)| guid_bytes(*u) == *iid)
        .map(|(_, n)| *n)
}

/// The IID at riid (guest), None for a null riid.
pub fn read_iid(g: &impl Guest, riid: u32) -> Result<Option<[u8; 16]>, Fault> {
    if riid == 0 {
        return Ok(None);
    }
    let mut b = [0u8; 16];
    g.read(riid, &mut b)?;
    Ok(Some(b))
}

/// The VTABLES index an IID names on kind: Some(None) for IUnknown (face 0), None when kind does
/// not answer it.
fn vtable_of(kind: Kind, iid: &[u8; 16]) -> Option<Option<u16>> {
    let name = iface_of(iid)?;
    if name == "IUnknown" {
        return Some(None);
    }
    let v = vtable_index(name)?;
    crate::faces::face_for(kind, v).map(|_| Some(v))
}

/// The face of h that answers iid (IUnknown: face 0), None when h does not answer it.
pub fn face_for_iid(objs: &Objs<'_>, h: Handle, iid: &[u8; 16]) -> Option<u32> {
    let (kind, b) = objs.body(h)?;
    match vtable_of(kind, iid)? {
        None => Some(b.faces.first),
        Some(v) => objs.face(h, v),
    }
}

/// QueryInterface of a locked object (com.rs's parent()): E_POINTER for a null riid or out
/// pointer, E_NOINTERFACE (out 0) for an interface h does not answer; else the face with a native
/// AddRef ([expose] in a factory domain, device::expose in a device domain). out was probed.
pub fn query_locked(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    h: Handle,
    iid: Option<[u8; 16]>,
    out: u32,
) -> u32 {
    let (Some(iid), true) = (iid, out != 0) else {
        return hr::E_POINTER;
    };
    let factory = matches!(guard.state(), DomainState::Factory(_));
    let mut objs = guard.objs();
    let Some(face) = face_for_iid(&objs, h, &iid) else {
        return hr::E_NOINTERFACE;
    };
    if factory {
        expose(&mut objs, h);
    } else {
        let dev = objs.domain_handle();
        crate::device::expose(&mut objs, h, dev);
    }
    put_out(g, out, face);
    hr::S_OK
}

/// [query_locked] of the object h names (its own lock taken here). Validate first: the IID is
/// read and out probed before the lock.
pub fn query(t: &Table, g: &impl Guest, h: Handle, riid: u32, out: u32) -> Res {
    let iid = read_iid(g, riid)?;
    if iid.is_some() {
        probe_out(g, out)?;
    }
    let Some(mut guard) = lock_of(t, h)? else {
        return Ok(hr::E_INVALIDARG);
    };
    Ok(query_locked(g, &mut guard, h, iid, out))
}

// ---------------------------------------------------------------- the factory domain

/// The factory state and objects of a locked factory domain.
fn fparts<'g>(guard: &'g mut Guard<'_>) -> Option<(&'g mut FactoryState, Objs<'g>)> {
    match guard.split() {
        (DomainState::Factory(f), o) => Some((f, o)),
        _ => None,
    }
}

/// The lock of the domain h is in, with h live and of kind; Err: the HRESULT (E_INVALIDARG).
pub fn locked<'t>(t: &'t Table, h: Handle, kind: Kind) -> Res<Result<Guard<'t>, u32>> {
    let Some(mut guard) = lock_of(t, h)? else {
        return Ok(Err(hr::E_INVALIDARG));
    };
    if guard.objs().kind(h) != Some(kind) {
        return Ok(Err(hr::E_INVALIDARG));
    }
    Ok(Ok(guard))
}

/// The object h's count is held on (an adapter's factory, an output's adapter).
fn parent_of(objs: &Objs<'_>, h: Handle) -> Option<Handle> {
    match objs.body(h) {
        Some((Kind::Adapter, _)) => Some(objs.domain_handle()),
        Some((_, b)) => match &b.obj {
            Obj::Output(o) => Some(o.adapter),
            _ => None,
        },
        None => None,
    }
}

/// A native AddRef in a factory domain: from 0 it takes back the count on its parent, unless the
/// crossing that gives it up has not run yet (dom_ref is still set then).
pub fn expose(objs: &mut Objs<'_>, h: Handle) -> u32 {
    let n = objs.add_ref(h).unwrap_or(0);
    if n == 1
        && let Some(p) = parent_of(objs, h)
        && objs
            .body_mut(h)
            .is_some_and(|(_, b)| !std::mem::replace(&mut b.dom_ref, true))
    {
        objs.add_ref(p);
    }
    n
}

/// A new object of the locked factory domain: faces, public count 1, one count on parent.
fn add_obj(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    kind: Kind,
    obj: Obj,
    parent: Handle,
) -> Result<(Handle, Faces), u32> {
    let Some((st, mut objs)) = fparts(guard) else {
        return Err(hr::E_INVALIDARG);
    };
    let Some(slab) = st.slab.clone() else {
        return Err(hr::E_OUTOFMEMORY);
    };
    let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
    let faces = s.reserve(g, kind).ok_or(hr::E_OUTOFMEMORY)?;
    let Some(h) = objs.alloc(kind, obj, faces) else {
        s.release(g, &faces);
        return Err(hr::E_OUTOFMEMORY);
    };
    if s.write(g, &faces, kind, h, 1).is_err() {
        objs.free(h);
        s.release(g, &faces);
        return Err(hr::E_OUTOFMEMORY);
    }
    objs.add_ref(parent);
    Ok((h, faces))
}

/// What a new factory hands back.
#[derive(Clone, Copy, Debug)]
pub struct Created {
    pub factory: Handle,
    /// Its face (IDXGIFactory7's, which answers every IDXGIFactory*).
    pub face: u32,
}

/// CreateDXGIFactory / CreateDXGIFactory1 / CreateDXGIFactory2(flags): a factory domain with its
/// lock word and faces in slab. The probe answers riid with its face (every IDXGIFactory*
/// interface is face 0). Errors are HRESULTs; nothing is left behind on one.
pub fn factory_create(
    t: &Table,
    g: &impl Guest,
    slab: &Arc<Mutex<Slab>>,
    flags: u32,
) -> Result<Created, u32> {
    let (faces, word) = {
        let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
        let faces = s.reserve(g, Kind::Factory).ok_or(hr::E_OUTOFMEMORY)?;
        let Some((_, host)) = s.lock_word(g) else {
            s.release(g, &faces);
            return Err(hr::E_OUTOFMEMORY);
        };
        (faces, host)
    };
    // SAFETY: the slab handed out this cell as a lock word, for the life of the process.
    let word = unsafe { LockWord::at(word) }.ok_or(hr::E_OUTOFMEMORY)?;
    let st = FactoryState {
        adapters: Vec::new(),
        slab: Some(slab.clone()),
    };
    let Some((h, mut guard)) = t.create_domain(
        word,
        Kind::Factory,
        DomainState::Factory(Box::new(st)),
        Obj::Factory(Factory {
            flags,
            ..Default::default()
        }),
        faces,
    ) else {
        slab.lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(g, &faces);
        return Err(hr::E_OUTOFMEMORY);
    };
    if slab
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .write(g, &faces, Kind::Factory, h, 1)
        .is_err()
    {
        destroy_factory(g, &mut guard);
        return Err(hr::E_OUTOFMEMORY);
    }
    Ok(Created {
        factory: h,
        face: faces.first,
    })
}

/// Destroy the factory and everything left in its domain; the domain is dead afterwards.
pub fn destroy_factory(g: &impl Guest, guard: &mut Guard<'_>) {
    let Some((st, mut objs)) = fparts(guard) else {
        return;
    };
    let Some(slab) = st.slab.clone() else {
        drop(guard.kill());
        return;
    };
    let mut s = slab.lock().unwrap_or_else(|e| e.into_inner());
    let me = objs.domain_handle();
    for (h, kind) in objs.handles() {
        if kind == Kind::Adapter {
            crate::budget::drop_owner(h.0);
        }
        if h != me
            && let Some(b) = objs.free(h)
        {
            s.release(g, &b.faces);
        }
    }
    if let Some(b) = objs.free(me) {
        s.release(g, &b.faces);
    }
    drop(s);
    drop(guard.kill());
}

/// device::release_locked for a factory domain: h's public count reached 0 (re-checked here).
/// An adapter or output is destroyed and gives its count back to its parent, in turn; the
/// factory at 0 is destroyed with what it still holds.
pub fn release_locked(g: &impl Guest, guard: &mut Guard<'_>, h: Handle) -> u32 {
    let mut cur = h;
    loop {
        let Some((st, mut objs)) = fparts(guard) else {
            return 0;
        };
        let (kind, holds, dom_ref) = match objs.body(cur) {
            Some((k, b)) => (k, b.holds, b.dom_ref),
            None => return 0,
        };
        let public = objs.public(cur).unwrap_or(0);
        if public != 0 || holds != 0 {
            return if cur == h { public } else { 0 };
        }
        if kind == Kind::Factory {
            destroy_factory(g, guard);
            return 0;
        }
        let parent = parent_of(&objs, cur);
        if kind == Kind::Adapter {
            crate::budget::drop_owner(cur.0);
            st.adapters.retain(|&x| x != cur);
        }
        if let Some(b) = objs.free(cur)
            && let Some(slab) = st.slab.as_ref()
        {
            slab.lock()
                .unwrap_or_else(|e| e.into_inner())
                .release(g, &b.faces);
        }
        let Some(p) = parent.filter(|_| dom_ref) else {
            return 0;
        };
        if objs.release(p) != Some(0) {
            return 0;
        }
        cur = p;
    }
}

thread_local! {
    /// Factory-domain objects (factories and adapters) whose public count a device-domain object
    /// took to 0 under a device lock.
    static DEFERRED: RefCell<Vec<Handle>> = const { RefCell::new(Vec::new()) };
}

/// Factory-domain crossings an off-thread replay queued (the worker has no guest to run
/// them), run by the next guest call's [run_deferred].
static WORKER_DEFERRED: std::sync::Mutex<Vec<Handle>> = std::sync::Mutex::new(Vec::new());
static WORKER_DEFERRED_ANY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Queue factory-domain handle h's crossing: its count reached 0 where its lock must not be taken.
pub fn defer_release(h: Handle) {
    if crate::ctx::cs::on_worker() {
        WORKER_DEFERRED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(h);
        WORKER_DEFERRED_ANY.store(true, std::sync::atomic::Ordering::Release);
        return;
    }
    DEFERRED.with(|d| d.borrow_mut().push(h));
    CallTls::here().deferred.set(true);
}

/// Give back a cross-domain public count on factory-domain object h (a swap chain's count on its
/// factory, or a device's count on its adapter) without taking its factory lock: a lock-free
/// decrement of its count word; at 0 h's crossing is queued for after the device lock
/// ([run_deferred]).
pub fn give_back(h: Handle, count: u64) {
    if count == 0 {
        return;
    }
    // SAFETY: h's count word (a 4-byte aligned slab word) stays committed while h lives, and h
    // lives while this count is in the word.
    let w = unsafe { &*(count as usize as *const AtomicU32) };
    let mut cur = w.load(Ordering::Acquire);
    loop {
        if cur == 0 {
            return;
        }
        match w.compare_exchange(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(c) => cur = c,
        }
    }
    if cur == 1 {
        defer_release(h);
    }
}

/// Take one public count on native adapter a under its factory lock (called with no device lock
/// held). Returns (a, host address of its count word), or None if a is stale or not an adapter.
pub fn hold_adapter(t: &Table, a: Handle) -> Option<(Handle, u64)> {
    let p = t.peek(a)?;
    if p.kind != Kind::Adapter {
        return None;
    }
    let mut guard = t.lock(p.domain);
    let mut objs = guard.objs();
    let (Kind::Adapter, b) = objs.body(a)? else {
        return None;
    };
    let count = b.faces.count;
    expose(&mut objs, a);
    Some((a, count))
}

/// Run this thread's queued factory-domain crossings, with no device lock held. A factory lock is
/// held only for short, bounded work (its holders never wait), so it is taken with Table::lock.
pub fn run_deferred(th: &CallTls, t: &Table, g: &impl Guest) {
    // Crossings a worker replay deferred are taken over by the first guest call to look
    let worker = WORKER_DEFERRED_ANY.load(std::sync::atomic::Ordering::Relaxed)
        && WORKER_DEFERRED_ANY.swap(false, std::sync::atomic::Ordering::Acquire);
    if worker {
        let moved = std::mem::take(&mut *WORKER_DEFERRED.lock().unwrap_or_else(|e| e.into_inner()));
        DEFERRED.with(|d| d.borrow_mut().extend(moved));
    }
    if !th.deferred.replace(false) && !worker {
        return;
    }
    while let Some(h) = DEFERRED.with(|d| d.borrow_mut().pop()) {
        if let Some(p) = t.peek(h) {
            let mut guard = t.lock(p.domain);
            release_locked(g, &mut guard, h);
        }
    }
}

/// A new adapter of the locked factory (index 0: the one GPU).
fn new_adapter(g: &impl Guest, guard: &mut Guard<'_>) -> Result<(Handle, Faces), u32> {
    let f = guard.handle();
    let (h, faces) = add_obj(
        g,
        guard,
        Kind::Adapter,
        Obj::Adapter(Adapter {
            index: 0,
            output: Handle(0),
        }),
        f,
    )?;
    if let Some((st, objs)) = fparts(guard) {
        st.adapters.retain(|&a| objs.kind(a) == Some(Kind::Adapter));
        st.adapters.push(h);
    }
    Ok((h, faces))
}

/// A live adapter of index 0 of the locked factory, if any (GetContainingOutput).
pub fn live_adapter(guard: &mut Guard<'_>) -> Option<Handle> {
    let (st, objs) = fparts(guard)?;
    st.adapters
        .iter()
        .copied()
        .find(|&a| matches!(objs.get(a, Kind::Adapter), Some(Obj::Adapter(x)) if x.index == 0))
}

/// A new adapter of the locked factory with a hand-out count (public 1): (handle, face 0).
pub fn adapter_new(g: &impl Guest, guard: &mut Guard<'_>) -> Result<(Handle, u32), u32> {
    new_adapter(g, guard).map(|(h, f)| (h, f.first))
}

// ---------------------------------------------------------------- IDXGIFactory..7

/// IDXGIFactory::EnumAdapters / IDXGIFactory1::EnumAdapters1(i, out).
pub fn enum_adapters(t: &Table, g: &impl Guest, f: Handle, i: u32, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    probe_out(g, out)?;
    let mut guard = match locked(t, f, Kind::Factory)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    if i > 0 {
        return Ok(hr::DXGI_ERROR_NOT_FOUND);
    }
    match new_adapter(g, &mut guard) {
        Ok((_, faces)) => {
            put_out(g, out, faces.first);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

/// A new adapter answered as iid (com.rs: parent(&enum_adapters1(0), riid, pp)); out probed.
fn adapter_as(g: &impl Guest, guard: &mut Guard<'_>, iid: Option<[u8; 16]>, out: u32) -> u32 {
    let (Some(iid), true) = (iid, out != 0) else {
        return hr::E_POINTER;
    };
    let Some(vt) = vtable_of(Kind::Adapter, &iid) else {
        return hr::E_NOINTERFACE;
    };
    match new_adapter(g, guard) {
        Ok((h, faces)) => {
            let face = vt
                .and_then(|v| guard.objs().face(h, v))
                .unwrap_or(faces.first);
            put_out(g, out, face);
            hr::S_OK
        }
        Err(e) => e,
    }
}

/// IDXGIFactory4::EnumAdapterByLuid(luid (by value: low, high), riid, out).
pub fn enum_adapter_by_luid(
    t: &Table,
    g: &impl Guest,
    f: Handle,
    low: u32,
    high: u32,
    riid: u32,
    out: u32,
) -> Res {
    let iid = read_iid(g, riid)?;
    probe_out(g, out)?;
    let mut guard = match locked(t, f, Kind::Factory)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    if (low, high) != (LUID_LOW, LUID_HIGH) {
        return Ok(hr::E_INVALIDARG);
    }
    Ok(adapter_as(g, &mut guard, iid, out))
}

/// IDXGIFactory4::EnumWarpAdapter(riid, out): no software adapter, the GPU serves it.
pub fn enum_warp_adapter(t: &Table, g: &impl Guest, f: Handle, riid: u32, out: u32) -> Res {
    let iid = read_iid(g, riid)?;
    probe_out(g, out)?;
    let mut guard = match locked(t, f, Kind::Factory)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    Ok(adapter_as(g, &mut guard, iid, out))
}

/// IDXGIFactory6::EnumAdapterByGpuPreference(i, preference, riid, out).
pub fn enum_adapter_by_gpu_preference(
    t: &Table,
    g: &impl Guest,
    f: Handle,
    i: u32,
    _preference: u32,
    riid: u32,
    out: u32,
) -> Res {
    let iid = read_iid(g, riid)?;
    probe_out(g, out)?;
    let mut guard = match locked(t, f, Kind::Factory)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    if i > 0 {
        return Ok(hr::DXGI_ERROR_NOT_FOUND);
    }
    Ok(adapter_as(g, &mut guard, iid, out))
}

/// IDXGIObject::GetParent of a factory: none (out 0, E_NOINTERFACE).
pub fn factory_get_parent(t: &Table, g: &impl Guest, f: Handle, _riid: u32, out: u32) -> Res {
    probe_out(g, out)?;
    match locked(t, f, Kind::Factory)? {
        Ok(_) => Ok(hr::E_NOINTERFACE),
        Err(e) => Ok(e),
    }
}

/// IDXGIFactory::MakeWindowAssociation(hwnd, flags): accepted and ignored, as com.rs.
pub fn make_window_association(t: &Table, f: Handle, _hwnd: u32, _flags: u32) -> Res {
    Ok(match locked(t, f, Kind::Factory)? {
        Ok(_) => hr::S_OK,
        Err(e) => e,
    })
}

/// IDXGIFactory::GetWindowAssociation(out): always no window (com.rs).
pub fn get_window_association(t: &Table, g: &impl Guest, f: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    probe_out(g, out)?;
    Ok(match locked(t, f, Kind::Factory)? {
        Ok(_) => hr::S_OK,
        Err(e) => e,
    })
}

/// IDXGIFactory1::IsCurrent: TRUE (eax).
pub fn is_current() -> u32 {
    1
}

/// IDXGIFactory2::IsWindowedStereoEnabled: FALSE (com.rs's generated default).
pub fn is_windowed_stereo_enabled() -> u32 {
    0
}

/// IDXGIFactory3::GetCreationFlags: 0, as com.rs reports whatever CreateDXGIFactory2 got.
pub fn get_creation_flags() -> u32 {
    0
}

/// DXGI_FEATURE_PRESENT_ALLOW_TEARING.
pub const FEATURE_ALLOW_TEARING: u32 = 0;

/// IDXGIFactory5::CheckFeatureSupport(feature, data, size): tearing is allowed.
pub fn check_feature_support(
    t: &Table,
    g: &impl Guest,
    f: Handle,
    feature: u32,
    data: u32,
    size: u32,
) -> Res {
    if feature != FEATURE_ALLOW_TEARING || data == 0 || size != 4 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    probe_out(g, data)?;
    if let Err(e) = locked(t, f, Kind::Factory)? {
        return Ok(e);
    }
    put_out(g, data, 1);
    Ok(hr::S_OK)
}

/// A Register* call that hands out cookie 1 (IDXGIFactory7::RegisterAdaptersChangedEvent,
/// IDXGIAdapter3's budget and IDXGIAdapter4's teardown events: nothing is ever signalled).
pub fn register_cookie(t: &Table, g: &impl Guest, h: Handle, kind: Kind, cookie: u32) -> Res {
    if cookie == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    probe_out(g, cookie)?;
    if let Err(e) = locked(t, h, kind)? {
        return Ok(e);
    }
    put_out(g, cookie, 1);
    Ok(hr::S_OK)
}

/// IDXGIAdapter3::RegisterVideoMemoryBudgetChangeNotificationEvent(event, cookie): a duplicate of
/// the event (the i686 side's, HOST query DUP_EVENT; nothing is committed before it) is set when the
/// budget moves ([crate::budget], G24). An answered duplicate that is not registered (the re-issue
/// stopped on a contended lock, a fault or a released adapter) is owed its CloseHandle.
/// VMMATE_DXGI_BUDGET_LIVE=0: [register_cookie].
pub fn register_budget_event(t: &Table, g: &impl Guest, a: Handle, event: u32, cookie: u32) -> Res {
    if !crate::budget::on() {
        return register_cookie(t, g, a, Kind::Adapter, cookie);
    }
    let answered = crate::ctx::call::host_answer(host_query::DUP_EVENT).filter(|&d| d != 0);
    let mut kept = false;
    let r = register_dup(t, g, a, event, cookie, &mut kept);
    if let Some(d) = answered
        && !kept
    {
        crate::budget::close_later(d);
    }
    r
}

/// [register_budget_event]'s body; kept: the answered duplicate went to the registry.
fn register_dup(
    t: &Table,
    g: &impl Guest,
    a: Handle,
    event: u32,
    cookie: u32,
    kept: &mut bool,
) -> Res {
    if cookie == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    if event == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    probe_out(g, cookie)?;
    if let Err(e) = locked(t, a, Kind::Adapter)? {
        return Ok(e);
    }
    let dup = match crate::ctx::call::host_answer(host_query::DUP_EVENT) {
        None => {
            return Err(Stop::Host {
                hwnd: event,
                query: host_query::DUP_EVENT,
            });
        }
        Some(0) => return Ok(hr::E_INVALIDARG),
        Some(d) => d,
    };
    // registered, or (registry full) owed its CloseHandle by register itself
    *kept = true;
    let Some(c) = crate::budget::register(a.0, dup) else {
        return Ok(hr::E_OUTOFMEMORY);
    };
    put_out(g, cookie, c);
    Ok(hr::S_OK)
}

/// IDXGIAdapter3::UnregisterVideoMemoryBudgetChangeNotification(cookie) (void).
pub fn unregister_budget_event(t: &Table, a: Handle, cookie: u32) -> Res {
    Ok(match locked(t, a, Kind::Adapter)? {
        Ok(_) => {
            if crate::budget::on() {
                crate::budget::unregister(cookie);
            }
            hr::S_OK
        }
        Err(e) => e,
    })
}

/// IDXGIFactory7::UnregisterAdaptersChangedEvent(cookie), and the adapters' Unregister*
/// (void methods, eax 0): nothing to undo.
pub fn unregister(t: &Table, h: Handle, kind: Kind) -> Res {
    Ok(match locked(t, h, kind)? {
        Ok(_) => hr::S_OK,
        Err(e) => e,
    })
}

/// The methods com.rs leaves to its generated E_NOTIMPL (IDXGIFactory2's
/// RegisterStereoStatusWindow / Event, RegisterOcclusionStatusWindow / Event,
/// GetSharedResourceAdapterLuid, CreateSwapChainForCoreWindow, IDXGIFactory::CreateSoftwareAdapter,
/// IDXGIOutput1::DuplicateOutput, IDXGIOutput5::DuplicateOutput1): DXGI_ERROR_INVALID_CALL for a
/// null out (the retval guard), else E_NOTIMPL.
pub fn not_implemented(out: u32) -> u32 {
    if out == 0 {
        hr::DXGI_ERROR_INVALID_CALL
    } else {
        hr::E_NOTIMPL
    }
}

// ---------------------------------------------------------------- IDXGIAdapter..4

/// A SIZE_T field of a 32-bit process: at most isize::MAX rounded down to MiB (com.rs size_t).
fn size_t(v: u64) -> u32 {
    v.min(0x7ff0_0000) as u32
}

/// DXGI_ADAPTER_DESC (version 0, 292 bytes), DESC1 (1, 296), DESC2 and DESC3 (2 and 3, 304).
pub fn adapter_desc(d: &dyn Display, version: u32) -> Vec<u8> {
    let id = d.ident();
    let (dedicated, shared) = d.video_memory();
    let mut name = [0u16; 128];
    crate::gpuident::copy_wide(&mut name, &id.name);
    let mut b: Vec<u8> = name.iter().flat_map(|c| c.to_le_bytes()).collect();
    let mut words = vec![
        id.vendor,
        id.device,
        id.subsys,
        id.revision,
        size_t(dedicated),
        0,
        size_t(shared),
        LUID_LOW,
        LUID_HIGH,
    ];
    if version >= 1 {
        // Flags (DESC3: no monitored fences; shared fences stay i686-only)
        words.push(0);
    }
    if version >= 2 {
        // DXGI_GRAPHICS_ / DXGI_COMPUTE_PREEMPTION_DMA_BUFFER_BOUNDARY
        words.extend([0, 0]);
    }
    b.extend(words.iter().flat_map(|w| w.to_le_bytes()));
    b
}

/// IDXGIAdapter::GetDesc / IDXGIAdapter1::GetDesc1 / IDXGIAdapter2::GetDesc2 /
/// IDXGIAdapter4::GetDesc3(out). Versions 1-3 are guarded (null: DXGI_ERROR_INVALID_CALL); a null
/// GetDesc faults as com.rs's write does.
pub fn adapter_get_desc(t: &Table, g: &impl Guest, a: Handle, version: u32, out: u32) -> Res {
    if out == 0 && version > 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    if let Err(e) = locked(t, a, Kind::Adapter)? {
        return Ok(e);
    }
    g.write(out, &adapter_desc(&*display(), version))?;
    Ok(hr::S_OK)
}

/// IDXGIObject::GetParent of an adapter (its factory) or an output (its adapter).
pub fn get_parent(t: &Table, g: &impl Guest, h: Handle, riid: u32, out: u32) -> Res {
    let iid = read_iid(g, riid)?;
    if iid.is_some() {
        probe_out(g, out)?;
    }
    let Some(mut guard) = lock_of(t, h)? else {
        return Ok(hr::E_INVALIDARG);
    };
    let Some(p) = parent_of(&guard.objs(), h) else {
        return Ok(hr::E_INVALIDARG);
    };
    Ok(query_locked(g, &mut guard, p, iid, out))
}

/// IDXGIAdapter::EnumOutputs(i, out): one output, the same object while it lives.
pub fn enum_outputs(t: &Table, g: &impl Guest, a: Handle, i: u32, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    probe_out(g, out)?;
    let mut guard = match locked(t, a, Kind::Adapter)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    if i > 0 {
        return Ok(hr::DXGI_ERROR_NOT_FOUND);
    }
    match output_of(g, &mut guard, a) {
        Ok(face) => {
            put_out(g, out, face);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

/// Adapter a's output with a native AddRef (the cached one, or a new one): its face.
pub fn output_of(g: &impl Guest, guard: &mut Guard<'_>, a: Handle) -> Result<u32, u32> {
    {
        let mut objs = guard.objs();
        let cached = match objs.get(a, Kind::Adapter) {
            Some(Obj::Adapter(x)) => x.output,
            _ => return Err(hr::E_INVALIDARG),
        };
        if objs.kind(cached) == Some(Kind::Output) {
            expose(&mut objs, cached);
            return objs
                .body(cached)
                .map(|(_, b)| b.faces.first)
                .ok_or(hr::E_INVALIDARG);
        }
    }
    let (o, faces) = add_obj(
        g,
        guard,
        Kind::Output,
        Obj::Output(Output {
            adapter: a,
            index: 0,
        }),
        a,
    )?;
    if let Some(Obj::Adapter(x)) = guard.objs().get_mut(a, Kind::Adapter) {
        x.output = o;
    }
    Ok(faces.first)
}

/// IDXGIAdapter::CheckInterfaceSupport(iid, out umd version): D3D10 devices (and DXGI's own)
/// report the driver version; D3D11 gets DXGI_ERROR_UNSUPPORTED, as on Windows.
pub fn check_interface_support(t: &Table, g: &impl Guest, a: Handle, riid: u32, out: u32) -> Res {
    let Some(iid) = read_iid(g, riid)? else {
        return Ok(hr::E_INVALIDARG);
    };
    if let Err(e) = locked(t, a, Kind::Adapter)? {
        return Ok(e);
    }
    if !matches!(
        iface_of(&iid),
        Some("IDXGIDevice" | "ID3D10Device" | "ID3D10Device1")
    ) {
        return Ok(hr::DXGI_ERROR_UNSUPPORTED);
    }
    g.write(out, &display().ident().driver_version.to_le_bytes())?;
    Ok(hr::S_OK)
}

/// DXGI_MEMORY_SEGMENT_GROUP_LOCAL / NON_LOCAL.
pub const SEGMENT_LOCAL: u32 = 0;
pub const SEGMENT_NON_LOCAL: u32 = 1;

/// IDXGIAdapter3::QueryVideoMemoryInfo(node, group, info): com.rs's answer (G24). Under
/// VMMATE_D3D12_CAPS=next the local budget shrinks under memory pressure (caps::budget) and the
/// usage is what the executor's GPU has allocated ([crate::budget]); otherwise, for the non-local
/// segment and with VMMATE_DXGI_BUDGET_LIVE=0, the segment's size with no usage. The fields are
/// UINT64, so the size is the display's whole one, not the SIZE_T desc's 2 GiB cap: a 32-bit
/// engine sizes its streaming pool from this budget (MG3).
pub fn query_video_memory_info(
    t: &Table,
    g: &impl Guest,
    a: Handle,
    node: u32,
    group: u32,
    info: u32,
) -> Res {
    if info == 0 || node != 0 {
        return Ok(hr::E_INVALIDARG);
    }
    if let Err(e) = locked(t, a, Kind::Adapter)? {
        return Ok(e);
    }
    let (dedicated, shared) = display().video_memory();
    let size = match group {
        SEGMENT_LOCAL => dedicated,
        SEGMENT_NON_LOCAL => shared,
        _ => return Ok(hr::E_INVALIDARG),
    };
    let live = (crate::budget::on() && crate::budget::host_memory() && group == SEGMENT_LOCAL)
        .then(crate::budget::live);
    let b: Vec<u8> = crate::budget::memory_info(size, live)
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    g.write(info, &b)?;
    Ok(hr::S_OK)
}

/// IDXGIAdapter3::SetVideoMemoryReservation(node, group, bytes): accepted for node 0.
pub fn set_video_memory_reservation(t: &Table, a: Handle, node: u32) -> Res {
    if node != 0 {
        return Ok(hr::E_INVALIDARG);
    }
    Ok(match locked(t, a, Kind::Adapter)? {
        Ok(_) => hr::S_OK,
        Err(e) => e,
    })
}

// ---------------------------------------------------------------- IDXGIOutput..6

/// DXGI_MODE_SCANLINE_ORDER_PROGRESSIVE.
const SCANLINE_PROGRESSIVE: u32 = 1;
/// DXGI_MODE_ROTATION_IDENTITY.
const ROTATION_IDENTITY: u32 = 1;

/// DXGI_OUTPUT_DESC (92 bytes), or DXGI_OUTPUT_DESC1 (144 bytes, SDR sRGB: no HDR natively).
pub fn output_desc(d: &dyn Display, v1: bool) -> Vec<u8> {
    let mut name = [0u16; 32];
    crate::gpuident::copy_wide(&mut name, "\\\\.\\DISPLAY1");
    let mut b: Vec<u8> = name.iter().flat_map(|c| c.to_le_bytes()).collect();
    let cur = d.current();
    let mut words = vec![
        0,
        0,
        cur.width,
        cur.height,
        1,
        ROTATION_IDENTITY,
        d.monitor(),
    ];
    if v1 {
        // BitsPerColor, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, primaries, white point,
        // luminances (com.rs's SDR answer)
        words.extend([8, 0]);
        words.extend(
            [
                0.64f32, 0.33, 0.30, 0.60, 0.15, 0.06, 0.3127, 0.3290, 0.5, 270.0, 270.0,
            ]
            .map(f32::to_bits),
        );
    }
    b.extend(words.iter().flat_map(|w| w.to_le_bytes()));
    b
}

/// IDXGIOutput::GetDesc / IDXGIOutput6::GetDesc1(out).
pub fn output_get_desc(t: &Table, g: &impl Guest, o: Handle, v1: bool, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    if let Err(e) = locked(t, o, Kind::Output)? {
        return Ok(e);
    }
    g.write(out, &output_desc(&*display(), v1))?;
    Ok(hr::S_OK)
}

/// The modes of format as DXGI_MODE_DESC words (com.rs Output::modes): the display's modes of the
/// format's depth (its 32 bpp ones when it has none), progressive, unspecified scaling. Format 0
/// lists none.
pub fn modes(d: &dyn Display, format: u32) -> Vec<[u32; 7]> {
    if format == 0 {
        return Vec::new();
    }
    let all = d.modes();
    let mut v = crate::modes::of_depth(&all, crate::modes::dxgi_depth(format));
    if v.is_empty() {
        v = crate::modes::of_depth(&all, 32);
    }
    v.into_iter()
        .map(|m| {
            [
                m.width,
                m.height,
                if m.hz == 0 { d.hz() } else { m.hz },
                1,
                format,
                SCANLINE_PROGRESSIVE,
                0,
            ]
        })
        .collect()
}

fn mode_bytes(m: &[u32; 7], v1: bool) -> Vec<u8> {
    let mut b: Vec<u8> = m.iter().flat_map(|w| w.to_le_bytes()).collect();
    if v1 {
        b.extend(0u32.to_le_bytes());
    }
    b
}

/// IDXGIOutput::GetDisplayModeList / IDXGIOutput1::GetDisplayModeList1(format, flags, count,
/// out). A short list is DXGI_ERROR_MORE_DATA for version 1 only, as com.rs.
#[allow(
    clippy::too_many_arguments,
    reason = "the method's arguments, the table, the guest and the version"
)]
pub fn get_display_mode_list(
    t: &Table,
    g: &impl Guest,
    o: Handle,
    format: u32,
    _flags: u32,
    count: u32,
    out: u32,
    v1: bool,
) -> Res {
    if count == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    let room = g.read_u32(count)?;
    if let Err(e) = locked(t, o, Kind::Output)? {
        return Ok(e);
    }
    let list = modes(&*display(), format);
    if out == 0 {
        g.write_u32(count, list.len() as u32)?;
        return Ok(hr::S_OK);
    }
    let n = (room as usize).min(list.len());
    let bytes: Vec<u8> = list[..n].iter().flat_map(|m| mode_bytes(m, v1)).collect();
    g.write(out, &bytes)?;
    g.write_u32(count, n as u32)?;
    Ok(if v1 && n < list.len() {
        hr::DXGI_ERROR_MORE_DATA
    } else {
        hr::S_OK
    })
}

/// IDXGIOutput::FindClosestMatchingMode / IDXGIOutput1::FindClosestMatchingMode1(want, out,
/// device): the nearest size (none: the current mode's), then the nearest refresh rate.
#[allow(
    clippy::too_many_arguments,
    reason = "the method's arguments, the table, the guest and the version"
)]
pub fn find_closest_matching_mode(
    t: &Table,
    g: &impl Guest,
    o: Handle,
    want: u32,
    out: u32,
    device: u32,
    v1: bool,
) -> Res {
    if want == 0 || out == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let [w, h, num, den, format, ..] = g.read_words::<7>(want)?;
    probe_out(g, out)?;
    if let Err(e) = locked(t, o, Kind::Output)? {
        return Ok(e);
    }
    if (w == 0) != (h == 0) || (format == 0 && device == 0) {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    let fmt = if format == 0 { FORMAT_BGRA8 } else { format };
    let d = display();
    let cur = d.current();
    let (ww, wh) = if w == 0 {
        (cur.width, cur.height)
    } else {
        (w, h)
    };
    let hz = if num != 0 && den != 0 {
        num / den
    } else {
        cur.hz
    };
    let Some(best) = modes(&*d, fmt).into_iter().min_by_key(|m| {
        let size =
            (i64::from(m[0]) - i64::from(ww)).abs() + (i64::from(m[1]) - i64::from(wh)).abs();
        (size, (i64::from(m[2]) - i64::from(hz)).abs())
    }) else {
        return Ok(hr::DXGI_ERROR_NOT_FOUND);
    };
    g.write(out, &mode_bytes(&best, v1))?;
    Ok(hr::S_OK)
}

/// IDXGIOutput::WaitForVBlank. com.rs sleeps until the next vblank; T1 never sleeps and the
/// contract has no timer token, so this returns at once (see the hand-back for W0/W4).
pub fn wait_for_vblank(t: &Table, o: Handle) -> Res {
    Ok(match locked(t, o, Kind::Output)? {
        Ok(_) => hr::S_OK,
        Err(e) => e,
    })
}

/// DXGI_FRAME_STATISTICS (i686: three u32, 4 bytes of padding, two LARGE_INTEGER; 32 bytes).
pub fn frame_statistics(present: u32, present_refresh: u32, sync: u32, qpc: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(32);
    for w in [present, present_refresh, sync, 0] {
        b.extend(w.to_le_bytes());
    }
    b.extend(qpc.to_le_bytes());
    b.extend(0u64.to_le_bytes());
    b
}

/// IDXGIOutput::GetFrameStatistics(out): the display's vblank count and time.
pub fn output_get_frame_statistics(t: &Table, g: &impl Guest, o: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    if let Err(e) = locked(t, o, Kind::Output)? {
        return Ok(e);
    }
    let d = display();
    let (count, at) = d.vblank(d.now_ns());
    g.write(
        out,
        &frame_statistics(0, 0, count as u32, ns_to_qpc(&*d, at)),
    )?;
    Ok(hr::S_OK)
}

/// IDXGIOutput::GetGammaControlCapabilities / SetGammaControl / GetGammaControl(p): E_NOTIMPL
/// with VMMATE_GAMMA off, E_INVALIDARG for null, else DXGI_ERROR_INVALID_CALL: gamma applies
/// only while a fullscreen swap chain is on the output, and native swap chains stay windowed.
pub fn gamma_control(t: &Table, o: Handle, p: u32) -> Res {
    if !vmmate_switches::GAMMA.on() {
        return Ok(hr::E_NOTIMPL);
    }
    if p == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    Ok(match locked(t, o, Kind::Output)? {
        Ok(_) => hr::DXGI_ERROR_INVALID_CALL,
        Err(e) => e,
    })
}

/// IDXGIOutput2::SupportsOverlays: FALSE.
pub fn supports_overlays() -> u32 {
    0
}

/// IDXGIOutput3::CheckOverlaySupport / IDXGIOutput4::CheckOverlayColorSpaceSupport /
/// IDXGIOutput6::CheckHardwareCompositionSupport(.., out): 0, no overlays.
pub fn no_support(t: &Table, g: &impl Guest, o: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    probe_out(g, out)?;
    Ok(match locked(t, o, Kind::Output)? {
        Ok(_) => hr::S_OK,
        Err(e) => e,
    })
}

// ---------------------------------------------------------------- IDXGIDevice..4

/// Device dev's adapter handle, creating a hidden factory and its adapter 0 on first use for a
/// NULL-adapter device (with no device lock held during factory/adapter creation; a racing loser
/// gives its candidate adapter back).
fn device_adapter(t: &Table, g: &impl Guest, dev: Handle) -> Res<Result<Handle, u32>> {
    let (adapter, slab) = {
        let mut dg = match locked(t, dev, Kind::Device)? {
            Ok(g) => g,
            Err(e) => return Ok(Err(e)),
        };
        let Some((st, _)) = parts(&mut dg) else {
            return Ok(Err(hr::E_INVALIDARG));
        };
        (st.adapter, st.slab.clone())
    };
    if adapter.0 != 0 {
        return Ok(Ok(adapter));
    }
    let f = match factory_create(t, g, &slab, 0) {
        Ok(f) => f,
        Err(e) => return Ok(Err(e)),
    };
    let (cand, cand_count) = {
        let Some(p) = t.peek(f.factory) else {
            return Ok(Err(hr::E_OUTOFMEMORY));
        };
        let mut fg = t.lock(p.domain);
        match adapter_new(g, &mut fg) {
            Ok((a, _)) => {
                // drop the factory's hand-out count so only the adapter holds it
                fg.objs().release(f.factory);
                let count = fg.objs().body(a).map_or(0, |(_, b)| b.faces.count);
                (a, count)
            }
            Err(e) => {
                if fg.objs().release(f.factory) == Some(0) {
                    release_locked(g, &mut fg, f.factory);
                }
                return Ok(Err(e));
            }
        }
    };
    let release_cand = || {
        give_back(cand, cand_count);
        run_deferred(CallTls::here(), t, g);
    };
    let chosen = match locked(t, dev, Kind::Device) {
        Ok(Ok(mut dg)) => {
            let Some((st, _)) = parts(&mut dg) else {
                drop(dg);
                release_cand();
                return Ok(Err(hr::E_INVALIDARG));
            };
            if st.adapter.0 != 0 {
                st.adapter
            } else {
                st.adapter = cand;
                st.adapter_count = cand_count;
                cand
            }
        }
        Ok(Err(e)) => {
            release_cand();
            return Ok(Err(e));
        }
        Err(stop) => {
            release_cand();
            return Err(stop);
        }
    };
    if chosen != cand {
        release_cand();
    }
    Ok(Ok(chosen))
}

/// IDXGIDevice::GetAdapter(out): the device's adapter (or adapter 0 of a new hidden factory for a
/// NULL-adapter device), with a native AddRef. Null out is E_INVALIDARG (com/retval_guards.rs).
pub fn device_get_adapter(t: &Table, g: &impl Guest, dev: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    probe_out(g, out)?;
    let a = match device_adapter(t, g, dev)? {
        Ok(a) => a,
        Err(e) => return Ok(e),
    };
    let mut fg = match locked(t, a, Kind::Adapter)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let mut objs = fg.objs();
    expose(&mut objs, a);
    let face = objs.body(a).map_or(0, |(_, b)| b.faces.first);
    put_out(g, out, face);
    Ok(hr::S_OK)
}

/// IDXGIObject::GetParent of a device: its adapter (creating the hidden factory if needed),
/// queried for riid with a native AddRef.
pub fn device_get_parent(t: &Table, g: &impl Guest, dev: Handle, riid: u32, out: u32) -> Res {
    let iid = read_iid(g, riid)?;
    if iid.is_some() {
        probe_out(g, out)?;
    }
    let (Some(iid), true) = (iid, out != 0) else {
        return Ok(match locked(t, dev, Kind::Device)? {
            Ok(_) => hr::E_POINTER,
            Err(e) => e,
        });
    };
    if vtable_of(Kind::Adapter, &iid).is_none() {
        return Ok(match locked(t, dev, Kind::Device)? {
            Ok(_) => hr::E_NOINTERFACE,
            Err(e) => e,
        });
    }
    let a = match device_adapter(t, g, dev)? {
        Ok(a) => a,
        Err(e) => return Ok(e),
    };
    let mut fg = match locked(t, a, Kind::Adapter)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    Ok(query_locked(g, &mut fg, a, Some(iid), out))
}

/// IDXGIDevice::SetGPUThreadPriority(priority): accepted and ignored, as com.rs.
pub fn set_gpu_thread_priority(t: &Table, dev: Handle, _priority: i32) -> Res {
    Ok(match locked(t, dev, Kind::Device)? {
        Ok(_) => hr::S_OK,
        Err(e) => e,
    })
}

/// IDXGIDevice::GetGPUThreadPriority(out): 0, as com.rs; null out is E_INVALIDARG (retval guard).
pub fn get_gpu_thread_priority(t: &Table, g: &impl Guest, dev: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    if let Err(e) = locked(t, dev, Kind::Device)? {
        return Ok(e);
    }
    g.write_u32(out, 0)?;
    Ok(hr::S_OK)
}

/// IDXGIDevice1::SetMaximumFrameLatency(n): 0..=MAX_FRAME_LATENCY (0 resets to the default, 3),
/// matching com.rs.
pub fn device_set_maximum_frame_latency(t: &Table, dev: Handle, n: u32) -> Res {
    let mut guard = match locked(t, dev, Kind::Device)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    if n > crate::swapchain::MAX_FRAME_LATENCY {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    let Some((st, _)) = parts(&mut guard) else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    st.max_latency = n;
    Ok(hr::S_OK)
}

/// IDXGIDevice1::GetMaximumFrameLatency(out): stored latency or DEFAULT_MAX_LATENCY (3) when 0,
/// as com.rs; null out is E_INVALIDARG (com/retval_guards.rs).
pub fn device_get_maximum_frame_latency(t: &Table, g: &impl Guest, dev: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let mut guard = match locked(t, dev, Kind::Device)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let Some((st, _)) = parts(&mut guard) else {
        return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
    };
    let latency = match st.max_latency {
        0 => crate::swapchain::DEFAULT_MAX_LATENCY,
        n => n,
    };
    drop(guard);
    g.write_u32(out, latency)?;
    Ok(hr::S_OK)
}

/// IDXGIDevice2::OfferResources / IDXGIDevice4::OfferResources1: no-op, as com.rs.
pub fn offer_resources(t: &Table, dev: Handle) -> Res {
    Ok(match locked(t, dev, Kind::Device)? {
        Ok(_) => hr::S_OK,
        Err(e) => e,
    })
}

/// IDXGIDevice2::ReclaimResources (n FALSE BOOLs) and IDXGIDevice4::ReclaimResources1 (n
/// DXGI_RECLAIM_RESOURCE_RESULT_OK = 0): writes n zero u32s when out is non-null, with checked
/// bounds and fault-safe writes.
pub fn reclaim_resources(t: &Table, g: &impl Guest, dev: Handle, n: u32, out: u32) -> Res {
    if let Err(e) = locked(t, dev, Kind::Device)? {
        return Ok(e);
    }
    if out == 0 || n == 0 {
        return Ok(hr::S_OK);
    }
    let Some(bytes) = n.checked_mul(4) else {
        return Ok(hr::E_INVALIDARG);
    };
    if u64::from(out) + u64::from(bytes) > 1 << 32 {
        return Ok(hr::E_INVALIDARG);
    }
    let zeros = [0u8; 4096];
    let mut off = 0u32;
    while off < bytes {
        let chunk = ((bytes - off) as usize).min(zeros.len());
        g.write(out + off, &zeros[..chunk])?;
        off += chunk as u32;
    }
    Ok(hr::S_OK)
}

#[cfg(test)]
#[path = "dxgi_tests.rs"]
pub(crate) mod tests;
