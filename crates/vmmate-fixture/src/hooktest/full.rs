//! `--hook-test methods <d3d11|d3d9|d3d12>` and `--hook-test loader <dll> [exw] [creates] [threads]`:
//! the full check of the hookable entry points. The process is x64; native calls go through
//! `hookcall.dll` beside the exe (scripts/build-hookcall.sh: an ARM64EC DLL whose `hc_call` calls
//! any address from arm64 code). Without it every native check fails, unless `nonative` is given.
//!
//! `methods`: for each method, that its address is x64 code (and which module owns it), then with a
//! 5-byte and with a 14-byte jump: hooked, both callers pass the detour and get the result of an
//! unhooked call; removed, the bytes are back and neither caller passes it.
//!
//! `loader`: detours ntdll's LdrLoadDll (`exw`: kernelbase's LoadLibraryExW), loads the DLL past
//! the detour, creates an object and checks that the detour saw the DLL's load first, once, and
//! that its hook on the creation function got the very first call. `creates`: the detour creates
//! an object itself. `threads`: eight threads make the first creation call together.
//!
//! With `VMMATE_D3D_HOTPATCH=0` in the environment both expect the opposite: the methods keep
//! their own addresses in vmmate_d3d.dll, and the detour is told nothing.

use core::ffi::c_void;
use core::ptr::null_mut;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D9::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Memory::*;
use windows::core::*;

use super::{FFWD, P, export, is_arm64, jmp_abs, slot, step, window, write_code};

/// Every call here has twelve integer arguments: more than any function called takes, and the
/// x64 convention lets a caller pass more than the callee reads.
type Args = [usize; 12];
type Any = unsafe extern "system" fn(
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
) -> usize;

fn args(a: &[usize]) -> Args {
    let mut v = [0; 12];
    v[..a.len()].copy_from_slice(a);
    v
}

unsafe fn call_x64(f: usize, a: &Args) -> usize {
    // SAFETY: the caller's function and arguments.
    unsafe {
        core::mem::transmute::<usize, Any>(f)(
            a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11],
        )
    }
}

/// `hc_call(f, args)` of hookcall.dll, or 0.
static NATIVE: AtomicUsize = AtomicUsize::new(0);

unsafe fn call_native(f: usize, a: &Args) -> usize {
    let n = NATIVE.load(Ordering::Relaxed);
    // SAFETY: hc_call's signature; the caller's function and arguments.
    unsafe {
        core::mem::transmute::<usize, unsafe extern "system" fn(usize, *const usize) -> usize>(n)(
            f,
            a.as_ptr(),
        )
    }
}

fn find_native() -> bool {
    // SAFETY: our own helper beside the exe.
    let p = unsafe {
        LoadLibraryExW(
            w!("hookcall.dll"),
            None,
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR,
        )
        .ok()
        .and_then(|m| GetProcAddress(m, s!("hc_call")))
    }
    .map_or(0, |p| p as usize);
    // the helper proves something only when it is arm64 code behind its thunk
    let native = p != 0 && is_native_function(p);
    NATIVE.store(if native { p } else { 0 }, Ordering::Relaxed);
    native
}

fn code_at(p: usize) -> [u8; 14] {
    // SAFETY: the first bytes of a function or export thunk of a loaded module.
    core::array::from_fn(|i| unsafe { core::ptr::read_volatile((p + i) as *const u8) })
}

/// The address a fast-forward thunk at `p` leads to.
fn ffwd(p: usize) -> Option<usize> {
    let c = code_at(p);
    (p & 15 == 0 && c[..10] == FFWD).then(|| {
        let rel = i32::from_le_bytes([c[10], c[11], c[12], c[13]]);
        (p + 14).wrapping_add_signed(rel as isize)
    })
}

fn is_native_function(p: usize) -> bool {
    ffwd(p).is_some_and(|t| is_arm64(t, &code_at(t)))
}

/// The base name of the module that owns `addr`, lower case.
fn owner(addr: usize) -> String {
    let mut m = HMODULE::default();
    let mut buf = [0u16; 260];
    // SAFETY: an address lookup, then our buffer.
    let n = unsafe {
        if GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(addr as *const u16),
            &mut m,
        )
        .is_err()
        {
            return String::new();
        }
        GetModuleFileNameW(Some(m), &mut buf) as usize
    };
    base_name(&buf[..n])
}

fn base_name(path: &[u16]) -> String {
    let s = String::from_utf16_lossy(path).to_lowercase();
    s.rsplit(['\\', '/']).next().unwrap_or_default().to_string()
}

// ------------------------------------------------------------------ detours

#[derive(Clone, Copy)]
struct Live {
    target: usize,
    saved: [u8; 14],
    jump: [u8; 14],
    /// Bytes overwritten.
    len: usize,
    /// The copy of the original; 0: restore the bytes around the call instead (x64 code of a
    /// shape this test cannot copy).
    orig: usize,
}

const NO_HOOK: Live = Live {
    target: 0,
    saved: [0; 14],
    jump: [0; 14],
    len: 0,
    orig: 0,
};
/// One live detour per use: a method or creation function, and two for the loader.
const METHOD: usize = 0;
const LOADER: usize = 1;
const LOADER2: usize = 2;
static LIVE: [Mutex<Live>; 3] = [const { Mutex::new(NO_HOOK) }; 3];
static HITS: AtomicU32 = AtomicU32::new(0);

fn live(i: usize) -> Live {
    *LIVE[i].lock().unwrap_or_else(|e| e.into_inner())
}

/// Calls what detour `i` replaced.
unsafe fn call_original(i: usize, a: &Args) -> usize {
    let l = live(i);
    // SAFETY: the detoured function's own arguments; its bytes were saved by `hook`.
    unsafe {
        if l.orig != 0 {
            return call_x64(l.orig, a);
        }
        write_code(l.target, &l.saved[..l.len]);
        let r = call_x64(l.target, a);
        write_code(l.target, &l.jump[..l.len]);
        r
    }
}

macro_rules! detour {
    ($name:ident, $body:expr) => {
        #[allow(clippy::too_many_arguments, reason = "any function's arguments")]
        unsafe extern "system" fn $name(
            a: usize,
            b: usize,
            c: usize,
            d: usize,
            e: usize,
            f: usize,
            g: usize,
            h: usize,
            i: usize,
            j: usize,
            k: usize,
            l: usize,
        ) -> usize {
            let body: fn(&Args) -> usize = $body;
            body(&[a, b, c, d, e, f, g, h, i, j, k, l])
        }
    };
}

detour!(on_method, |a| {
    HITS.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the detoured function's arguments.
    unsafe { call_original(METHOD, a) }
});

/// An executable page within reach of a rel32 jump at `p`.
fn page_near(p: usize) -> usize {
    let base = p & !0xffff;
    for i in 1..0x7000usize {
        for at in [
            base.checked_sub(i << 16),
            base.checked_add((i << 16) + 0x100_0000),
        ] {
            // SAFETY: a new allocation, refused when the range is taken.
            let m = unsafe {
                VirtualAlloc(
                    at.map(|a| a as *const c_void),
                    4096,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                )
            } as usize;
            if m != 0 && m.abs_diff(p) < 0x7000_0000 {
                return m;
            }
        }
    }
    0
}

/// Detours `target` to `to` as detour `i`, with a 5-byte (through a relay near the target) or a
/// 14-byte jump. Refuses arm64 code.
fn hook(i: usize, target: usize, to: usize, bytes5: bool) -> bool {
    let saved = code_at(target);
    if is_arm64(target, &saved) {
        return false;
    }
    let page = page_near(target);
    if page == 0 {
        return false;
    }
    // where the original goes after its first nine bytes, when it has one of our known shapes
    let on = if let Some(t) = ffwd(target) {
        t
    } else if saved[..9] == FFWD[..9] && saved[9..11] == [0xff, 0x25] {
        let c: [u8; 4] = core::array::from_fn(|k| code_at(target + 11)[k]);
        let at = (target + 15).wrapping_add_signed(i32::from_le_bytes(c) as isize);
        // SAFETY: the jump's own import table slot.
        unsafe { *(at as *const usize) }
    } else {
        0
    };
    let mut jump = jmp_abs(to);
    let mut len = 14;
    // SAFETY: our page of 4096 bytes: the relay at 0, the copy of the original at 64.
    unsafe {
        core::ptr::copy_nonoverlapping(jump.as_ptr(), page as *mut u8, 14);
        if on != 0 {
            let copy = (page + 64) as *mut u8;
            core::ptr::copy_nonoverlapping(saved.as_ptr(), copy, 9);
            core::ptr::copy_nonoverlapping(jmp_abs(on).as_ptr(), copy.add(9), 14);
        }
    }
    if bytes5 {
        let rel = (page as isize - (target + 5) as isize) as i32;
        jump = saved;
        jump[0] = 0xe9;
        jump[1..5].copy_from_slice(&rel.to_le_bytes());
        len = 5;
    }
    *LIVE[i].lock().unwrap_or_else(|e| e.into_inner()) = Live {
        target,
        saved,
        jump,
        len,
        orig: if on != 0 { page + 64 } else { 0 },
    };
    // SAFETY: a function's first bytes, saved above.
    unsafe { write_code(target, &jump[..len]) }
}

/// Puts detour `i`'s bytes back; whether the entry is as it was.
fn unhook(i: usize) -> bool {
    let l = live(i);
    // SAFETY: the bytes `hook` saved.
    l.target != 0
        && unsafe { write_code(l.target, &l.saved[..l.len]) }
        && code_at(l.target) == l.saved
}

// ------------------------------------------------------------------ methods

struct Method<'a> {
    name: &'static str,
    at: usize,
    args: Args,
    /// Where a call puts a new object.
    out: *mut P,
    /// The module that must own the address, if the rules name one.
    owner: &'static str,
    /// Whether an unhooked call must succeed (else its result only has to stay the same).
    works: bool,
    /// The function returns nothing.
    void: bool,
    before: &'a dyn Fn(),
}

impl Method<'_> {
    unsafe fn call(&self, native: bool) -> usize {
        (self.before)();
        // SAFETY: the method's own address and arguments; a returned object is released.
        unsafe {
            let r = if native {
                call_native(self.at, &self.args)
            } else {
                call_x64(self.at, &self.args)
            };
            if !self.out.is_null() && !(*self.out).is_null() {
                drop(IUnknown::from_raw(*self.out));
                *self.out = null_mut();
            }
            // an HRESULT is 32 bits
            if self.void { 0 } else { r as u32 as usize }
        }
    }
}

struct Report {
    text: String,
    pass: bool,
    native: bool,
    off: bool,
}

impl Report {
    fn check(&mut self, what: &str, ok: bool, detail: &str) {
        let line = format!("{} {what} {detail}", if ok { "ok  " } else { "FAIL" });
        step(&line);
        let _ = writeln!(self.text, "{}", line.trim_end());
        self.pass &= ok;
    }

    fn method(&mut self, m: &Method) {
        step(&format!("method {} at {:#x}", m.name, m.at));
        let code = code_at(m.at);
        let own = owner(m.at);
        let bytes: String = code.iter().map(|b| format!("{b:02x}")).collect();
        let at = format!("{:#x} in {own} bytes={bytes}", m.at);
        if self.off {
            let own_address = own == "vmmate_d3d.dll" && ffwd(m.at).is_none();
            self.check(m.name, own_address, &format!("unchanged address {at}"));
            return;
        }
        let x64 = !is_arm64(m.at, &code);
        self.check(m.name, x64, &format!("x64 code at {at}"));
        if !m.owner.is_empty() {
            self.check(m.name, own == m.owner, &format!("owner {}", m.owner));
        }
        if !x64 {
            return;
        }
        let callers: &[bool] = if self.native {
            &[false, true]
        } else {
            &[false]
        };
        // SAFETY: the method's own arguments, throughout.
        let want = unsafe { m.call(false) };
        self.check(
            m.name,
            !m.works || (want as u32 as i32) >= 0,
            &format!("unhooked call {want:#010x}"),
        );
        for bytes5 in [true, false] {
            let n = if bytes5 { 5 } else { 14 };
            HITS.store(0, Ordering::SeqCst);
            let to = on_method as *const () as usize;
            if !hook(METHOD, m.at, to, bytes5) {
                self.check(m.name, false, &format!("{n}-byte jump not written"));
                continue;
            }
            for &native in callers {
                let h = HITS.load(Ordering::SeqCst);
                // SAFETY: as above.
                let r = unsafe { m.call(native) };
                let hit = HITS.load(Ordering::SeqCst) - h;
                self.check(
                    m.name,
                    hit == 1 && r == want,
                    &format!("{n}-byte jump, native={native}: detour calls {hit}, {r:#010x}"),
                );
            }
            let back = unhook(METHOD);
            self.check(m.name, back, &format!("{n}-byte jump removed"));
            for &native in callers {
                let h = HITS.load(Ordering::SeqCst);
                // SAFETY: as above.
                let r = unsafe { m.call(native) };
                self.check(
                    m.name,
                    HITS.load(Ordering::SeqCst) == h && r == want,
                    &format!("after removal, native={native}: {r:#010x}"),
                );
            }
        }
    }
}

/// A method's address in a live interface's vtable (inside an unsafe block).
macro_rules! at {
    ($i:expr, $vt:ty, $($f:tt)+) => {
        slot($i.as_raw(), core::mem::offset_of!($vt, $($f)+))
    };
}

fn method<'a>(name: &'static str, at: usize, a: &[usize]) -> Method<'a> {
    Method {
        name,
        at,
        args: args(a),
        out: null_mut(),
        owner: "",
        works: true,
        void: false,
        before: &|| {},
    }
}

fn addr<T>(t: *const T) -> usize {
    t as usize
}

fn d3d11(r: &mut Report, hwnd: HWND) -> Result<()> {
    let f = export(w!("d3d11.dll"), s!("D3D11CreateDevice"));
    let mut dev: P = null_mut();
    if f == 0 {
        return Err(E_NOINTERFACE.into());
    }
    // SAFETY: D3D11CreateDevice's arguments, then plain COM calls.
    unsafe {
        let a = args(&[0, 1, 0, 0, 0, 0, 7, addr(&raw mut dev)]);
        HRESULT(call_x64(f, &a) as i32).ok()?;
        let dev = ID3D11Device::from_raw(dev);
        let fac: IDXGIFactory2 = dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
        let mut out: P = null_mut();
        let outp = &raw mut out;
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
        let desc1 = DXGI_SWAP_CHAIN_DESC1 {
            Width: 320,
            Height: 240,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: desc.SampleDesc,
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            ..Default::default()
        };
        let (this, d, d0, d1) = (
            addr(fac.as_raw()),
            addr(dev.as_raw()),
            addr(&raw const desc),
            addr(&raw const desc1),
        );
        type F = IDXGIFactory2_Vtbl;
        for (name, at, a, works) in [
            (
                "IDXGIFactory::CreateSwapChain",
                at!(fac, F, base__.base__.CreateSwapChain),
                vec![this, d, d0, addr(outp)],
                true,
            ),
            (
                "IDXGIFactory2::CreateSwapChainForHwnd",
                at!(fac, F, CreateSwapChainForHwnd),
                vec![this, d, hwnd.0 as usize, d1, 0, 0, addr(outp)],
                true,
            ),
            // no CoreWindow here, and composition chains may be refused: only the same answer counts
            (
                "IDXGIFactory2::CreateSwapChainForCoreWindow",
                at!(fac, F, CreateSwapChainForCoreWindow),
                vec![this, d, 0, d1, 0, addr(outp)],
                false,
            ),
            (
                "IDXGIFactory2::CreateSwapChainForComposition",
                at!(fac, F, CreateSwapChainForComposition),
                vec![this, d, d1, 0, addr(outp)],
                false,
            ),
        ] {
            r.method(&Method {
                out: outp,
                owner: "dxgi.dll",
                works,
                ..method(name, at, &a)
            });
        }
        let sc: IDXGISwapChain3 = fac
            .CreateSwapChainForHwnd(&dev, hwnd, &desc1, None, None)?
            .cast()?;
        let this = addr(sc.as_raw());
        let pp = DXGI_PRESENT_PARAMETERS::default();
        let mode = desc.BufferDesc;
        type S = IDXGISwapChain3_Vtbl;
        for m in [
            method(
                "IDXGISwapChain::Present",
                at!(sc, S, base__.base__.base__.Present),
                &[this],
            ),
            method(
                "IDXGISwapChain1::Present1",
                at!(sc, S, base__.base__.Present1),
                &[this, 0, 0, addr(&raw const pp)],
            ),
            method(
                "IDXGISwapChain::ResizeBuffers",
                at!(sc, S, base__.base__.base__.ResizeBuffers),
                &[this, 0, 400, 300],
            ),
            Method {
                works: false,
                ..method(
                    "IDXGISwapChain3::ResizeBuffers1",
                    at!(sc, S, ResizeBuffers1),
                    &[this, 0, 320, 240],
                )
            },
            method(
                "IDXGISwapChain::ResizeTarget",
                at!(sc, S, base__.base__.base__.ResizeTarget),
                &[this, addr(&raw const mode)],
            ),
            method(
                "IDXGISwapChain::SetFullscreenState",
                at!(sc, S, base__.base__.base__.SetFullscreenState),
                &[this],
            ),
        ] {
            r.method(&m);
        }
    }
    Ok(())
}

fn d3d9(r: &mut Report, hwnd: HWND) -> Result<()> {
    let f = export(w!("d3d9.dll"), s!("Direct3DCreate9Ex"));
    if f == 0 {
        return Err(E_NOINTERFACE.into());
    }
    let mut out: P = null_mut();
    let outp = &raw mut out;
    // SAFETY: Direct3DCreate9Ex's arguments, then plain COM calls.
    unsafe {
        HRESULT(call_x64(f, &args(&[D3D_SDK_VERSION as usize, addr(outp)])) as i32).ok()?;
        let d3d = IDirect3D9Ex::from_raw(core::mem::replace(&mut *outp, null_mut()));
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
        let ppp = addr(&raw mut pp);
        let hal = D3DDEVTYPE_HAL.0 as usize;
        let flags = D3DCREATE_HARDWARE_VERTEXPROCESSING as usize;
        let (this, w) = (addr(d3d.as_raw()), hwnd.0 as usize);
        r.method(&Method {
            out: outp,
            ..method(
                "IDirect3D9::CreateDevice",
                at!(d3d, IDirect3D9Ex_Vtbl, base__.CreateDevice),
                &[this, 0, hal, w, flags, ppp, addr(outp)],
            )
        });
        r.method(&Method {
            out: outp,
            ..method(
                "IDirect3D9Ex::CreateDeviceEx",
                at!(d3d, IDirect3D9Ex_Vtbl, CreateDeviceEx),
                &[this, 0, hal, w, flags, ppp, 0, addr(outp)],
            )
        });
        let mut dev: Option<IDirect3DDevice9Ex> = None;
        d3d.CreateDeviceEx(
            0,
            D3DDEVTYPE_HAL,
            hwnd,
            flags as u32,
            &mut *(ppp as *mut D3DPRESENT_PARAMETERS),
            null_mut(),
            &mut dev,
        )?;
        let dev = dev.ok_or(Error::from(E_POINTER))?;
        let this = addr(dev.as_raw());
        type V = IDirect3DDevice9Ex_Vtbl;
        let begin = || {
            let _ = dev.BeginScene();
        };
        r.method(&Method {
            before: &begin,
            ..method(
                "IDirect3DDevice9::EndScene",
                at!(dev, V, base__.EndScene),
                &[this],
            )
        });
        for m in [
            method(
                "IDirect3DDevice9::Present",
                at!(dev, V, base__.Present),
                &[this],
            ),
            method(
                "IDirect3DDevice9Ex::PresentEx",
                at!(dev, V, PresentEx),
                &[this],
            ),
            method(
                "IDirect3DDevice9::Reset",
                at!(dev, V, base__.Reset),
                &[this, ppp],
            ),
            method(
                "IDirect3DDevice9Ex::ResetEx",
                at!(dev, V, ResetEx),
                &[this, ppp, 0],
            ),
        ] {
            r.method(&m);
        }
        let sc = dev.GetSwapChain(0)?;
        r.method(&method(
            "IDirect3DSwapChain9::Present",
            at!(sc, IDirect3DSwapChain9_Vtbl, Present),
            &[addr(sc.as_raw())],
        ));
    }
    Ok(())
}

fn d3d12(r: &mut Report) -> Result<()> {
    let f = export(w!("d3d12.dll"), s!("D3D12CreateDevice"));
    if f == 0 {
        return Err(E_NOINTERFACE.into());
    }
    let mut dev: P = null_mut();
    let iid = ID3D12Device::IID;
    // SAFETY: D3D12CreateDevice's arguments, then plain COM calls.
    unsafe {
        let a = args(&[0, 0xb000, addr(&raw const iid), addr(&raw mut dev)]);
        HRESULT(call_x64(f, &a) as i32).ok()?;
        let dev = ID3D12Device::from_raw(dev);
        let kind = D3D12_COMMAND_LIST_TYPE_DIRECT;
        let q: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: kind,
            ..Default::default()
        })?;
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(kind)?;
        let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, kind, &alloc, None)?;
        list.Close()?;
        let lists = [list.as_raw()];
        r.method(&Method {
            void: true,
            ..method(
                "ID3D12CommandQueue::ExecuteCommandLists",
                at!(q, ID3D12CommandQueue_Vtbl, ExecuteCommandLists),
                &[addr(q.as_raw()), 1, addr(lists.as_ptr())],
            )
        });
        // the lists are done before their objects go
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        q.Signal(&fence, 1)?;
        for _ in 0..500 {
            if fence.GetCompletedValue() >= 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        r.check(
            "ID3D12CommandQueue::ExecuteCommandLists",
            fence.GetCompletedValue() >= 1,
            "the queue finished",
        );
    }
    Ok(())
}

// ------------------------------------------------------------------ loader

/// The DLL under test (lower case) and its creation function's address.
static DLL: Mutex<String> = Mutex::new(String::new());
static CREATE: AtomicUsize = AtomicUsize::new(0);
/// Loads of the DLL each loader detour saw.
static SAW: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
/// The detour is on LoadLibraryExW, not LdrLoadDll.
static EXW: AtomicU32 = AtomicU32::new(0);
/// The first detour creates an object itself instead of hooking the creation function.
static CREATES: AtomicU32 = AtomicU32::new(0);

/// The file name a loader call asks for.
unsafe fn asked(a: &Args) -> String {
    // SAFETY: LoadLibraryExW's name, or LdrLoadDll's UNICODE_STRING.
    let s = unsafe {
        if EXW.load(Ordering::Relaxed) != 0 {
            let p = a[0] as *const u16;
            let n = (0..).take_while(|&i| *p.add(i) != 0).count();
            core::slice::from_raw_parts(p, n)
        } else {
            let n = &*(a[2] as *const UNICODE_STRING);
            core::slice::from_raw_parts(n.Buffer.0, usize::from(n.Length / 2))
        }
    };
    let n = base_name(s);
    if n.contains('.') { n } else { n + ".dll" }
}

fn saw(i: usize, a: &Args) -> usize {
    // SAFETY: the loader function's own arguments.
    unsafe {
        let ours = asked(a) == *DLL.lock().unwrap_or_else(|e| e.into_inner());
        let r = call_original(i, a);
        if ours {
            let n = SAW[i].fetch_add(1, Ordering::SeqCst);
            step(&format!("the loader detour {i} saw the load ({n} before)"));
            if i == LOADER && n == 0 {
                if CREATES.load(Ordering::Relaxed) != 0 {
                    let ok = create(false);
                    step(&format!("created an object inside the detour: {ok}"));
                } else {
                    let at = CREATE.load(Ordering::SeqCst);
                    hook(METHOD, at, on_method as *const () as usize, true);
                }
            }
        }
        r
    }
}

detour!(on_load, |a| saw(LOADER, a));
detour!(on_load2, |a| saw(LOADER2, a));

/// One object through the DLL's creation function, released at once.
fn create(native: bool) -> bool {
    let at = CREATE.load(Ordering::SeqCst);
    let dll = DLL.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut out: P = null_mut();
    let outp = addr(&raw mut out);
    let (fac, dev12) = (IDXGIFactory1::IID, ID3D12Device::IID);
    let a = match dll.as_str() {
        "d3d9.dll" => args(&[D3D_SDK_VERSION as usize]),
        "dxgi.dll" => args(&[addr(&raw const fac), outp]),
        "d3d12.dll" => args(&[0, 0xb000, addr(&raw const dev12), outp]),
        _ => args(&[0, 1, 0, 0, 0, 0, 7, outp]),
    };
    // SAFETY: the creation function's arguments; the object is ours to release.
    unsafe {
        let r = if native {
            call_native(at, &a)
        } else {
            call_x64(at, &a)
        };
        if dll == "d3d9.dll" {
            out = r as P;
        }
        let ok = !out.is_null() && (dll == "d3d9.dll" || (r as u32 as i32) >= 0);
        if !out.is_null() {
            drop(IUnknown::from_raw(out));
        }
        ok
    }
}

fn loader(r: &mut Report, a: &[String]) {
    let has = |w: &str| a.iter().any(|x| x == w);
    let (dll, name) = match a.first().map(String::as_str) {
        Some("d3d9") => ("d3d9.dll", s!("Direct3DCreate9")),
        Some("dxgi") => ("dxgi.dll", s!("CreateDXGIFactory1")),
        Some("d3d11") => ("d3d11.dll", s!("D3D11CreateDevice")),
        Some("d3d12") => ("d3d12.dll", s!("D3D12CreateDevice")),
        _ => return r.check("loader", false, "which DLL? d3d9, dxgi, d3d11 or d3d12"),
    };
    *DLL.lock().unwrap_or_else(|e| e.into_inner()) = dll.to_string();
    EXW.store(u32::from(has("exw")), Ordering::Relaxed);
    CREATES.store(u32::from(has("creates")), Ordering::Relaxed);
    let native = r.native;
    let entry = if has("exw") {
        export(w!("kernelbase.dll"), s!("LoadLibraryExW"))
    } else {
        export(w!("ntdll.dll"), s!("LdrLoadDll"))
    };
    let behind = ffwd(entry).unwrap_or(0);
    let path: Vec<u16> = format!("C:\\windows\\system32\\{dll}\0")
        .encode_utf16()
        .collect();
    if !hook(LOADER, entry, on_load as *const () as usize, false) {
        return r.check("loader", false, "the loader function was not hooked");
    }
    // Past the detour: the function behind the thunk, which native code calls directly, or else the
    // detour's copy of the original.
    let bytes = ((path.len() - 1) * 2) as u16;
    let uname = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes + 2,
        Buffer: PWSTR(path.as_ptr().cast_mut()),
    };
    let mut m = 0usize;
    // SAFETY: LoadLibraryExW's or LdrLoadDll's arguments.
    unsafe {
        let a = if has("exw") {
            args(&[path.as_ptr() as usize])
        } else {
            args(&[0, 0, addr(&raw const uname), addr(&raw mut m)])
        };
        let v = if native && behind != 0 {
            call_native(behind, &a)
        } else {
            call_original(LOADER, &a)
        };
        if has("exw") {
            m = v;
        }
    }
    // SAFETY: the module just loaded.
    let at = unsafe { GetProcAddress(HMODULE(m as P), name) }.map_or(0, |p| p as usize);
    CREATE.store(at, Ordering::SeqCst);
    let early = SAW[LOADER].load(Ordering::SeqCst);
    r.check(
        "loader",
        m != 0 && at != 0 && owner(at) == dll,
        &format!("{dll} loaded past the detour (which saw {early}), its export at {at:#x}"),
    );
    if at == 0 {
        return;
    }
    if early != 0 {
        // the hook on the creation function came too early to prove anything: start over
        r.check("loader", false, "the load reached the detour after all");
        return;
    }

    let made = if has("threads") {
        std::thread::scope(|s| {
            let t: Vec<_> = (0..8)
                .map(|i| s.spawn(move || create(native && i % 2 == 0)))
                .collect();
            t.into_iter().all(|t| t.join().unwrap_or(false))
        })
    } else {
        create(native)
    };
    let calls = if has("threads") { 8 } else { 1 };
    let saw = SAW[LOADER].load(Ordering::SeqCst);
    let hits = HITS.load(Ordering::SeqCst);
    let want = u32::from(!r.off);
    r.check("loader", made, "objects created");
    r.check(
        "loader",
        saw == want,
        &format!("the detour saw {saw} load(s) before the first object, wanted {want}"),
    );
    if CREATES.load(Ordering::Relaxed) == 0 {
        // (a thread already past the creation function's first bytes when the hook went in cannot
        // go through it: with threads, one call or more)
        let ok = if r.off {
            hits == 0
        } else {
            (1..=calls).contains(&hits)
        };
        r.check(
            "loader",
            ok,
            &format!("{hits} of {calls} first call(s) went through its new hook"),
        );
    }
    // once per detour
    let made = create(false) && (!native || create(true));
    let again = SAW[LOADER].load(Ordering::SeqCst);
    r.check(
        "loader",
        made && again == saw,
        "later objects, no further load",
    );
    // a new detour on the same function
    if !r.off && CREATES.load(Ordering::Relaxed) == 0 {
        r.check("loader", unhook(METHOD), "creation hook removed");
    }
    r.check("loader", unhook(LOADER), "loader hook removed");
    let made = create(false);
    r.check(
        "loader",
        made && SAW[LOADER].load(Ordering::SeqCst) == saw,
        "an object without detours",
    );
    let hooked = hook(LOADER2, entry, on_load2 as *const () as usize, true);
    let made = create(native) && create(false);
    let saw = SAW[LOADER2].load(Ordering::SeqCst);
    r.check(
        "loader",
        hooked && made && saw == want,
        &format!("a second detour (5-byte) saw {saw} load(s), wanted {want}"),
    );
    r.check("loader", unhook(LOADER2), "second loader hook removed");
}

pub(super) fn run(mode: &str, a: &[String]) -> i32 {
    let off = std::env::var("VMMATE_D3D_HOTPATCH").is_ok_and(|v| v == "0");
    let native = find_native();
    let mut r = Report {
        text: format!(
            "# hook-test {mode} {} off={off} native={native}\n",
            a.join(" ")
        ),
        pass: true,
        native,
        off,
    };
    if !native && !a.iter().any(|x| x == "nonative") {
        r.check(
            "hookcall.dll",
            false,
            "missing, or not ARM64EC: no native caller",
        );
    }
    if mode == "loader" {
        loader(&mut r, a);
    } else {
        let hwnd = window();
        let api = a.first().map_or("", String::as_str);
        let res = match api {
            "d3d11" => d3d11(&mut r, hwnd),
            "d3d9" => d3d9(&mut r, hwnd),
            "d3d12" => d3d12(&mut r),
            _ => Err(E_INVALIDARG.into()),
        };
        if let Err(e) = res {
            r.check(api, false, &format!("set-up failed: {:#010x}", e.code().0));
        }
    }
    let _ = writeln!(r.text, "RESULT {}", if r.pass { "PASS" } else { "FAIL" });
    let _ = std::fs::create_dir_all("C:\\vmmate");
    let _ = std::fs::write("C:\\vmmate\\hook-test.txt", &r.text);
    print!("{}", r.text);
    i32::from(!r.pass)
}
