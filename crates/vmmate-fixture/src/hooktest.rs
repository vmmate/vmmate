//! `--hook-test [naive] [noflush] [d3d9]`: what an x64 detour does to Direct3D.
//! Overlays and capture tools take the address of an export (D3D11CreateDeviceAndSwapChain, CreateDXGIFactory1,
//! Direct3DCreate9) or of a vtable method (IDXGISwapChain::Present, ResizeBuffers, Present1,
//! IDXGIFactory::CreateSwapChain, IDirect3D9::CreateDevice, IDirect3DDevice9::EndScene /
//! Present / Reset) and write a 14-byte absolute x64 jump (`ff 25 00000000 <hook>`) over its
//! first bytes; the hook counts the call and calls the original through a trampoline.
//!
//! - An x64 fast-forward sequence (`mov rax,rsp; mov [rax+20h],rbx; push rbp; pop rbp; jmp
//!   rel32`, the ARM64EC hybrid-patchable shape) is relocated into a trampoline as a detour
//!   library does: the first 9 bytes copied, then an absolute jump to the rel32 target.
//! - Any other target is hooked only if it is x64 code: the x86-64 build of vmmate_d3d (hooks
//!   restore the bytes, call, and re-hook, single-threaded). An ARM64EC body (arm64 code) is
//!   reported `arm64` and left alone, unless `naive`: then the jump is written anyway, as an
//!   overlay that cannot tell would, and the next call shows what happens.
//! - `noflush`: no FlushInstructionCache after the writes (some hookers omit it).
//!
//! `--hook-test methods <api>` and `--hook-test loader <dll>` are the full check of every hookable
//! method and of hooks installed while a DLL loads: see `full.rs`.
//!
//! Writes `C:\vmmate\hook-test.txt`: one line per hook (target bytes, kind, calls through
//! the hook, the call's HRESULT), then `RESULT PASS` when every hooked call reached its hook
//! and succeeded, else `RESULT FAIL`. Exit code 0 on PASS.

mod full;

use core::ffi::c_void;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D9::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

const FFWD: [u8; 10] = [0x48, 0x8b, 0xc4, 0x48, 0x89, 0x58, 0x20, 0x55, 0x5d, 0xe9];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// x64 fast-forward sequence: trampoline.
    Ffwd,
    /// other x64 code: unhook, call, re-hook.
    X64,
    /// arm64 code (ARM64EC body), hooked only in naive mode.
    Arm64,
}

struct Opts {
    naive: bool,
    flush: bool,
}

/// One installed hook.
struct Hook {
    name: &'static str,
    target: usize,
    saved: [u8; 14],
    kind: Kind,
    hooked: bool,
    /// What the hook calls: the trampoline, or the target itself (X64: unhooked first).
    orig: &'static AtomicUsize,
    hits: &'static AtomicU32,
    hook_fn: usize,
}

static HOOKS: std::sync::Mutex<Vec<Hook>> = std::sync::Mutex::new(Vec::new());
static FLUSH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

fn jmp_abs(to: usize) -> [u8; 14] {
    let mut b = [0u8; 14];
    b[..6].copy_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
    b[6..].copy_from_slice(&(to as u64).to_le_bytes());
    b
}

/// Writes `bytes` at `at` (made writable for the write, as hookers do).
unsafe fn write_code(at: usize, bytes: &[u8]) -> bool {
    let mut old = PAGE_PROTECTION_FLAGS(0);
    // SAFETY: a code address of a loaded module; restored below.
    unsafe {
        if VirtualProtect(
            at as *const c_void,
            bytes.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        )
        .is_err()
        {
            return false;
        }
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
        let mut t = PAGE_PROTECTION_FLAGS(0);
        let _ = VirtualProtect(at as *const c_void, bytes.len(), old, &mut t);
        if FLUSH.load(Ordering::Relaxed) {
            let _ =
                FlushInstructionCache(GetCurrentProcess(), Some(at as *const c_void), bytes.len());
        }
    }
    true
}

/// Whether `addr` is arm64 (ARM64EC) code: ntdll's RtlIsEcCode where the process has it (an x64
/// process on Windows on Arm or a native arm64 Wine), else a heuristic on the first instruction
/// word (sub sp / stp x29,x30 / pacibsp / bti prologues).
fn is_arm64(addr: usize, code: &[u8]) -> bool {
    static EC: AtomicUsize = AtomicUsize::new(0);
    let mut f = EC.load(Ordering::Acquire);
    if f == 0 {
        f = export(w!("ntdll.dll"), s!("RtlIsEcCode")).max(1);
        EC.store(f, Ordering::Release);
    }
    if f > 1 {
        // SAFETY: RtlIsEcCode(ULONG64) -> BOOLEAN.
        return unsafe {
            core::mem::transmute::<usize, unsafe extern "system" fn(u64) -> u8>(f)(addr as u64)
        } != 0;
    }
    let w = u32::from_le_bytes([code[0], code[1], code[2], code[3]]);
    (w & 0xff80_03ff) == 0xd100_03ff
        || (w & 0xffc0_7fff) == 0xa980_7bfd
        || w == 0xd503_237f
        || (w & 0xffff_ff3f) == 0xd503_241f
}

/// Progress of the test, appended as it goes (a crash leaves the last step).
fn step(msg: &str) {
    use std::io::Write as _;
    let _ = std::fs::create_dir_all("C:\\vmmate");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("C:\\vmmate\\hook-test.log")
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// Hooks `target` for `name`; `orig` gets what the hook must call.
unsafe fn install(
    o: &Opts,
    name: &'static str,
    target: usize,
    hook_fn: usize,
    orig: &'static AtomicUsize,
    hits: &'static AtomicU32,
) {
    let mut saved = [0u8; 14];
    // SAFETY: code of a loaded module, at least 14 bytes (a function or an export thunk).
    unsafe { core::ptr::copy_nonoverlapping(target as *const u8, saved.as_mut_ptr(), 14) };
    let kind = if target & 15 == 0 && saved[..10] == FFWD {
        Kind::Ffwd
    } else if is_arm64(target, &saved) {
        Kind::Arm64
    } else {
        Kind::X64
    };
    let mut hooked = false;
    match kind {
        Kind::Ffwd => {
            let rel = i32::from_le_bytes([saved[10], saved[11], saved[12], saved[13]]);
            let dest = (target + 14).wrapping_add_signed(rel as isize);
            // SAFETY: a fresh executable allocation for the trampoline.
            let t =
                unsafe { VirtualAlloc(None, 64, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) }
                    as usize;
            if t != 0 {
                let mut tr = saved[..9].to_vec();
                tr.extend_from_slice(&jmp_abs(dest));
                // SAFETY: our allocation of 64 bytes.
                unsafe { core::ptr::copy_nonoverlapping(tr.as_ptr(), t as *mut u8, tr.len()) };
                orig.store(t, Ordering::Release);
                // SAFETY: the target's first 14 bytes, saved above.
                hooked = unsafe { write_code(target, &jmp_abs(hook_fn)) };
            }
        }
        Kind::X64 => {
            orig.store(target, Ordering::Release);
            // SAFETY: as above.
            hooked = unsafe { write_code(target, &jmp_abs(hook_fn)) };
        }
        Kind::Arm64 if o.naive => {
            orig.store(target, Ordering::Release);
            // SAFETY: as above (this is the overwrite that breaks ARM64EC code).
            hooked = unsafe { write_code(target, &jmp_abs(hook_fn)) };
        }
        Kind::Arm64 => {}
    }
    step(&format!(
        "hook {name} at {target:#x} kind={kind:?} hooked={hooked}"
    ));
    if let Ok(mut h) = HOOKS.lock() {
        h.push(Hook {
            name,
            target,
            saved,
            kind,
            hooked,
            orig,
            hits,
            hook_fn,
        });
    }
}

/// For X64/naive hooks: the original bytes back (true) or the jump again (false).
fn set_unhooked(orig: &AtomicUsize, unhooked: bool) {
    let Ok(h) = HOOKS.lock() else { return };
    if let Some(k) = h
        .iter()
        .find(|k| core::ptr::eq(k.orig, orig) && k.kind != Kind::Ffwd && k.hooked)
    {
        let bytes = if unhooked {
            k.saved
        } else {
            jmp_abs(k.hook_fn)
        };
        // SAFETY: the hooked target's first 14 bytes.
        unsafe { write_code(k.target, &bytes) };
    }
}

macro_rules! hooks {
    ($( $hook:ident / $orig:ident / $hits:ident ( $($a:ident : $t:ty),* ) -> $r:ty; )*) => {$(
        static $orig: AtomicUsize = AtomicUsize::new(0);
        static $hits: AtomicU32 = AtomicU32::new(0);
        unsafe extern "system" fn $hook($($a: $t),*) -> $r {
            $hits.fetch_add(1, Ordering::Relaxed);
            step(concat!("call through ", stringify!($hook)));
            set_unhooked(&$orig, true);
            // SAFETY: the original (trampoline or restored target) with the caller's arguments.
            let r = unsafe {
                core::mem::transmute::<usize, unsafe extern "system" fn($($t),*) -> $r>(
                    $orig.load(Ordering::Acquire),
                )($($a),*)
            };
            set_unhooked(&$orig, false);
            r
        }
    )*};
}

type P = *mut c_void;

hooks! {
    h_create_dev_sc / O_CREATE_DEV_SC / N_CREATE_DEV_SC (a: P, dt: i32, sw: P, fl: u32, fls: P, n: u32, v: u32, d: P, sc: P, dev: P, fl_out: P, ctx: P) -> HRESULT;
    h_create_factory1 / O_CREATE_FACTORY1 / N_CREATE_FACTORY1 (riid: P, out: P) -> HRESULT;
    h_present / O_PRESENT / N_PRESENT (this: P, sync: u32, flags: u32) -> HRESULT;
    h_resize / O_RESIZE / N_RESIZE (this: P, n: u32, w: u32, h: u32, f: i32, fl: u32) -> HRESULT;
    h_present1 / O_PRESENT1 / N_PRESENT1 (this: P, sync: u32, flags: u32, p: P) -> HRESULT;
    h_create_sc / O_CREATE_SC / N_CREATE_SC (this: P, dev: P, d: P, out: P) -> HRESULT;
    h_create9 / O_CREATE9 / N_CREATE9 (sdk: u32) -> P;
    h_create_device9 / O_CREATE_DEVICE9 / N_CREATE_DEVICE9 (this: P, a: u32, t: i32, w: P, b: u32, pp: P, out: P) -> HRESULT;
    h_endscene9 / O_ENDSCENE9 / N_ENDSCENE9 (this: P) -> HRESULT;
    h_present9 / O_PRESENT9 / N_PRESENT9 (this: P, s: P, d: P, w: P, r: P) -> HRESULT;
    h_reset9 / O_RESET9 / N_RESET9 (this: P, pp: P) -> HRESULT;
}

/// Slot `off` (bytes) of `iface`'s vtable.
unsafe fn slot(iface: P, off: usize) -> usize {
    // SAFETY: a live COM interface pointer.
    unsafe { *((*(iface as *const *const u8)).add(off) as *const usize) }
}

fn export(dll: PCWSTR, name: PCSTR) -> usize {
    // SAFETY: system DLL names, NUL-terminated export names.
    unsafe {
        let m = LoadLibraryW(dll).unwrap_or_default();
        GetProcAddress(m, name).map_or(0, |f| f as usize)
    }
}

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: the default window procedure with the message's arguments.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn window() -> HWND {
    // SAFETY: plain window creation (never shown).
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: w!("vmmate_hooktest"),
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("vmmate_hooktest"),
            w!("vmmate hook test"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            320,
            240,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .unwrap_or_default()
    }
}

fn d3d11_part(o: &Opts, hwnd: HWND, out: &mut Vec<(&'static str, HRESULT)>) {
    // SAFETY: Direct3D 11 / DXGI calls with valid arguments; hooks keep the signatures.
    unsafe {
        let f = export(w!("d3d11.dll"), s!("D3D11CreateDeviceAndSwapChain"));
        if f == 0 {
            out.push(("D3D11CreateDeviceAndSwapChain", E_NOINTERFACE));
            return;
        }
        install(
            o,
            "D3D11CreateDeviceAndSwapChain",
            f,
            h_create_dev_sc as *const () as usize,
            &O_CREATE_DEV_SC,
            &N_CREATE_DEV_SC,
        );
        let desc = DXGI_SWAP_CHAIN_DESC {
            BufferDesc: DXGI_MODE_DESC {
                Width: 320,
                Height: 240,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                ..Default::default()
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            OutputWindow: hwnd,
            Windowed: true.into(),
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let (mut sc, mut dev, mut ctx): (P, P, P) = (
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        );
        let create = core::mem::transmute::<
            usize,
            unsafe extern "system" fn(P, i32, P, u32, P, u32, u32, P, P, P, P, P) -> HRESULT,
        >(f);
        let hr = create(
            core::ptr::null_mut(),
            D3D_DRIVER_TYPE_HARDWARE.0,
            core::ptr::null_mut(),
            0,
            core::ptr::null_mut(),
            0,
            D3D11_SDK_VERSION,
            (&raw const desc).cast_mut().cast(),
            (&raw mut sc).cast(),
            (&raw mut dev).cast(),
            core::ptr::null_mut(),
            (&raw mut ctx).cast(),
        );
        out.push(("D3D11CreateDeviceAndSwapChain", hr));
        if hr.is_err() || sc.is_null() {
            return;
        }
        let sc4 = IDXGISwapChain::from_raw(sc);
        let _dev = ID3D11Device::from_raw(dev);
        let _ctx = ID3D11DeviceContext::from_raw(ctx);
        install(
            o,
            "IDXGISwapChain::Present",
            slot(sc, core::mem::offset_of!(IDXGISwapChain_Vtbl, Present)),
            h_present as *const () as usize,
            &O_PRESENT,
            &N_PRESENT,
        );
        install(
            o,
            "IDXGISwapChain::ResizeBuffers",
            slot(
                sc,
                core::mem::offset_of!(IDXGISwapChain_Vtbl, ResizeBuffers),
            ),
            h_resize as *const () as usize,
            &O_RESIZE,
            &N_RESIZE,
        );
        for _ in 0..3 {
            out.push(("IDXGISwapChain::Present", sc4.Present(0, DXGI_PRESENT(0))));
        }
        out.push((
            "IDXGISwapChain::ResizeBuffers",
            sc4.ResizeBuffers(0, 400, 300, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
                .into(),
        ));
        if let Ok(sc1) = sc4.cast::<IDXGISwapChain1>() {
            install(
                o,
                "IDXGISwapChain1::Present1",
                slot(
                    sc1.as_raw(),
                    core::mem::offset_of!(IDXGISwapChain1_Vtbl, Present1),
                ),
                h_present1 as *const () as usize,
                &O_PRESENT1,
                &N_PRESENT1,
            );
            let pp = DXGI_PRESENT_PARAMETERS::default();
            out.push((
                "IDXGISwapChain1::Present1",
                sc1.Present1(0, DXGI_PRESENT(0), &pp),
            ));
        }
        // a second swap chain through a hooked CreateDXGIFactory1 and IDXGIFactory::CreateSwapChain
        let cf = export(w!("dxgi.dll"), s!("CreateDXGIFactory1"));
        if cf == 0 {
            out.push(("CreateDXGIFactory1", E_NOINTERFACE));
            return;
        }
        install(
            o,
            "CreateDXGIFactory1",
            cf,
            h_create_factory1 as *const () as usize,
            &O_CREATE_FACTORY1,
            &N_CREATE_FACTORY1,
        );
        let mut fp: P = core::ptr::null_mut();
        let cff = core::mem::transmute::<usize, unsafe extern "system" fn(P, P) -> HRESULT>(cf);
        let iid = IDXGIFactory1::IID;
        let hr = cff((&raw const iid).cast_mut().cast(), (&raw mut fp).cast());
        out.push(("CreateDXGIFactory1", hr));
        if hr.is_err() || fp.is_null() {
            return;
        }
        let fac = IDXGIFactory1::from_raw(fp);
        install(
            o,
            "IDXGIFactory::CreateSwapChain",
            slot(
                fp,
                core::mem::offset_of!(IDXGIFactory_Vtbl, CreateSwapChain),
            ),
            h_create_sc as *const () as usize,
            &O_CREATE_SC,
            &N_CREATE_SC,
        );
        let hwnd2 = window();
        let d2 = DXGI_SWAP_CHAIN_DESC {
            OutputWindow: hwnd2,
            ..desc
        };
        let mut sc2: Option<IDXGISwapChain> = None;
        out.push((
            "IDXGIFactory::CreateSwapChain",
            fac.CreateSwapChain(&_dev, &d2, &mut sc2),
        ));
        if let Some(s) = sc2 {
            out.push((
                "IDXGISwapChain::Present (2nd chain)",
                s.Present(0, DXGI_PRESENT(0)),
            ));
        }
    }
}

fn d3d9_part(o: &Opts, hwnd: HWND, out: &mut Vec<(&'static str, HRESULT)>) {
    // SAFETY: Direct3D 9 calls with valid arguments; hooks keep the signatures.
    unsafe {
        let f = export(w!("d3d9.dll"), s!("Direct3DCreate9"));
        if f == 0 {
            out.push(("Direct3DCreate9", E_NOINTERFACE));
            return;
        }
        install(
            o,
            "Direct3DCreate9",
            f,
            h_create9 as *const () as usize,
            &O_CREATE9,
            &N_CREATE9,
        );
        let d =
            core::mem::transmute::<usize, unsafe extern "system" fn(u32) -> P>(f)(D3D_SDK_VERSION);
        out.push(("Direct3DCreate9", if d.is_null() { E_FAIL } else { S_OK }));
        if d.is_null() {
            return;
        }
        let d9 = IDirect3D9::from_raw(d);
        install(
            o,
            "IDirect3D9::CreateDevice",
            slot(d, core::mem::offset_of!(IDirect3D9_Vtbl, CreateDevice)),
            h_create_device9 as *const () as usize,
            &O_CREATE_DEVICE9,
            &N_CREATE_DEVICE9,
        );
        let mut pp = D3DPRESENT_PARAMETERS {
            BackBufferWidth: 320,
            BackBufferHeight: 240,
            BackBufferFormat: D3DFMT_X8R8G8B8,
            BackBufferCount: 1,
            SwapEffect: D3DSWAPEFFECT_DISCARD,
            hDeviceWindow: hwnd,
            Windowed: true.into(),
            ..Default::default()
        };
        let mut dev: Option<IDirect3DDevice9> = None;
        let r = d9.CreateDevice(
            0,
            D3DDEVTYPE_HAL,
            hwnd,
            D3DCREATE_HARDWARE_VERTEXPROCESSING as u32,
            &mut pp,
            &mut dev,
        );
        out.push(("IDirect3D9::CreateDevice", r.into()));
        let Some(dev) = dev else { return };
        let p = dev.as_raw();
        install(
            o,
            "IDirect3DDevice9::EndScene",
            slot(p, core::mem::offset_of!(IDirect3DDevice9_Vtbl, EndScene)),
            h_endscene9 as *const () as usize,
            &O_ENDSCENE9,
            &N_ENDSCENE9,
        );
        install(
            o,
            "IDirect3DDevice9::Present",
            slot(p, core::mem::offset_of!(IDirect3DDevice9_Vtbl, Present)),
            h_present9 as *const () as usize,
            &O_PRESENT9,
            &N_PRESENT9,
        );
        install(
            o,
            "IDirect3DDevice9::Reset",
            slot(p, core::mem::offset_of!(IDirect3DDevice9_Vtbl, Reset)),
            h_reset9 as *const () as usize,
            &O_RESET9,
            &N_RESET9,
        );
        for _ in 0..3 {
            let _ = dev.Clear(
                0,
                core::ptr::null(),
                D3DCLEAR_TARGET as u32,
                0xff20_4080,
                1.0,
                0,
            );
            let _ = dev.BeginScene();
            out.push(("IDirect3DDevice9::EndScene", dev.EndScene().into()));
            out.push((
                "IDirect3DDevice9::Present",
                dev.Present(
                    core::ptr::null(),
                    core::ptr::null(),
                    HWND::default(),
                    core::ptr::null(),
                )
                .into(),
            ));
        }
        out.push(("IDirect3DDevice9::Reset", dev.Reset(&mut pp).into()));
    }
}

pub fn run(args: &[String]) -> i32 {
    if let Some(m @ ("methods" | "loader")) = args.first().map(String::as_str) {
        return full::run(m, &args[1..]);
    }
    let o = Opts {
        naive: args.iter().any(|a| a == "naive"),
        flush: !args.iter().any(|a| a == "noflush"),
    };
    FLUSH.store(o.flush, Ordering::Relaxed);
    let hwnd = window();
    let mut calls = Vec::new();
    if args.iter().any(|a| a == "d3d9") {
        d3d9_part(&o, hwnd, &mut calls);
    } else {
        d3d11_part(&o, hwnd, &mut calls);
    }
    let mut s = String::new();
    let mut pass = true;
    let _ = writeln!(s, "# hook-test naive={} flush={}", o.naive, o.flush);
    if let Ok(h) = HOOKS.lock() {
        for k in h.iter() {
            let bytes: String = k.saved.iter().map(|b| format!("{b:02x}")).collect();
            let hits = k.hits.load(Ordering::Relaxed);
            let _ = writeln!(
                s,
                "hook {} target={:#x} bytes={bytes} kind={:?} hooked={} hits={hits}",
                k.name, k.target, k.kind, k.hooked
            );
            if !k.hooked || hits == 0 {
                pass = false;
            }
        }
    }
    for (n, hr) in &calls {
        let _ = writeln!(s, "call {n} hr={:#010x}", hr.0 as u32);
        if hr.is_err() {
            pass = false;
        }
    }
    let _ = writeln!(s, "RESULT {}", if pass { "PASS" } else { "FAIL" });
    let _ = std::fs::create_dir_all("C:\\vmmate");
    let _ = std::fs::write("C:\\vmmate\\hook-test.txt", &s);
    print!("{s}");
    i32::from(!pass)
}
