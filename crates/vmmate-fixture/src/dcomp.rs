//! `--dcomp`: Windows.UI.Composition the way Paint.NET 5 uses it (crates/vmmate-dcomp, engine lane
//! patch dxgi-composition-swapchain; docs/designs/composition.md).
//!
//! A CompositorController's Compositor; a D3D11 device (Wine's d3d11) and a composition swap chain
//! twice the size of the visual (Paint.NET's pooled chains), cleared green and presented *before*
//! it is attached; its surface in a surface brush (Stretch None, alignment 0/0) on a sprite visual
//! at (40, 30) of 200 x 120 that is the root of a DesktopWindowTarget of this window; Commit.
//! Then a second swap chain, cleared red and presented, swapped into the brush and committed
//! (Paint.NET's resize path). The window's pixels are read back after each step (GDI).
//! Also: a second target on the same window fails with DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED,
//! a visual cannot become its own child, and a NaN size is accepted (shows nothing); a visual of
//! another compositor is refused as a child or root, two threads' cross inserts never both
//! succeed (a cycle), and a 100,000-deep tree releases without overflowing the stack.
//! Prints `dcomp: ...` lines; exit 0 = all checks passed, 2 = no composition (Wine's stub:
//! CLASS_E_CLASSNOTAVAILABLE or E_NOTIMPL), 1 = wrong.

use std::ffi::c_void;
use std::ptr::null_mut;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{s, w};
use windows_core::Interface;

type Hr = i32;
type P = *mut c_void;

const fn guid(v: u128) -> [u8; 16] {
    let d1 = ((v >> 96) as u32).to_le_bytes();
    let d2 = ((v >> 80) as u16).to_le_bytes();
    let d3 = ((v >> 64) as u16).to_le_bytes();
    let d4 = (v as u64).to_be_bytes();
    [
        d1[0], d1[1], d1[2], d1[3], d2[0], d2[1], d3[0], d3[1], d4[0], d4[1], d4[2], d4[3], d4[4],
        d4[5], d4[6], d4[7],
    ]
}

const IID_ACTIVATION_FACTORY: [u8; 16] = guid(0x00000035_0000_0000_c000_000000000046);
const IID_CONTROLLER: [u8; 16] = guid(0x2d75f35a_70a7_4395_ba2d_cef0b18399f9);
const IID_INTEROP: [u8; 16] = guid(0x25297d5c_3ad4_4c9c_b5cf_e36a38512330);
const IID_DESKTOP_INTEROP: [u8; 16] = guid(0x29e691fa_4567_4dca_b319_d0f207eb6807);
const IID_SURFACE_BRUSH: [u8; 16] = guid(0xad016d79_1e4c_4c0d_9c29_83338c87c162);
const IID_BRUSH: [u8; 16] = guid(0xab0d7608_30c0_40e9_b568_b60a6bd1fb46);
const IID_TARGET: [u8; 16] = guid(0xa1bea8ba_d726_4663_8129_6b5e7927ffa6);
const IID_VISUAL: [u8; 16] = guid(0x117e202d_a859_4c89_873b_c2aa566788e3);
const IID_CONTAINER: [u8; 16] = guid(0x02f6bc74_ed20_4773_afe6_d49b4a93db32);
const IID_COLLECTION: [u8; 16] = guid(0x8b745505_fd3e_4a98_84a8_e949468c6bcb);
const ALREADY_COMPOSED: Hr = 0x8898_0800_u32 as Hr;
const E_INVALIDARG: Hr = 0x8007_0057_u32 as Hr;
const CLASS_E_CLASSNOTAVAILABLE: Hr = 0x8004_0111_u32 as Hr;
const REGDB_E_CLASSNOTREG: Hr = 0x8004_0154_u32 as Hr;
const E_NOTIMPL: Hr = 0x8000_4001_u32 as Hr;

#[repr(C)]
#[derive(Clone, Copy)]
struct V2 {
    x: f32,
    y: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V3 {
    x: f32,
    y: f32,
    z: f32,
}

/// Slot `i` of `p`'s vtable as `F`.
///
/// # Safety
/// `p` is a live COM pointer whose vtable has a slot `i` of type `F`.
unsafe fn slot<F: Copy>(p: P, i: usize) -> F {
    // SAFETY: the caller's contract.
    unsafe { std::mem::transmute_copy(&*(*(p as *const *const usize)).add(i)) }
}

/// QueryInterface.
///
/// # Safety
/// `p` is a live COM pointer.
unsafe fn qi(p: P, iid: &[u8; 16]) -> Option<P> {
    let mut out = null_mut();
    // SAFETY: slot 0 is QueryInterface.
    let hr = unsafe {
        slot::<unsafe extern "system" fn(P, *const [u8; 16], *mut P) -> Hr>(p, 0)(p, iid, &mut out)
    };
    (hr >= 0 && !out.is_null()).then_some(out)
}

/// Release.
///
/// # Safety
/// `p` is a live COM pointer owned by the caller.
unsafe fn release(p: P) {
    // SAFETY: slot 2 is Release.
    unsafe { slot::<unsafe extern "system" fn(P) -> u32>(p, 2)(p) };
}

/// A method returning an interface pointer: `(this, out)` at slot `i`.
///
/// # Safety
/// `p` is a live COM pointer whose slot `i` has that shape.
unsafe fn out(p: P, i: usize) -> (Hr, P) {
    let mut o = null_mut();
    // SAFETY: the caller's contract.
    let hr = unsafe { slot::<unsafe extern "system" fn(P, *mut P) -> Hr>(p, i)(p, &mut o) };
    (hr, o)
}

/// A method taking one pointer: `(this, arg)` at slot `i`.
///
/// # Safety
/// `p` is a live COM pointer whose slot `i` has that shape.
unsafe fn put_ptr(p: P, i: usize, a: P) -> Hr {
    // SAFETY: the caller's contract.
    unsafe { slot::<unsafe extern "system" fn(P, P) -> Hr>(p, i)(p, a) }
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: the default procedure.
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn pump(ms: u64) {
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    let mut msg = MSG::default();
    while std::time::Instant::now() < end {
        // SAFETY: a plain message loop of this thread.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The window's pixel at (x, y) as 0xRRGGBB (GDI), or None (CLR_INVALID).
fn pixel(h: HWND, x: i32, y: i32) -> Option<u32> {
    // SAFETY: the window is this process's; the DC is released.
    unsafe {
        let dc = GetDC(Some(h));
        let c = GetPixel(dc, x, y).0;
        ReleaseDC(Some(h), dc);
        (c != 0xffff_ffff).then_some(((c & 0xff) << 16) | (c & 0xff00) | ((c >> 16) & 0xff))
    }
}

/// A new container visual of `comp`: (IVisual, its IVisualCollection), or None.
///
/// # Safety
/// `comp` is a live ICompositor.
unsafe fn container(comp: P) -> Option<(P, P)> {
    // SAFETY: the caller's contract; slot 9 is CreateContainerVisual, IContainerVisual 6 Children.
    unsafe {
        let (hr, cont) = out(comp, 9);
        if hr < 0 || cont.is_null() {
            return None;
        }
        let vis = qi(cont, &IID_VISUAL);
        let cv = qi(cont, &IID_CONTAINER);
        release(cont);
        let (vis, cv) = (vis?, cv?);
        let (_, coll) = out(cv, 6);
        release(cv);
        if coll.is_null() {
            release(vis);
            return None;
        }
        let c = qi(coll, &IID_COLLECTION);
        release(coll);
        Some((vis, c?))
    }
}

/// The visual tree's hostile cases (vmmate-dcomp review): a visual of another compositor as a
/// child or a target root (E_INVALIDARG), two threads inserting two visuals into each other at
/// once (never both: that is a cycle), and a 100,000-deep tree built bottom-up and released
/// (no stack overflow: the release is iterative). Problems go to `errs`.
///
/// # Safety
/// `comp` and `comp2` are live ICompositors of two controllers; `target` a live
/// ICompositionTarget of `comp`.
unsafe fn tree_checks(comp: P, comp2: P, target: P, errs: &mut Vec<String>) {
    // SAFETY: the caller's contract; collection slots: 9 InsertAtTop, 11 Remove.
    unsafe {
        let (Some((a, ac)), Some((b, bc)), Some((f, fc))) =
            (container(comp), container(comp), container(comp2))
        else {
            errs.push("no container visuals".into());
            return;
        };
        let hr = put_ptr(ac, 9, f);
        if hr != E_INVALIDARG {
            errs.push(format!(
                "another compositor's child {:#x}, want E_INVALIDARG",
                hr as u32
            ));
        }
        let hr = put_ptr(target, 7, f); // put_Root
        if hr != E_INVALIDARG {
            errs.push(format!(
                "another compositor's root {:#x}, want E_INVALIDARG",
                hr as u32
            ));
        }
        // cross inserts from two threads, released together each round
        let (pa, pb, pac, pbc) = (a as usize, b as usize, ac as usize, bc as usize);
        let rounds = 2000;
        let bar = std::sync::Arc::new(std::sync::Barrier::new(2));
        let b2 = bar.clone();
        let t = std::thread::spawn(move || {
            let mut won = Vec::with_capacity(rounds);
            for _ in 0..rounds {
                b2.wait();
                let ok = put_ptr(pbc as P, 9, pa as P) >= 0; // A into B
                b2.wait();
                won.push(ok);
                b2.wait();
                if ok {
                    put_ptr(pbc as P, 11, pa as P);
                }
                b2.wait();
            }
            won
        });
        let mut both = 0;
        let mut mine = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            bar.wait();
            let ok = put_ptr(pac as P, 9, pb as P) >= 0; // B into A
            bar.wait();
            mine.push(ok);
            bar.wait();
            if ok {
                put_ptr(pac as P, 11, pb as P);
            }
            bar.wait();
        }
        let theirs = t.join().unwrap_or_default();
        for (x, y) in mine.iter().zip(&theirs) {
            both += usize::from(*x && *y);
        }
        if both > 0 {
            errs.push(format!(
                "{both} of {rounds} cross inserts both succeeded (a cycle)"
            ));
        }
        for p in [a, ac, b, bc, f, fc] {
            release(p);
        }
        // a deep tree built bottom-up (each new container takes the previous one as its child:
        // every insert's ancestor walk is one step), then released from the top
        let Some((mut top, mut topc)) = container(comp) else {
            errs.push("no container visual".into());
            return;
        };
        let mut depth = 1;
        for _ in 1..100_000 {
            let Some((v, c)) = container(comp) else { break };
            let hr = put_ptr(c, 9, top);
            release(top);
            release(topc);
            (top, topc) = (v, c);
            if hr < 0 {
                errs.push(format!("deep insert {depth} {:#x}", hr as u32));
                break;
            }
            depth += 1;
        }
        release(topc);
        release(top); // the whole tree goes here
        println!(
            "dcomp: tree checks: {rounds} cross-insert rounds, {both} both; {depth}-deep tree released"
        );
    }
}

/// A composition swap chain of `w` x `h`, cleared to `rgba` and presented.
fn chain(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    w: u32,
    h: u32,
    rgba: [f32; 4],
) -> Result<IDXGISwapChain1, String> {
    let dxgi: IDXGIDevice = dev.cast().map_err(|e| format!("IDXGIDevice {e}"))?;
    // SAFETY: plain DXGI calls on live objects.
    unsafe {
        let adapter = dxgi.GetAdapter().map_err(|e| format!("GetAdapter {e}"))?;
        let factory: IDXGIFactory2 = adapter.GetParent().map_err(|e| format!("factory {e}"))?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        let sc = factory
            .CreateSwapChainForComposition(dev, &desc, None)
            .map_err(|e| format!("CreateSwapChainForComposition {:#x}", e.code().0 as u32))?;
        let tex: ID3D11Texture2D = sc.GetBuffer(0).map_err(|e| format!("GetBuffer {e}"))?;
        let mut rtv = None;
        dev.CreateRenderTargetView(&tex, None, Some(&mut rtv))
            .map_err(|e| format!("rtv {e}"))?;
        ctx.ClearRenderTargetView(rtv.as_ref().ok_or("rtv")?, &rgba);
        ctx.Flush();
        let hr = sc.Present(0, DXGI_PRESENT(0));
        if hr.is_err() {
            return Err(format!("Present {:#x}", hr.0 as u32));
        }
        Ok(sc)
    }
}

/// A setting: argument `NAME=value` after `--dcomp` (launch passes no environment), else the
/// environment variable NAME.
fn opt(name: &str) -> Option<String> {
    let pre = format!("{name}=");
    std::env::args()
        .find_map(|a| a.strip_prefix(&pre).map(str::to_string))
        .or_else(|| std::env::var(name).ok())
}

/// How long each committed state stays up (DCOMP_HOLD_MS, for screenshots; default 400 ms).
fn hold_ms() -> u64 {
    opt("DCOMP_HOLD_MS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(400)
        .min(60_000)
}

pub fn run() -> i32 {
    match run_inner() {
        Ok(()) => {
            println!("dcomp: ok");
            0
        }
        Err((code, msg)) => {
            println!("dcomp: {msg}");
            code
        }
    }
}

fn run_inner() -> Result<(), (i32, String)> {
    let bad = |m: String| (1, m);
    // SAFETY: Win32/WinRT calls; every COM pointer is checked before use, vtable slots are the
    // documented layouts (IInspectable = 6 slots, then the interface's methods in order).
    unsafe {
        let combase = LoadLibraryW(w!("combase.dll")).map_err(|_| (2, "no combase".to_string()))?;
        let (Some(ri), Some(cs), Some(gf)) = (
            GetProcAddress(combase, s!("RoInitialize")),
            GetProcAddress(combase, s!("WindowsCreateString")),
            GetProcAddress(combase, s!("RoGetActivationFactory")),
        ) else {
            return Err((2, "no WinRT exports".into()));
        };
        let ri: unsafe extern "system" fn(i32) -> Hr = std::mem::transmute(ri);
        let cs: unsafe extern "system" fn(*const u16, u32, *mut P) -> Hr = std::mem::transmute(cs);
        let gf: unsafe extern "system" fn(P, *const [u8; 16], *mut P) -> Hr =
            std::mem::transmute(gf);
        ri(0); // single-threaded: a UI thread, as Paint.NET's
        let name: Vec<u16> = "Windows.UI.Composition.Core.CompositorController"
            .encode_utf16()
            .collect();
        let mut hs = null_mut();
        if cs(name.as_ptr(), name.len() as u32, &mut hs) < 0 {
            return Err((2, "WindowsCreateString".into()));
        }
        let mut factory = null_mut();
        let hr = gf(hs, &IID_ACTIVATION_FACTORY, &mut factory);
        if hr < 0 || factory.is_null() {
            let code = if [CLASS_E_CLASSNOTAVAILABLE, REGDB_E_CLASSNOTREG, E_NOTIMPL].contains(&hr)
            {
                2
            } else {
                1
            };
            return Err((code, format!("activation {:#x}", hr as u32)));
        }
        let (hr, insp) = out(factory, 6); // IActivationFactory::ActivateInstance
        if hr < 0 {
            return Err(bad(format!("ActivateInstance {:#x}", hr as u32)));
        }
        let ctl =
            qi(insp, &IID_CONTROLLER).ok_or_else(|| bad("no ICompositorController".into()))?;
        let (hr, comp) = out(ctl, 6);
        if hr < 0 || comp.is_null() {
            return Err(bad(format!("Compositor {:#x}", hr as u32)));
        }
        let interop = qi(comp, &IID_INTEROP).ok_or_else(|| bad("no ICompositorInterop".into()))?;
        let desk = qi(comp, &IID_DESKTOP_INTEROP)
            .ok_or_else(|| bad("no ICompositorDesktopInterop".into()))?;

        // the window
        let inst = GetModuleHandleW(None).map_err(|e| bad(format!("module {e}")))?;
        let cls = w!("VmmFixtureDcomp");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: cls,
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH((5 + 1) as *mut c_void), // COLOR_WINDOW + 1
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls,
            w!("dcomp fixture"),
            WS_POPUP | WS_VISIBLE,
            100,
            100,
            320,
            200,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .map_err(|e| bad(format!("window {e}")))?;
        pump(200);
        let outside0 = pixel(hwnd, 10, 10);

        // D3D11 (Wine's) and the first chain, presented before it is shown anywhere
        let mut dev = None;
        let mut ctx = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .map_err(|e| bad(format!("D3D11CreateDevice {e}")))?;
        let (dev, ctx) = (
            dev.ok_or_else(|| bad("no device".into()))?,
            ctx.ok_or_else(|| bad("no context".into()))?,
        );
        let green = chain(&dev, &ctx, 400, 240, [0.0, 1.0, 0.0, 1.0]).map_err(|m| {
            let code = if m.contains("0x80004001") { 2 } else { 1 };
            (code, m)
        })?;

        // surface -> brush -> sprite -> target root, then Commit
        type SurfaceFor = unsafe extern "system" fn(P, P, *mut P) -> Hr;
        let mut surface = null_mut();
        let hr = slot::<SurfaceFor>(interop, 4)(interop, green.as_raw(), &mut surface);
        if hr < 0 {
            return Err(bad(format!(
                "CreateCompositionSurfaceForSwapChain {:#x}",
                hr as u32
            )));
        }
        let mut brush = null_mut();
        let hr = slot::<SurfaceFor>(comp, 24)(comp, surface, &mut brush); // CreateSurfaceBrushWithSurface
        if hr < 0 {
            return Err(bad(format!("CreateSurfaceBrush {:#x}", hr as u32)));
        }
        let sb = qi(brush, &IID_SURFACE_BRUSH)
            .ok_or_else(|| bad("no ICompositionSurfaceBrush".into()))?;
        slot::<unsafe extern "system" fn(P, i32) -> Hr>(sb, 11)(sb, 0); // Stretch None
        slot::<unsafe extern "system" fn(P, f32) -> Hr>(sb, 9)(sb, 0.0); // HorizontalAlignmentRatio
        slot::<unsafe extern "system" fn(P, f32) -> Hr>(sb, 15)(sb, 0.0); // VerticalAlignmentRatio
        let (hr, sprite) = out(comp, 22); // CreateSpriteVisual
        if hr < 0 {
            return Err(bad(format!("CreateSpriteVisual {:#x}", hr as u32)));
        }
        let vis = qi(sprite, &IID_VISUAL).ok_or_else(|| bad("no IVisual".into()))?;
        // DCOMP_OFFSET=x,y: the visual's offset in the window (default 40,30; 0,0 is Paint.NET's)
        let (ox, oy) = opt("DCOMP_OFFSET")
            .and_then(|v| {
                let (x, y) = v.split_once(',')?;
                Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
            })
            .unwrap_or((40.0f32, 30.0f32));
        slot::<unsafe extern "system" fn(P, V2) -> Hr>(vis, 36)(vis, V2 { x: 200.0, y: 120.0 }); // Size
        slot::<unsafe extern "system" fn(P, V3) -> Hr>(vis, 21)(
            vis,
            V3 {
                x: ox,
                y: oy,
                z: 0.0,
            },
        ); // Offset
        let ib = qi(brush, &IID_BRUSH).ok_or_else(|| bad("no ICompositionBrush".into()))?;
        let hr = put_ptr(sprite, 7, ib); // ISpriteVisual::put_Brush
        if hr < 0 {
            return Err(bad(format!("put_Brush {:#x}", hr as u32)));
        }
        type CreateTarget = unsafe extern "system" fn(P, HWND, i32, *mut P) -> Hr;
        let mut dwt = null_mut();
        let hr = slot::<CreateTarget>(desk, 3)(desk, hwnd, 0, &mut dwt);
        if hr < 0 {
            return Err(bad(format!("CreateDesktopWindowTarget {:#x}", hr as u32)));
        }
        let mut dwt2 = null_mut();
        let hr2 = slot::<CreateTarget>(desk, 3)(desk, hwnd, 0, &mut dwt2);
        let target = qi(dwt, &IID_TARGET).ok_or_else(|| bad("no ICompositionTarget".into()))?;
        let hr = put_ptr(target, 7, vis); // put_Root
        if hr < 0 {
            return Err(bad(format!("put_Root {:#x}", hr as u32)));
        }
        let commit = |c: P| slot::<unsafe extern "system" fn(P) -> Hr>(c, 7)(c);
        let hr = commit(ctl);
        pump(hold_ms());
        let (in1, out1) = (pixel(hwnd, 140, 90), pixel(hwnd, 10, 10));
        println!(
            "dcomp: commit {:#x} first chain inside {:06x?} outside {:06x?} (before {:06x?}); second target {:#x}",
            hr as u32, in1, out1, outside0, hr2 as u32
        );

        // the brush swap (a new pooled chain, presented first), then Commit
        let red = chain(&dev, &ctx, 300, 200, [1.0, 0.0, 0.0, 1.0]).map_err(bad)?;
        let mut surface2 = null_mut();
        let hr = slot::<SurfaceFor>(interop, 4)(interop, red.as_raw(), &mut surface2);
        if hr < 0 {
            return Err(bad(format!("second surface {:#x}", hr as u32)));
        }
        put_ptr(sb, 13, surface2); // put_Surface
        commit(ctl);
        pump(hold_ms());
        let in2 = pixel(hwnd, 140, 90);
        println!("dcomp: after the swap inside {in2:06x?}");

        // hostile: a visual inside itself, a NaN size
        let (_, cont) = out(comp, 9); // CreateContainerVisual
        let cv = qi(cont, &IID_CONTAINER).ok_or_else(|| bad("no IContainerVisual".into()))?;
        let (_, coll) = out(cv, 6); // Children
        let coll = qi(coll, &IID_COLLECTION).ok_or_else(|| bad("no IVisualCollection".into()))?;
        let cvis = qi(cont, &IID_VISUAL).ok_or_else(|| bad("no IVisual (container)".into()))?;
        let self_child = put_ptr(coll, 9, cvis); // InsertAtTop(itself)
        let nan = slot::<unsafe extern "system" fn(P, V2) -> Hr>(vis, 36)(
            vis,
            V2 {
                x: f32::NAN,
                y: 1.0,
            },
        );
        commit(ctl);
        println!(
            "dcomp: self child {:#x}, NaN size {:#x}",
            self_child as u32, nan as u32
        );
        let mut errs = vec![];
        // a second controller's compositor for the cross-compositor checks
        let (hr, insp2) = out(factory, 6);
        let ctl2 = if hr >= 0 {
            qi(insp2, &IID_CONTROLLER)
        } else {
            None
        };
        match ctl2 {
            Some(ctl2) => {
                let (_, comp2) = out(ctl2, 6);
                if comp2.is_null() {
                    errs.push("no second compositor".into());
                } else {
                    tree_checks(comp, comp2, target, &mut errs);
                    release(comp2);
                }
                release(ctl2);
            }
            None => errs.push(format!("second controller {:#x}", hr as u32)),
        }
        if !insp2.is_null() {
            release(insp2);
        }

        for p in [
            cvis, coll, cv, cont, target, ib, vis, sprite, sb, brush, surface2, surface, dwt, desk,
            interop, comp, ctl, insp, factory,
        ] {
            if !p.is_null() {
                release(p);
            }
        }
        if !dwt2.is_null() {
            release(dwt2);
        }
        let _ = DestroyWindow(hwnd);

        if hr2 != ALREADY_COMPOSED {
            errs.push(format!(
                "second target {:#x}, want {ALREADY_COMPOSED:#x}",
                hr2 as u32
            ));
        }
        if self_child != E_INVALIDARG {
            errs.push(format!("self child {:#x}", self_child as u32));
        }
        if nan < 0 {
            errs.push("NaN size refused".into());
        }
        // GDI read-back of a GL-presented window is not available everywhere: unknown pixels are
        // reported (the e2e screenshot checks them), wrong ones fail
        // DCOMP_PIXELS=0: the chains present into the window's frame (vmmate's Direct3D), which GDI
        // does not read; the e2e checks the frame instead
        let pixels = opt("DCOMP_PIXELS").is_none_or(|v| v != "0");
        let (in1, in2, out1) = if pixels {
            (in1, in2, out1)
        } else {
            (None, None, None)
        };
        if in1.is_some_and(|c| c != 0x00ff00) {
            errs.push(format!("first chain shows {in1:06x?}, want 00ff00"));
        }
        if in2.is_some_and(|c| c != 0xff0000) {
            errs.push(format!("second chain shows {in2:06x?}, want ff0000"));
        }
        if out1.is_some_and(|c| c == 0x00ff00) {
            errs.push("green outside the visual".into());
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(bad(errs.join("; ")))
        }
    }
}
