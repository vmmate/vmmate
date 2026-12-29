//! The faces end to end on i686 (run under wine32 by linux-pregate's d3d_wine, one test at a time):
//! every export through every vtable against the in-process mock provider, with the esp delta
//! measured; inline AddRef/Release; QueryInterface; stale and forged faces; wait and AV tails in
//! both stack shapes; the mode binding rule through the real creation exports; a Detours
//! trampoline and a vtable swap.
use super::mock::{self, Seen};
use super::rt::{self, InProc, entries, exports, vtbls};
use super::*;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL,
};
use windows::Win32::Graphics::Dxgi::{DXGI_SWAP_CHAIN_DESC, IDXGIFactory1};
use windows_core::Interface;

core::arch::global_asm!(
    ".globl _w64_test_call",
    "_w64_test_call:",
    "push ebp",
    "mov ebp, esp",
    "push ebx",
    "push esi",
    "push edi",
    "mov ecx, [ebp+16]",
    "mov esi, [ebp+12]",
    "lea esi, [esi+ecx*4]",
    "2:",
    "test ecx, ecx",
    "jz 3f",
    "sub esi, 4",
    "push dword ptr [esi]",
    "dec ecx",
    "jmp 2b",
    "3:",
    "mov edi, esp",
    "call dword ptr [ebp+8]",
    "mov ecx, [ebp+20]",
    "mov [ecx], eax",
    "mov [ecx+4], edx",
    "mov eax, esp",
    "sub eax, edi",
    "mov [ecx+8], eax",
    "cmp dword ptr [ebp+24], 0",
    "je 4f",
    "fstp dword ptr [ecx+12]",
    "4:",
    "lea esp, [ebp-12]",
    "pop edi",
    "pop esi",
    "pop ebx",
    "pop ebp",
    "ret",
);

unsafe extern "C" {
    fn w64_test_call(f: u32, args: *const u32, n: u32, out: *mut [u32; 4], fpu: u32);
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(addr: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
    fn VirtualProtect(addr: *mut c_void, size: usize, protect: u32, old: *mut u32) -> i32;
    fn VirtualFree(addr: *mut c_void, size: usize, kind: u32) -> i32;
    fn AddVectoredExceptionHandler(
        first: u32,
        h: extern "system" fn(*mut ExcPointers) -> i32,
    ) -> *mut c_void;
    fn RemoveVectoredExceptionHandler(h: *mut c_void) -> u32;
    fn FlushInstructionCache(process: isize, addr: *const c_void, size: usize) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlWaitOnAddress(
        addr: *const c_void,
        cmp: *const c_void,
        size: usize,
        timeout: *const i64,
    ) -> i32;
}

#[repr(C)]
struct ExcRecord {
    code: u32,
    flags: u32,
    rec: u32,
    addr: u32,
    n: u32,
    info: [u32; 15],
}

#[repr(C)]
struct ExcPointers {
    rec: *mut ExcRecord,
    ctx: *mut c_void,
}

/// What a call did: eax, edx, the bytes the callee popped, st0's bits (F32 methods).
#[derive(Debug)]
struct Out {
    eax: u32,
    edx: u32,
    popped: u32,
    st0: u32,
}

fn call(f: u32, words: &[u32], fpu: bool) -> Out {
    let mut o = [0u32; 4];
    // SAFETY: `f` is a stdcall entry taking `words` (this first); the harness measures its pop.
    unsafe {
        w64_test_call(
            f,
            words.as_ptr(),
            words.len() as u32,
            &mut o,
            u32::from(fpu),
        )
    };
    Out {
        eax: o[0],
        edx: o[1],
        popped: o[2],
        st0: o[3],
    }
}

static SERIAL: Mutex<()> = Mutex::new(());

pub(crate) struct Env {
    _g: std::sync::MutexGuard<'static, ()>,
}

impl Env {
    pub(crate) fn new() -> Env {
        let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        rt::TEST_SWITCH.set(Some(true));
        rt::TEST_SHARING.set(Some(false));
        mock::WAIT_TAILS.store(0, Relaxed);
        mock::WAIT_METHOD.store(u32::MAX, Relaxed);
        mock::AV_ALWAYS.store(0, Relaxed);
        mock::DECLINE.store(false, Relaxed);
        mock::WAIT_KIND.store(abi::token_kind::FENCE, Relaxed);
        mock::STALE_SLOT.store(false, Relaxed);
        mock::WAKE_METHOD.store(u32::MAX, Relaxed);
        mock::clear_log();
        Env { _g: g }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        rt::TEST_SWITCH.set(None);
        rt::TEST_SHARING.set(None);
        mock::WAIT_TAILS.store(0, Relaxed);
        mock::AV_ALWAYS.store(0, Relaxed);
        mock::DECLINE.store(false, Relaxed);
    }
}

fn id_of(i: &str, n: &str) -> u32 {
    u32::from(
        METHODS
            .iter()
            .find(|m| m.iface == i && m.name == n)
            .unwrap()
            .id,
    )
}

fn vt(name: &str) -> usize {
    VTABLES.iter().position(|(n, _)| *n == name).unwrap()
}

/// The export a face's vtable has for method `id` (the vtable read from guest memory).
fn slot_of(face: u32, id: u32) -> u32 {
    let f = mock::face_at(face).unwrap();
    let k = VTABLES[(f.kind >> 16) as usize]
        .1
        .iter()
        .position(|&x| u32::from(x) == id)
        .unwrap();
    read_u32(&InProc, f.vtbl + 4 * k as u32).unwrap()
}

fn count(face: u32) -> u32 {
    read_u32(&InProc, mock::face_at(face).unwrap().count).unwrap()
}

unsafe fn create_device(adapter: u32, flags: u32) -> (i32, u32, u32, u32) {
    let (mut d, mut c, mut l) = (
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        Default::default(),
    );
    let driver = if adapter == 0 {
        D3D_DRIVER_TYPE_HARDWARE
    } else {
        D3D_DRIVER_TYPE_UNKNOWN
    };
    // SAFETY: the export with our own out pointers.
    let hr = unsafe {
        crate::com::D3D11CreateDevice(
            adapter as *mut c_void,
            driver,
            HMODULE::default(),
            flags,
            std::ptr::null(),
            0,
            7,
            &mut d,
            &mut l,
            &mut c,
        )
    };
    (hr.0, d as u32, c as u32, l.0 as u32)
}

fn native_device() -> (u32, u32) {
    // SAFETY: as create_device.
    let (hr, d, c, l) = unsafe { create_device(0, 0) };
    assert_eq!((hr, l), (0, 0xb000));
    (d, c)
}

fn is_native(p: u32) -> bool {
    matches!(classify(p, &rt::dir(), &InProc), Ok(Obj::Native { .. }))
}

#[test]
fn a_null_adapter_device_is_native_and_its_context_comes_back() {
    let _e = Env::new();
    let (d, c) = native_device();
    assert!(is_native(d) && is_native(c));
    assert_eq!(read_u32(&InProc, d).unwrap(), vtbls()[vt("ID3D11Device")]);
    let mut out = 0u32;
    let o = call(
        slot_of(d, id_of("ID3D11Device", "GetImmediateContext")),
        &[d, &raw mut out as u32],
        false,
    );
    assert_eq!((out, o.popped, count(c)), (c, 8, 2));
}

#[test]
fn every_method_through_every_vtable() {
    let _e = Env::new();
    let (d, _) = native_device();
    let handle = mock::face_at(d).unwrap().handle;
    let special = [
        ("IUnknown", "QueryInterface"),
        ("IUnknown", "AddRef"),
        ("IUnknown", "Release"),
        ("ID3D11Device", "GetImmediateContext"),
        ("IDXGIFactory", "EnumAdapters"),
        ("IDXGIFactory1", "EnumAdapters1"),
        ("ID3D11DeviceContext", "RSSetViewports"),
    ];
    unsafe extern "C" {
        static vmm_w64_d9_DeviceRelease: u8;
        static vmm_w64_dxgi_SwapChainRelease: u8;
    }
    // D9N S3 (d9::CROSS_AT) and DXGI fullscreen (SWAPCHAIN_RELEASE): those faces' Release is
    // their own thunk (generated.rs), not IUnknown's export; only their addresses are taken
    let d9_release = &raw const vmm_w64_d9_DeviceRelease as u32;
    let sc_release = &raw const vmm_w64_dxgi_SwapChainRelease as u32;
    let (mut calls, mut skipped, mut shims) = (0, 0, 0);
    for (vi, (iface, ids)) in VTABLES.iter().enumerate() {
        let face = mock::extra_face(d, vi);
        let device9 = matches!(*iface, "IDirect3DDevice9" | "IDirect3DDevice9Ex");
        let swapchain = matches!(
            *iface,
            "IDXGISwapChain"
                | "IDXGISwapChain1"
                | "IDXGISwapChain2"
                | "IDXGISwapChain3"
                | "IDXGISwapChain4"
        );
        for (k, &id) in ids.iter().enumerate() {
            let m = &METHODS[id as usize];
            let vslot = read_u32(&InProc, vtbls()[vi] + 4 * k as u32).unwrap();
            let want = if device9 && k == 2 {
                d9_release
            } else if swapchain && k == 2 {
                sc_release
            } else {
                exports()[id as usize]
            };
            assert_eq!(vslot, want, "{iface} slot {k}");
            if special.contains(&(m.iface, m.name)) {
                skipped += 1;
                continue;
            }
            // D9N S3: a Shim or I686Only row runs its i686 body on the device's companion (the d3d9
            // cases below call those through a real device), not a crossing
            if super::d9::is_shim_row(m) {
                shims += 1;
                continue;
            }
            let n = usize::from(m.pop / 4);
            let mut words = vec![face];
            words.extend((1..n as u32).map(|j| 0x5100_0000 ^ (u32::from(m.id) << 8) ^ j));
            mock::clear_log();
            let o = call(vslot, &words, m.ret == Ret::F32);
            assert_eq!(o.popped, u32::from(m.pop), "{iface}::{} pop", m.name);
            let seen = mock::log();
            let want = Seen {
                id: m.id,
                handle,
                slots: words[1..].to_vec(),
                data: vec![],
            };
            assert_eq!(seen, [want], "{iface}::{}", m.name);
            match m.ret {
                Ret::Void => {}
                Ret::U64 => assert_eq!(
                    u64::from(o.eax) | u64::from(o.edx) << 32,
                    0x1234_5678_0000_0000 | u64::from(m.id)
                ),
                Ret::F32 => assert_eq!(f32::from_bits(o.st0), f32::from(m.id)),
                _ => assert_eq!(o.eax, 0x4000_0000 | u32::from(m.id), "{iface}::{}", m.name),
            }
            calls += 1;
        }
    }
    let slots: usize = VTABLES.iter().map(|(_, v)| v.len()).sum();
    assert_eq!(calls + skipped + shims, slots);
    assert!(
        skipped <= VTABLES.len() * 3 + 40,
        "{skipped} special slots: only IUnknown and the mock's modelled methods"
    );
}

#[test]
fn addref_and_release_run_inline_and_release_crosses_only_at_zero() {
    let _e = Env::new();
    let (d, _) = native_device();
    let (add, rel) = (slot_of(d, 1), slot_of(d, 2));
    assert_eq!(add, exports()[1]);
    mock::clear_log();
    assert_eq!((call(add, &[d], false).eax, count(d)), (2, 2));
    assert_eq!((call(rel, &[d], false).eax, count(d)), (1, 1));
    assert!(mock::log().is_empty(), "no crossing above 0");
    let o = call(rel, &[d], false);
    assert_eq!((o.eax, o.popped), (0, 4));
    assert_eq!(
        mock::log().iter().map(|s| s.id).collect::<Vec<_>>(),
        [2],
        "the release to 0 crossed once"
    );
    assert_eq!(
        classify(d, &rt::dir(), &InProc),
        Ok(Obj::Forged),
        "the destroyed object's face is dead"
    );
    mock::clear_log();
    assert_eq!(
        (call(rel, &[d], false).eax, count(d)),
        (0, 0),
        "an over-release never goes below 0"
    );
    assert!(mock::log().is_empty());
}

#[test]
fn query_interface_hands_out_the_objects_faces() {
    let _e = Env::new();
    let (d, _) = native_device();
    let qi = slot_of(d, 0);
    let mut out = 0xffff_ffffu32;
    let iid = |g: windows_core::GUID| g;
    let q = |g: windows_core::GUID, out: &mut u32| {
        call(qi, &[d, &raw const g as u32, out as *mut u32 as u32], false)
    };
    let o = q(
        iid(windows::Win32::Graphics::Direct3D11::ID3D11Device1::IID),
        &mut out,
    );
    assert_eq!((o.eax, o.popped), (0, 12));
    assert_eq!(
        read_u32(&InProc, out).unwrap(),
        vtbls()[vt("ID3D11Device1")]
    );
    assert_eq!(count(d), 2);
    let o = q(windows::Win32::Graphics::Dxgi::IDXGIDevice::IID, &mut out);
    assert_eq!(
        (o.eax, read_u32(&InProc, out).unwrap()),
        (0, vtbls()[vt("IDXGIDevice")])
    );
    let o = q(windows_core::IUnknown::IID, &mut out);
    assert_eq!((o.eax, out), (0, d), "IUnknown is the first face");
    let o = q(
        windows::Win32::Graphics::Direct3D11::ID3D11Buffer::IID,
        &mut out,
    );
    assert_eq!(
        (o.eax, out),
        (0x8000_4002, 0),
        "E_NOINTERFACE clears the out pointer"
    );
    assert_eq!(count(d), 4);
}

#[test]
fn stale_and_forged_faces_are_refused() {
    let _e = Env::new();
    let (d, _) = native_device();
    let create = id_of("ID3D11Device", "CreateBuffer");
    let f = slot_of(d, create);
    let forged: Vec<u32> = {
        let x = mock::face_at(d).unwrap();
        vec![x.vtbl, x.count, x.handle, x.kind]
    };
    let before = mock::BAD_THIS.load(Relaxed);
    assert_eq!(
        call(f, &[forged.as_ptr() as u32, 1, 2, 3], false).eax,
        0x8007_0057,
        "a face outside the slab"
    );
    let stale = mock::extra_face(d, vt("ID3D11Device"));
    let h = Handle(mock::face_at(stale).unwrap().handle);
    let bumped = Handle::new(h.slot(), h.generation() + 1).0;
    InProc.write(stale + 8, &bumped.to_le_bytes()).unwrap();
    assert_eq!(
        call(f, &[stale, 1, 2, 3], false).eax,
        0x8007_0057,
        "another generation"
    );
    let draw = exports()[id_of("ID3D11DeviceContext", "Draw") as usize];
    assert_eq!(
        call(draw, &[stale, 1, 2], false).popped,
        12,
        "void methods return quietly"
    );
    assert_eq!(mock::BAD_THIS.load(Relaxed) - before, 3);
}

#[test]
fn wait_tails_through_the_private_call_retry_in_one_loop() {
    let _e = Env::new();
    let (_, c) = native_device();
    let draw = id_of("ID3D11DeviceContext", "Draw");
    mock::WAIT_METHOD.store(draw, Relaxed);
    mock::WAIT_TAILS.store(40, Relaxed);
    let w0 = rt::WAITS.load(Relaxed);
    mock::clear_log();
    let o = call(slot_of(c, draw), &[c, 7, 9], false);
    assert_eq!(o.popped, 12);
    assert_eq!(rt::WAITS.load(Relaxed) - w0, 40);
    assert_eq!(
        mock::log()
            .iter()
            .map(|s| (s.id, s.slots.clone()))
            .collect::<Vec<_>>(),
        [(draw as u16, vec![7, 9])],
        "served once, after the waits"
    );
    let ff = id_of("ID3D11Device", "CheckFormatSupport");
    mock::WAIT_METHOD.store(ff, Relaxed);
    mock::WAIT_TAILS.store(3, Relaxed);
    let (d, _) = native_device();
    let mut sup = 0u32;
    let o = call(slot_of(d, ff), &[d, 28, &raw mut sup as u32], false);
    assert_eq!((o.eax, o.popped), (0x4000_0000 | ff, 12));
}

fn set_record(w0: u32, w1: u32) {
    let r = rt::regions().unwrap();
    // SAFETY: this thread's TLS slots, as the provider writes them.
    unsafe {
        *rt::tls_word(r.tls[0]) = w0;
        *rt::tls_word(r.tls[1]) = w1;
    }
}

#[test]
fn a_tail_at_a_method_export_uses_the_methods_frame() {
    let _e = Env::new();
    let (_, c) = native_device();
    let draw = id_of("ID3D11DeviceContext", "Draw");
    set_record(
        tail::word0(tail::WAIT, 0, draw as u16),
        abi::Token::new(0, 1, 2).0,
    );
    let w0 = rt::WAITS.load(Relaxed);
    mock::clear_log();
    let o = call(entries()[2], &[c, 5, 6], false);
    assert_eq!((o.popped, rt::WAITS.load(Relaxed) - w0), (12, 1));
    assert_eq!(mock::log()[0].slots, [5, 6]);
    let vp = id_of("ID3D11DeviceContext", "RSSetViewports");
    let v = [1.0f32, 2.0, 3.0, 4.0, 0.0, 1.0];
    set_record(
        tail::word0(tail::AV, abi::access::READ, vp as u16),
        v.as_ptr() as u32,
    );
    let t0 = rt::TOUCHES.load(Relaxed);
    mock::clear_log();
    let o = call(entries()[3], &[c, 1, v.as_ptr() as u32], false);
    assert_eq!((o.popped, rt::TOUCHES.load(Relaxed) - t0), (12, 1));
    assert_eq!(mock::log()[0].data.len(), 24);
}

static VEH_MODE: AtomicU32 = AtomicU32::new(0);
static VEH_AT: AtomicU32 = AtomicU32::new(0);
static VEH_HITS: AtomicU32 = AtomicU32::new(0);
static VEH_INFO0: AtomicU32 = AtomicU32::new(9);

extern "system" fn veh(p: *mut ExcPointers) -> i32 {
    // SAFETY: the system passes a live record.
    let r = unsafe { &*(*p).rec };
    let at = VEH_AT.load(Relaxed);
    if r.code != 0xc000_0005 || r.n < 2 || r.info[1] & !0xfff != at & !0xfff {
        return 0;
    }
    VEH_HITS.fetch_add(1, Relaxed);
    VEH_INFO0.store(r.info[0], Relaxed);
    if VEH_MODE.load(Relaxed) == 1 {
        let mut old = 0;
        // SAFETY: the test's own page.
        unsafe { VirtualProtect((at & !0xfff) as *mut c_void, 0x1000, 0x04, &mut old) };
        let v = [1.0f32, 2.0, 3.0, 4.0, 0.0, 1.0];
        // SAFETY: now writable.
        unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), at as *mut f32, 6) };
    }
    -1
}

#[test]
fn an_av_tail_lets_the_guests_handler_fix_the_page_then_retries() {
    let _e = Env::new();
    let (_, c) = native_device();
    // SAFETY: a fresh page, no access.
    let page = unsafe { VirtualAlloc(std::ptr::null_mut(), 0x1000, 0x3000, 0x01) } as u32;
    VEH_MODE.store(1, Relaxed);
    VEH_AT.store(page + 0x100, Relaxed);
    VEH_HITS.store(0, Relaxed);
    // SAFETY: registered and removed in this test.
    let h = unsafe { AddVectoredExceptionHandler(1, veh) };
    let vp = id_of("ID3D11DeviceContext", "RSSetViewports");
    mock::clear_log();
    let o = call(slot_of(c, vp), &[c, 1, page + 0x100], false);
    // SAFETY: as above.
    unsafe {
        RemoveVectoredExceptionHandler(h);
        VirtualFree(page as *mut c_void, 0, 0x8000);
    }
    assert_eq!(
        (o.popped, VEH_HITS.load(Relaxed), VEH_INFO0.load(Relaxed)),
        (12, 1, 0),
        "one read fault, at the guest's own touch"
    );
    let want: Vec<u8> = [1.0f32, 2.0, 3.0, 4.0, 0.0, 1.0]
        .iter()
        .flat_map(|f| f.to_le_bytes())
        .collect();
    assert_eq!(
        mock::log()
            .iter()
            .map(|s| s.data.clone())
            .collect::<Vec<_>>(),
        [want]
    );
}

#[test]
fn a_repeated_fault_at_one_address_raises_access_violation_once() {
    let _e = Env::new();
    let (_, c) = native_device();
    let v = [0f32; 6];
    let at = v.as_ptr() as u32;
    mock::AV_ALWAYS.store(at, Relaxed);
    VEH_MODE.store(2, Relaxed);
    VEH_AT.store(at, Relaxed);
    VEH_HITS.store(0, Relaxed);
    VEH_INFO0.store(9, Relaxed);
    // SAFETY: registered and removed in this test.
    let h = unsafe { AddVectoredExceptionHandler(1, veh) };
    mock::clear_log();
    let o = call(
        slot_of(c, id_of("ID3D11DeviceContext", "RSSetViewports")),
        &[c, 1, at],
        false,
    );
    // SAFETY: as above.
    unsafe { RemoveVectoredExceptionHandler(h) };
    assert_eq!(
        (o.popped, VEH_HITS.load(Relaxed), VEH_INFO0.load(Relaxed)),
        (12, 1, 0)
    );
    assert!(mock::log().is_empty(), "never served");
}

#[test]
fn a_declined_private_call_answers_device_removed_once_native() {
    let _e = Env::new();
    let (d, c) = native_device();
    mock::DECLINE.store(true, Relaxed);
    let o = call(
        slot_of(d, id_of("ID3D11Device", "CreateBuffer")),
        &[d, 1, 2, 3],
        false,
    );
    assert_eq!(o.eax, 0x887a_0005);
    let o = call(
        slot_of(c, id_of("ID3D11DeviceContext", "GetResourceMinLOD")),
        &[c, 0],
        true,
    );
    assert_eq!((o.popped, o.st0), (8, 0));
}

fn factory() -> (i32, u32) {
    let mut f = std::ptr::null_mut();
    // SAFETY: the export with our own out pointer.
    let hr = unsafe { crate::com::CreateDXGIFactory1(&IDXGIFactory1::IID, &mut f) };
    (hr.0, f as u32)
}

#[test]
fn the_mode_binding_rule_at_creation() {
    let _e = Env::new();
    let probes = || mock::PROBES.load(Relaxed);
    // a native factory and its adapter: native devices, or failure
    let (hr, f) = factory();
    assert!(hr == 0 && is_native(f));
    let mut a = 0u32;
    let o = call(
        slot_of(f, id_of("IDXGIFactory1", "EnumAdapters1")),
        &[f, 0, &raw mut a as u32],
        false,
    );
    assert!(o.eax == 0 && is_native(a));
    // SAFETY: the export.
    let (hr, d, _, _) = unsafe { create_device(a, 0) };
    assert!(
        hr == 0 && is_native(d),
        "a native adapter's device is native"
    );
    let crossed = rt::CROSS_MODE.load(Relaxed);
    let unsupported = [D3D_FEATURE_LEVEL(0xb100)];
    let (mut d_raw, mut c_raw) = (
        std::ptr::dangling_mut::<c_void>(),
        std::ptr::dangling_mut::<c_void>(),
    );
    // SAFETY: the export with our own level list and out pointers.
    let hr = unsafe {
        crate::com::D3D11CreateDevice(
            a as *mut c_void,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            0,
            unsupported.as_ptr(),
            unsupported.len() as u32,
            7,
            &mut d_raw,
            std::ptr::null_mut(),
            &mut c_raw,
        )
    };
    let null = std::ptr::null_mut();
    assert_eq!(
        (hr.0, d_raw, c_raw),
        (0x8007_0057u32 as i32, null, null),
        "a native adapter's uncovered device fails, never i686"
    );
    assert_eq!(rt::CROSS_MODE.load(Relaxed) - crossed, 1);
    let sc_desc = DXGI_SWAP_CHAIN_DESC::default();
    let (mut sc, mut dev, mut ctx) = (
        std::ptr::dangling_mut::<c_void>(),
        std::ptr::dangling_mut::<c_void>(),
        std::ptr::dangling_mut::<c_void>(),
    );
    // SAFETY: the export with our own desc, level list and out pointers.
    let hr = unsafe {
        crate::com::D3D11CreateDeviceAndSwapChain(
            a as *mut c_void,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            0,
            unsupported.as_ptr(),
            unsupported.len() as u32,
            7,
            &sc_desc,
            &mut sc,
            &mut dev,
            std::ptr::null_mut(),
            &mut ctx,
        )
    };
    assert_eq!(
        (hr.0, sc, dev, ctx),
        (0x8007_0057u32 as i32, null, null, null),
        "a native adapter's refused swapchain creation fails and clears all outputs"
    );
    assert_eq!(rt::CROSS_MODE.load(Relaxed) - crossed, 2);
    // DEBUG (0x2), VIDEO_SUPPORT (0x800) and both: accepted natively with a native adapter,
    // still fall back to i686 with a NULL adapter.
    for flags in [0x2, 0x800, 0x802] {
        // SAFETY: the export.
        let (hr, d, c, _) = unsafe { create_device(a, flags) };
        assert!(
            hr == 0 && is_native(d) && is_native(c),
            "native adapter flags {flags:#x}: hr={hr:#x}"
        );
        release_i686(d, c);
        // a NULL adapter with an uncovered flag: a self-contained i686 device
        // SAFETY: the export.
        let (hr, d, c, _) = unsafe { create_device(0, flags) };
        assert!(
            hr == 0 && !is_native(d) && !is_native(c),
            "null adapter flags {flags:#x}: hr={hr:#x}"
        );
        release_i686(d, c);
    }
    // sharing: no probe at all
    rt::TEST_SHARING.set(Some(true));
    let n = probes();
    // SAFETY: the export.
    let (hr, d, c, _) = unsafe { create_device(0, 0) };
    assert!(hr == 0 && !is_native(d) && probes() == n);
    release_i686(d, c);
    // SAFETY: the export.
    let (hr, _, _, _) = unsafe { create_device(a, 0) };
    assert_eq!(
        hr, 0x8007_0057u32 as i32,
        "a native adapter after the sharing refusal fails"
    );
    rt::TEST_SHARING.set(Some(false));
    // switch off: today's path, no probe, even for factories
    rt::TEST_SWITCH.set(Some(false));
    let n = probes();
    let (hr, f6) = factory();
    assert!(hr == 0 && !is_native(f6) && probes() == n);
    let mut a6 = 0u32;
    // SAFETY: an i686 factory: IDXGIFactory1::EnumAdapters1 at vtable slot 12.
    let enum1 = unsafe { *((*(f6 as *const u32) + 4 * 12) as *const u32) };
    assert_eq!(call(enum1, &[f6, 0, &raw mut a6 as u32], false).eax, 0);
    rt::TEST_SWITCH.set(Some(true));
    // an i686 adapter keeps today's path with the switch on
    let n = probes();
    // SAFETY: the export.
    let (hr, d, c, _) = unsafe { create_device(a6, 0) };
    assert!(hr == 0 && !is_native(d) && probes() == n, "{hr:#x}");
    release_i686(d, c);
    // a forged face (our vtable outside the slab) as the adapter
    let x = mock::face_at(a).unwrap();
    let forged = [x.vtbl, 0x10, x.handle, x.kind];
    // SAFETY: the export.
    let (hr, _, _, _) = unsafe { create_device(forged.as_ptr() as u32, 0) };
    assert_eq!(hr, 0x8007_0057u32 as i32);
}

fn release_i686(d: u32, c: u32) {
    for p in [c, d] {
        if p != 0 {
            // SAFETY: an i686 object of today's front: IUnknown::Release at vtable slot 2.
            let rel = unsafe { *((*(p as *const u32) + 8) as *const u32) };
            call(rel, &[p], false);
        }
    }
}

static DETOUR_HITS: AtomicU32 = AtomicU32::new(0);
static TRAMPOLINE: AtomicU32 = AtomicU32::new(0);

extern "stdcall" fn detour(this: u32, a: u32, b: u32) {
    DETOUR_HITS.fetch_add(1, Relaxed);
    // SAFETY: the trampoline replays the export's first 5 bytes and jumps to +5 (Draw's signature).
    let t: extern "stdcall" fn(u32, u32, u32) =
        unsafe { std::mem::transmute(TRAMPOLINE.load(Relaxed) as usize) };
    t(this, a.wrapping_add(1), b);
}

fn jmp(from: u32, to: u32) -> [u8; 5] {
    let r = to.wrapping_sub(from + 5).to_le_bytes();
    [0xe9, r[0], r[1], r[2], r[3]]
}

#[test]
fn a_detours_trampoline_and_a_vtable_swap_still_reach_the_provider() {
    let _e = Env::new();
    let (_, c) = native_device();
    let draw = id_of("ID3D11DeviceContext", "Draw");
    let x = exports()[draw as usize];
    // SAFETY: our own export's code bytes.
    let head: [u8; 6] = unsafe { *(x as *const [u8; 6]) };
    assert_eq!(head, abi::PROLOGUE);
    // SAFETY: a fresh executable page for the trampoline.
    let t = unsafe { VirtualAlloc(std::ptr::null_mut(), 0x1000, 0x3000, 0x40) } as u32;
    let mut tramp = head[..5].to_vec();
    tramp.extend(jmp(t + 5, x + 5));
    let mut old = 0;
    // SAFETY: writes into our own page and our own export (restored below).
    unsafe {
        std::ptr::copy_nonoverlapping(tramp.as_ptr(), t as *mut u8, tramp.len());
        VirtualProtect(x as *mut c_void, 5, 0x40, &mut old);
        std::ptr::copy_nonoverlapping(jmp(x, detour as *const () as u32).as_ptr(), x as *mut u8, 5);
        FlushInstructionCache(-1, x as *const c_void, 5);
    }
    TRAMPOLINE.store(t, Relaxed);
    DETOUR_HITS.store(0, Relaxed);
    mock::clear_log();
    let vslot = slot_of(c, draw);
    let o = call(vslot, &[c, 10, 20], false);
    // SAFETY: restore the export's bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(head.as_ptr(), x as *mut u8, 5);
        VirtualProtect(x as *mut c_void, 5, old, &mut old);
        FlushInstructionCache(-1, x as *const c_void, 5);
    }
    assert_eq!((o.popped, DETOUR_HITS.load(Relaxed)), (12, 1));
    assert_eq!(
        mock::log()
            .iter()
            .map(|s| s.slots.clone())
            .collect::<Vec<_>>(),
        [vec![11, 20]],
        "the detour's arguments reached the provider"
    );
    // a vtable swap: the entry points at a hook that calls our export
    let f = mock::face_at(c).unwrap();
    let k = VTABLES[(f.kind >> 16) as usize]
        .1
        .iter()
        .position(|&i| u32::from(i) == draw)
        .unwrap();
    let entry = f.vtbl + 4 * k as u32;
    TRAMPOLINE.store(x, Relaxed);
    // SAFETY: our own read-only vtable, swapped and restored as overlays do.
    unsafe {
        VirtualProtect((entry & !0xfff) as *mut c_void, 0x1000, 0x04, &mut old);
        *(entry as *mut u32) = detour as *const () as u32;
    }
    mock::clear_log();
    let o = call(slot_of(c, draw), &[c, 30, 40], false);
    // SAFETY: as above.
    unsafe {
        *(entry as *mut u32) = x;
        VirtualProtect((entry & !0xfff) as *mut c_void, 0x1000, old, &mut old);
        VirtualFree(t as *mut c_void, 0, 0x8000);
    }
    assert_eq!((o.popped, DETOUR_HITS.load(Relaxed)), (12, 2));
    assert_eq!(mock::log()[0].slots, [31, 40]);
}

#[test]
fn lock_waits_use_the_wait_slot_and_stale_slots_retry_at_once() {
    let _e = Env::new();
    let (_, c) = native_device();
    let draw = id_of("ID3D11DeviceContext", "Draw");
    // a lock word in the slab (D9N S3, a word in neither the slab nor a live d9
    // block is never waited on)
    let word = rt::regions().unwrap().slab + rt::SLAB_LEN - 64;
    InProc.write(word, &5u32.to_le_bytes()).unwrap();
    mock::WAIT_KIND.store(abi::token_kind::LOCK, Relaxed);
    mock::LOCK_WORD.store(word, Relaxed);
    mock::LOCK_VALUE.store(3, Relaxed);
    mock::WAIT_METHOD.store(draw, Relaxed);
    mock::WAIT_TAILS.store(2, Relaxed);
    let (l0, s0) = (rt::LOCK_WAITS.load(Relaxed), rt::STALE.load(Relaxed));
    let o = call(slot_of(c, draw), &[c, 1, 2], false);
    assert_eq!(
        (
            o.popped,
            rt::LOCK_WAITS.load(Relaxed) - l0,
            rt::STALE.load(Relaxed) - s0
        ),
        (12, 2, 0)
    );
    mock::STALE_SLOT.store(true, Relaxed);
    mock::WAIT_TAILS.store(1, Relaxed);
    let o = call(slot_of(c, draw), &[c, 1, 2], false);
    assert_eq!(
        (
            o.popped,
            rt::LOCK_WAITS.load(Relaxed) - l0,
            rt::STALE.load(Relaxed) - s0
        ),
        (12, 2, 1),
        "a stale slot waits for nothing"
    );
}

#[test]
fn a_wake_tail_wakes_the_lock_words_waiter_and_returns_the_calls_eax() {
    let _e = Env::new();
    let (_, c) = native_device();
    static WORD: AtomicU32 = AtomicU32::new(0);
    WORD.store(0, Relaxed);
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let zero = 0u32;
        while WORD.load(Relaxed) == 0 {
            // SAFETY: a static word; RtlWaitOnAddress only reads it.
            unsafe {
                RtlWaitOnAddress(
                    (&raw const WORD).cast(),
                    (&raw const zero).cast(),
                    4,
                    std::ptr::null(),
                )
            };
        }
        tx.send(()).unwrap();
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    WORD.store(1, Relaxed);
    let gettype = id_of("ID3D11DeviceContext", "GetType");
    mock::LOCK_WORD.store(&raw const WORD as u32, Relaxed);
    mock::WAKE_METHOD.store(gettype, Relaxed);
    let k0 = rt::WAKES.load(Relaxed);
    let o = call(slot_of(c, gettype), &[c], false);
    assert_eq!(
        (o.eax, o.popped, rt::WAKES.load(Relaxed) - k0),
        (0x4000_0000 | gettype, 4, 1)
    );
    assert!(
        rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
        "the waiter was woken"
    );
    waiter.join().unwrap();
    // the method's own frame (a WAKE at a method export): eax from word 1, the method's pop
    mock::write_slot(
        11,
        abi::WaitSlot {
            seq: 0,
            kind: abi::token_kind::LOCK,
            word: u64::from(&raw const WORD as u32),
            value: 0,
            handle: 0,
        },
    )
    .unwrap();
    set_record(tail::wake_word0(11, false, gettype as u16), 0x1234);
    let o = call(entries()[4], &[c], false);
    assert_eq!(
        (o.eax, o.popped, rt::WAKES.load(Relaxed) - k0),
        (0x1234, 4, 2)
    );
}

#[test]
fn tail_words_past_64_live_in_the_expansion_slots_on_every_thread() {
    unsafe extern "system" {
        fn TlsAlloc() -> u32;
        fn TlsFree(index: u32) -> i32;
        fn TlsSetValue(index: u32, value: *mut c_void) -> i32;
        fn TlsGetValue(index: u32) -> *mut c_void;
    }
    let mut held = Vec::new();
    let hi = loop {
        // SAFETY: TlsAlloc has no preconditions.
        let i = unsafe { TlsAlloc() };
        assert_ne!(i, u32::MAX, "TLS indices ran out below 64");
        if i >= 64 {
            break i;
        }
        held.push(i);
    };
    let check = move |tag: u32| {
        // SAFETY: hi is allocated; tls_word points into this thread's TlsExpansionSlots.
        unsafe {
            *rt::tls_word(hi) = tag;
            assert_eq!(TlsGetValue(hi) as u32, tag);
            TlsSetValue(hi, (tag ^ 1) as *mut c_void);
            assert_eq!(*rt::tls_word(hi), tag ^ 1);
        }
    };
    check(0x1234_5670);
    std::thread::spawn(move || check(0x0bad_f00c))
        .join()
        .unwrap();
    for i in held.into_iter().chain([hi]) {
        // SAFETY: indices this test allocated.
        unsafe { TlsFree(i) };
    }
}

#[test]
fn a_wait_with_no_free_slot_yields_and_retries_without_reading_slot_0() {
    let _e = Env::new();
    let (_, c) = native_device();
    let draw = id_of("ID3D11DeviceContext", "Draw");
    mock::WAIT_KIND.store(abi::token_kind::FENCE, Relaxed);
    mock::WAIT_METHOD.store(draw, Relaxed);
    mock::NO_SLOT.store(true, Relaxed);
    mock::WAIT_TAILS.store(1, Relaxed);
    let s0 = rt::STALE.load(Relaxed);
    let o = call(slot_of(c, draw), &[c, 1, 2], false);
    assert_eq!((o.popped, rt::STALE.load(Relaxed) - s0), (12, 1));
}

// ---------------------------------------------------------------- D9N §6f S3 (Direct3D 9)

mod d3d9 {
    use super::*;
    use crate::d3d9::com::face9;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Direct3D9::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPED,
    };

    struct Env9 {
        _e: Env,
        hwnd: HWND,
    }

    impl Env9 {
        fn new() -> Env9 {
            let e = Env::new();
            mock::D9_ACCEPT.store(true, Relaxed);
            mock::D9_FAIL.store(0, Relaxed);
            mock::D9_REENTER.store(0, Relaxed);
            mock::D9_REENTER_RESET.store(false, Relaxed);
            mock::d9_clear();
            // SAFETY: a plain top-level window of the system STATIC class, destroyed on drop.
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    windows::core::w!("STATIC"),
                    windows::core::w!("d9s3"),
                    WS_OVERLAPPED,
                    0,
                    0,
                    320,
                    240,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .expect("a window");
            Env9 { _e: e, hwnd }
        }

        fn pp(&self) -> D3DPRESENT_PARAMETERS {
            D3DPRESENT_PARAMETERS {
                BackBufferWidth: 320,
                BackBufferHeight: 240,
                BackBufferFormat: D3DFMT_X8R8G8B8,
                BackBufferCount: 1,
                SwapEffect: D3DSWAPEFFECT_DISCARD,
                hDeviceWindow: self.hwnd,
                Windowed: true.into(),
                ..Default::default()
            }
        }

        fn create(&self) -> windows::core::Result<IDirect3DDevice9> {
            // SAFETY: the export; the reference it returns.
            let d3d = unsafe { IDirect3D9::from_raw(crate::d3d9::com::Direct3DCreate9(32)) };
            let mut pp = self.pp();
            let mut dev = None;
            // SAFETY: plain COM call with live arguments.
            unsafe { d3d.CreateDevice(0, D3DDEVTYPE_HAL, self.hwnd, 0x20, &mut pp, &mut dev) }?;
            Ok(dev.expect("a device"))
        }
    }

    impl Drop for Env9 {
        fn drop(&mut self) {
            mock::D9_ACCEPT.store(false, Relaxed);
            // SAFETY: the window new made.
            let _ = unsafe { DestroyWindow(self.hwnd) };
        }
    }

    fn steps() -> Vec<u32> {
        mock::D9_LOG
            .lock()
            .unwrap()
            .iter()
            .map(|&(id, _)| id)
            .filter(|&id| super::super::d9::is_private9(id as u16))
            .collect()
    }

    fn fs_seq(block: u32) -> u32 {
        read_u32(&InProc, block + abi::d9::FS_SEQ).unwrap()
    }

    #[test]
    fn creation_probes_publishes_the_fs_block_settles_and_the_last_release_tears_down() {
        let e = Env9::new();
        let freed = rt::BLOCK_FREES.load(Relaxed);
        let downs = face9::TEARDOWNS.load(Relaxed);
        let dev = e.create().expect("CreateDevice");
        let face = dev.as_raw() as u32;
        assert!(is_native(face), "the app holds a face");
        let (block, id) = face9::fs_of(face).expect("a companion");
        assert!(rt::BLOCKS.holds(block));
        assert!(
            fs_seq(block) != 0 && fs_seq(block).is_multiple_of(2),
            "the FsBlock was published"
        );
        assert_eq!(steps(), [u32::from(abi::d9::private::RESET_SETTLE)]);
        // i686-only rows: no crossing
        mock::d9_clear();
        // SAFETY: plain COM calls on the face.
        unsafe { dev.TestCooperativeLevel() }.expect("operational");
        // SAFETY: as above.
        let d3d = unsafe { dev.GetDirect3D() }.expect("the i686 IDirect3D9");
        drop(d3d);
        assert!(
            mock::D9_LOG.lock().unwrap().is_empty(),
            "TestCooperativeLevel and GetDirect3D never cross"
        );
        drop(dev);
        assert!(
            !face9::by_id_live(id),
            "the DEVICE entry dropped the companion"
        );
        assert_eq!(face9::TEARDOWNS.load(Relaxed), downs + 1);
        assert!(!rt::BLOCKS.holds(block), "the block is gone");
        assert_eq!(rt::BLOCK_FREES.load(Relaxed), freed + 1);
    }

    #[test]
    fn a_refused_probe_frees_its_block_and_leaves_the_parameters_alone() {
        let e = Env9::new();
        mock::D9_ACCEPT.store(false, Relaxed);
        let freed = rt::BLOCK_FREES.load(Relaxed);
        let live = face9::live_count();
        // today's device may or may not be made here (no executor under plain wine32)
        if let Ok(dev) = e.create() {
            assert!(!is_native(dev.as_raw() as u32));
        }
        assert_eq!(
            rt::BLOCK_FREES.load(Relaxed),
            freed + 1,
            "the refused probe's block went back"
        );
        assert_eq!(face9::live_count(), live);
    }

    #[test]
    fn a_failed_settle_releases_the_native_device() {
        let e = Env9::new();
        mock::D9_FAIL.store(u32::from(abi::d9::private::RESET_SETTLE), Relaxed);
        let live = face9::live_count();
        let freed = rt::BLOCK_FREES.load(Relaxed);
        let err = e.create().expect_err("the settle failed");
        assert_eq!(err.code().0 as u32, 0x8876_086c);
        assert_eq!(
            face9::live_count(),
            live,
            "the native Release's teardown took the companion"
        );
        assert_eq!(rt::BLOCK_FREES.load(Relaxed), freed + 1);
    }

    #[test]
    fn reset_runs_its_three_steps_and_a_reentrant_call_goes_ahead() {
        let e = Env9::new();
        let dev = e.create().expect("CreateDevice");
        let (block, _) = face9::fs_of(dev.as_raw() as u32).unwrap();
        mock::d9_clear();
        mock::D9_REENTERED.store(u32::MAX, Relaxed);
        mock::D9_REENTER.store(u32::from(abi::d9::private::RESET_REBUILD), Relaxed);
        let before = fs_seq(block);
        let mut pp = e.pp();
        pp.BackBufferWidth = 0;
        pp.BackBufferHeight = 0;
        // SAFETY: plain COM call.
        unsafe { dev.Reset(&mut pp) }.expect("Reset");
        use abi::d9::private as p;
        assert_eq!(
            steps(),
            [p::RESET_PREPARE, p::RESET_REBUILD, p::RESET_SETTLE].map(u32::from),
            "PREPARE, then the i686 work, then REBUILD, then SETTLE"
        );
        assert_eq!(
            mock::D9_REENTERED.load(Relaxed),
            0,
            "the WndProc's call inside the step answered"
        );
        assert_eq!(
            read_u32(&InProc, block + abi::d9::RESETTING).unwrap(),
            0,
            "SETTLE cleared RESETTING"
        );
        assert!(
            (pp.BackBufferWidth, pp.BackBufferHeight) != (0, 0),
            "the fills reached the app"
        );
        assert!(fs_seq(block) > before, "each Reset republishes the FsBlock");
        drop(dev);
    }

    #[test]
    fn a_reset_from_the_wndproc_inside_a_reset_is_refused_before_prepare() {
        // The nested Reset never reaches PREPARE, so Fs9's give_up and failed
        // never run inside the outer Reset
        let e = Env9::new();
        let dev = e.create().expect("CreateDevice");
        let (block, _) = face9::fs_of(dev.as_raw() as u32).unwrap();
        mock::d9_clear();
        mock::D9_REENTERED.store(u32::MAX, Relaxed);
        mock::D9_REENTER_RESET.store(true, Relaxed);
        mock::D9_REENTER.store(u32::from(abi::d9::private::RESET_REBUILD), Relaxed);
        let mut pp = e.pp();
        // SAFETY: plain COM call.
        unsafe { dev.Reset(&mut pp) }.expect("the outer Reset");
        assert_eq!(
            mock::D9_REENTERED.load(Relaxed),
            0x8876_086c,
            "the nested Reset answered D3DERR_INVALIDCALL"
        );
        use abi::d9::private as p;
        assert_eq!(
            steps(),
            [p::RESET_PREPARE, p::RESET_REBUILD, p::RESET_SETTLE].map(u32::from),
            "the nested Reset sent no step"
        );
        assert_eq!(read_u32(&InProc, block + abi::d9::RESETTING).unwrap(), 0);
        // SAFETY: plain COM calls: the next Reset on this thread is not nested
        unsafe { dev.TestCooperativeLevel() }.expect("operational");
        let mut pp = e.pp();
        // SAFETY: plain COM call.
        unsafe { dev.Reset(&mut pp) }.expect("a later Reset");
        drop(dev);
    }

    #[test]
    fn a_failed_rebuild_ends_in_reset_failed() {
        let e = Env9::new();
        let dev = e.create().expect("CreateDevice");
        mock::d9_clear();
        mock::D9_FAIL.store(u32::from(abi::d9::private::RESET_REBUILD), Relaxed);
        let mut pp = e.pp();
        // SAFETY: plain COM call.
        let r = unsafe { dev.Reset(&mut pp) };
        assert!(r.is_err());
        use abi::d9::private as p;
        assert_eq!(
            steps(),
            [p::RESET_PREPARE, p::RESET_REBUILD, p::RESET_FAILED].map(u32::from)
        );
        assert!(
            // SAFETY: plain COM call.
            unsafe { dev.TestCooperativeLevel() }.is_err(),
            "not reset after a failed Reset"
        );
        drop(dev);
    }

    #[test]
    fn present_paces_then_commits_once_with_the_swap_chains_window() {
        let e = Env9::new();
        let dev = e.create().expect("CreateDevice");
        mock::d9_clear();
        // SAFETY: plain COM call.
        unsafe {
            dev.Present(
                std::ptr::null(),
                std::ptr::null(),
                HWND::default(),
                std::ptr::null(),
            )
        }
        .expect("Present");
        assert_eq!(steps(), [u32::from(abi::d9::private::PRESENT_COMMIT)]);
        assert_eq!(
            *mock::D9_PRESENTS.lock().unwrap(),
            [(1, e.hwnd.0 as u32)],
            "interval DEFAULT paces one vblank; NULL hwnd presents to the device window"
        );
        drop(dev);
    }

    #[test]
    fn the_last_release_keeps_the_block_while_a_lock_waiter_is_inside() {
        let e = Env9::new();
        let dev = e.create().expect("CreateDevice");
        let (block, id) = face9::fs_of(dev.as_raw() as u32).unwrap();
        // a waiter that took a LOCK tail on the device's word and is in RtlWaitOnAddress
        assert_eq!(rt::BLOCKS.enter(block + abi::d9::LOCK), Some(block));
        let freed = rt::BLOCK_FREES.load(Relaxed);
        drop(dev);
        assert!(!face9::by_id_live(id), "the companion went at the teardown");
        assert!(
            rt::BLOCKS.holds(block),
            "the block stays committed for its waiter"
        );
        assert_eq!(
            read_u32(&InProc, block + abi::d9::LOCK),
            Ok(0),
            "and readable"
        );
        assert_eq!(
            rt::BLOCKS.enter(block + abi::d9::LOCK),
            None,
            "no new waiter enters it"
        );
        assert_eq!(rt::BLOCK_FREES.load(Relaxed), freed);
        assert!(rt::BLOCKS.leave(block), "the waiter is the last one out");
        rt::free_block(block);
        assert!(!rt::BLOCKS.holds(block));
    }

    #[test]
    fn the_device_release_crosses_at_or_below_cross_at() {
        let e = Env9::new();
        let dev = e.create().expect("CreateDevice");
        let face = dev.as_raw() as u32;
        let count_at = mock::face_at(face).unwrap().count;
        let extra: IDirect3DDevice9 = dev.cast().expect("QueryInterface");
        assert_eq!(count(face), 2);
        let releases = || {
            mock::D9_LOG
                .lock()
                .unwrap()
                .iter()
                .filter(|&&(id, _)| id == 2)
                .count()
        };
        mock::d9_clear();
        InProc
            .write(count_at + abi::d9::CROSS_AT, &1u32.to_le_bytes())
            .unwrap();
        drop(extra);
        assert_eq!(count(face), 1);
        assert_eq!(releases(), 1, "2 -> 1 with one bound app surface crosses");
        InProc
            .write(count_at + abi::d9::CROSS_AT, &0u32.to_le_bytes())
            .unwrap();
        let again: IDirect3DDevice9 = dev.cast().expect("QueryInterface");
        mock::d9_clear();
        drop(again);
        assert_eq!(releases(), 0, "above cross-at the Release stays inline");
        drop(dev);
    }

    #[test]
    fn a_wait_on_a_d9_word_delivers_messages_sent_to_this_threads_windows() {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{SMTO_BLOCK, SendMessageTimeoutW, WM_NULL};
        let e = Env9::new();
        // a d9 block whose lock word stays held (1) for the whole wait: a Reset elsewhere holds it
        let block = rt::alloc_block().unwrap();
        InProc
            .write(block + abi::d9::LOCK, &1u32.to_le_bytes())
            .unwrap();
        mock::WAIT_KIND.store(abi::token_kind::LOCK, Relaxed);
        mock::LOCK_WORD.store(block + abi::d9::LOCK, Relaxed);
        mock::LOCK_VALUE.store(1, Relaxed);
        let hwnd = e.hwnd.0 as usize;
        let took = std::sync::Arc::new(AtomicU32::new(u32::MAX));
        let sender = {
            let took = took.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                let t0 = std::time::Instant::now();
                // SAFETY: a plain cross-thread message to the waiting thread's window.
                let r = unsafe {
                    SendMessageTimeoutW(
                        HWND(hwnd as *mut c_void),
                        WM_NULL,
                        WPARAM(0),
                        LPARAM(0),
                        SMTO_BLOCK,
                        1000,
                        None,
                    )
                };
                if r.0 != 0 {
                    took.store(t0.elapsed().as_millis() as u32, Relaxed);
                }
            })
        };
        let (d, c) = native_device();
        let waits = rt::LOCK_WAITS.load(Relaxed);
        mock::WAIT_TAILS.store(1, Relaxed);
        let _ = call(
            slot_of(d, id_of("ID3D11Device", "GetCreationFlags")),
            &[d],
            false,
        );
        sender.join().unwrap();
        assert_eq!(
            rt::LOCK_WAITS.load(Relaxed),
            waits + 1,
            "one lock wait, on the d9 word"
        );
        let ms = took.load(Relaxed);
        assert!(
            ms < 60,
            "the sent message was delivered within a slice of the wait, not after it ({ms} ms)"
        );
        mock::LOCK_WORD.store(0, Relaxed);
        mock::WAIT_KIND.store(abi::token_kind::FENCE, Relaxed);
        release_i686(d, c);
        rt::drop_block(block);
    }

    #[test]
    fn a_lock_wait_on_a_word_in_no_live_block_is_never_made() {
        let _e = Env9::new();
        mock::WAIT_KIND.store(abi::token_kind::LOCK, Relaxed);
        // a word past every slab and block: a freed d9 block's lock word
        let gone = rt::alloc_block().unwrap();
        rt::drop_block(gone);
        mock::LOCK_WORD.store(gone + abi::d9::LOCK, Relaxed);
        mock::LOCK_VALUE.store(1, Relaxed);
        mock::WAIT_TAILS.store(1, Relaxed);
        let waits = rt::LOCK_WAITS.load(Relaxed);
        let stale = rt::STALE.load(Relaxed);
        let (d, c) = native_device();
        let _ = call(
            slot_of(d, id_of("ID3D11Device", "GetCreationFlags")),
            &[d],
            false,
        );
        assert_eq!(
            rt::LOCK_WAITS.load(Relaxed),
            waits,
            "the freed block's word was not read"
        );
        assert!(rt::STALE.load(Relaxed) > stale, "the stub retried instead");
        mock::LOCK_WORD.store(0, Relaxed);
        mock::WAIT_KIND.store(abi::token_kind::FENCE, Relaxed);
        release_i686(d, c);
    }
}
