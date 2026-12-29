//! `--ddraw-draw`: DirectDraw 7 + Direct3D 7 the way Blitz3D games use them, on window
//! "vmmate ddraw draw" (e2e `ddraw-draw` checks the pixels): a windowed primary with a
//! clipper, an offscreen 3D back buffer with an attached Z buffer and a Direct3D 7 device on
//! it, cleared blue every frame, one quadrant per path:
//! - top-left: a pre-transformed (XYZRHW | DIFFUSE) red quad, DrawPrimitive;
//! - top-right: a 2x2 texture surface (green, yellow / magenta, white) filled through Lock,
//!   point-sampled by the fixed function (XYZRHW | TEX1);
//! - bottom-left: Blt with DDBLT_COLORFILL, orange;
//! - bottom-right: BltFast with DDBLTFAST_SRCCOLORKEY of an offscreen surface whose left half
//!   is cyan and right half the key colour (the blue clear shows through);
//!
//! then the back buffer is Blt to the primary at the window's client rect (screen
//! coordinates). DirectDraw is called through raw vtables (no headers for D3D7 in windows-rs).
//! `C:\vmmate\ddraw.txt` gets the step results.

use std::ffi::c_void;
use std::ptr::null_mut;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

type P = *mut c_void;

const IID_DD7: GUID = GUID::from_u128(0x15e65ec0_3b9c_11d2_b92f_00609797ea5b);
const IID_D3D7: GUID = GUID::from_u128(0xf5049e77_4861_11d2_a407_00a0c90629a8);
const IID_HAL: GUID = GUID::from_u128(0x84e63de0_46aa_11cf_816f_0000c020156e);

/// Method `slot` of COM object `p` as a function of type `F`.
unsafe fn m<F: Copy>(p: P, slot: usize) -> F {
    // SAFETY: `p` is a COM object whose vtable has `slot`; F is its signature.
    unsafe { std::mem::transmute_copy(&*(*(p as *const *const usize)).add(slot)) }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Desc2 {
    size: u32,
    flags: u32,
    height: u32,
    width: u32,
    pitch: i32,
    back: u32,
    mips: u32,
    alpha: u32,
    reserved: u32,
    surface: P,
    ck: [u32; 8],
    pf: [u32; 8],
    caps: [u32; 4],
    stage: u32,
}

fn desc() -> Desc2 {
    // SAFETY: plain data.
    let mut d: Desc2 = unsafe { std::mem::zeroed() };
    d.size = std::mem::size_of::<Desc2>() as u32;
    d
}

const DDSD_CAPS: u32 = 1;
const DDSD_HW: u32 = 6;
const DDSD_PIXELFORMAT: u32 = 0x1000;
const PF_ARGB: [u32; 8] = [32, 0x41, 0, 32, 0xff0000, 0xff00, 0xff, 0xff00_0000];
const PF_XRGB: [u32; 8] = [32, 0x40, 0, 32, 0xff0000, 0xff00, 0xff, 0];
const PF_Z16: [u32; 8] = [32, 0x400, 0, 16, 0, 0xffff, 0, 0];

extern "system" fn wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: standard window procedure.
    unsafe {
        if msg == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        DefWindowProcW(h, msg, w, l)
    }
}

/// The step being started (C:\\vmmate\\ddraw-step.txt): e2e names it when no report comes.
fn step(s: &str) {
    let _ = std::fs::create_dir_all("C:\\vmmate");
    let _ = std::fs::write("C:\\vmmate\\ddraw-step.txt", s);
}

fn report(s: &str) {
    let _ = std::fs::create_dir_all("C:\\vmmate");
    let _ = std::fs::write("C:\\vmmate\\ddraw.txt", s);
}

pub fn run() -> i32 {
    match go() {
        Ok(c) => c,
        Err(e) => {
            report(&format!("{{\"error\":{:?}}}\n", e));
            3
        }
    }
}

fn ck(step: &str, hr: i32) -> std::result::Result<(), String> {
    if hr < 0 {
        Err(format!("{step}: {hr:#x}"))
    } else {
        Ok(())
    }
}

fn rhw(x: f32, y: f32, c: u32) -> [u32; 5] {
    [
        x.to_bits(),
        y.to_bits(),
        0.5f32.to_bits(),
        1f32.to_bits(),
        c,
    ]
}

type Mk<'a> = dyn Fn(&mut Desc2) -> std::result::Result<P, String> + 'a;

/// Complex-surface lifetimes (ddraw-v1 review finding 1): a child the app still holds outlives
/// its root's last Release and stays usable; the last child Release frees the chain.
fn lifetimes(_dd: P, mk: &Mk) -> std::result::Result<(), String> {
    type Rel = unsafe extern "system" fn(P) -> u32;
    type GetAtt = unsafe extern "system" fn(P, *const [u32; 4], *mut P) -> i32;
    type Lock = unsafe extern "system" fn(P, *const RECT, *mut Desc2, u32, HANDLE) -> i32;
    type Unlock = unsafe extern "system" fn(P, *const RECT) -> i32;
    // SAFETY: DirectDraw calls on objects of this process with valid arguments.
    unsafe {
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW | DDSD_PIXELFORMAT | 0x20000; // DDSD_MIPMAPCOUNT
        d.width = 64;
        d.height = 64;
        d.mips = 3;
        d.pf = PF_ARGB;
        d.caps[0] = 0x1000 | 0x40_0000 | 0x8; // TEXTURE | MIPMAP | COMPLEX
        let root = mk(&mut d)?;
        let caps = [0x1000u32 | 0x40_0000, 0, 0, 0];
        let mut l1: P = null_mut();
        ck(
            "GetAttachedSurface (mip 1)",
            m::<GetAtt>(root, 12)(root, &caps, &mut l1),
        )?;
        let n = m::<Rel>(root, 2)(root);
        if n != 0 {
            return Err(format!("mip root Release: {n}, expected 0"));
        }
        // the held sublevel is still alive: lock and write it
        let mut ld = desc();
        ck(
            "Lock (mip 1 after root release)",
            m::<Lock>(l1, 25)(l1, std::ptr::null(), &mut ld, 1, HANDLE::default()),
        )?;
        if ld.width != 32 || ld.surface.is_null() {
            return Err(format!(
                "mip 1 desc after root release: {}x{}",
                ld.width, ld.height
            ));
        }
        *(ld.surface as *mut u32) = 0x1234_5678;
        ck("Unlock (mip 1)", m::<Unlock>(l1, 32)(l1, std::ptr::null()))?;
        // a complex child keeps its root's implicit reference in its count (Windows)
        let n = m::<Rel>(l1, 2)(l1);
        if n != 1 {
            return Err(format!("mip 1 Release: {n}, expected 1"));
        }
    }
    Ok(())
}

/// ddraw-v3 re-review fixes: an over-released clipper is detached from its surface and its
/// methods refuse invalid this pointers (A/B); private data holding the surface itself does
/// not deadlock (A); per-interface counts (QI to IDirectDrawSurface4 counts separately); a
/// flipping mip chain is refused (C).
fn review_v3(dd: P, mk: &Mk) -> std::result::Result<(), String> {
    type Rel = unsafe extern "system" fn(P) -> u32;
    type Qi = unsafe extern "system" fn(P, *const GUID, *mut P) -> i32;
    type CreateClipper = unsafe extern "system" fn(P, u32, *mut P, P) -> i32;
    type SetClipper = unsafe extern "system" fn(P, P) -> i32;
    type SetPriv = unsafe extern "system" fn(P, *const GUID, *const c_void, u32, u32) -> i32;
    type FreePriv = unsafe extern "system" fn(P, *const GUID) -> i32;
    const IID_SURF4: GUID = GUID::from_u128(0x0b2b8630_ad35_11d0_8ea6_00609797ea5b);
    const TAG: GUID = GUID::from_u128(0xfdb37466_428f_4edf_a37f_9b1df488c5fc);
    // SAFETY: DirectDraw calls on objects of this process; the stale-pointer calls are the
    // ones Windows' clipper validates (Wine's ddraw tests test_clipper_refcount).
    unsafe {
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW;
        d.width = 8;
        d.height = 8;
        d.caps[0] = 0x40; // OFFSCREENPLAIN
        let s = mk(&mut d)?;
        let mut c: P = null_mut();
        ck(
            "CreateClipper",
            m::<CreateClipper>(dd, 4)(dd, 0, &mut c, null_mut()),
        )?;
        let release_c: Rel = m::<Rel>(c, 2);
        let addref_c: Rel = m::<Rel>(c, 1);
        ck("SetClipper", m::<SetClipper>(s, 28)(s, c))?;
        let _ = release_c(c);
        let n = release_c(c);
        if n != 0 {
            return Err(format!("over-released clipper Release: {n}, expected 0"));
        }
        let n = release_c(c);
        if n != 0 {
            return Err(format!("freed clipper Release: {n}, expected 0"));
        }
        let n = addref_c(0xdead_beef_usize as P);
        if n != 0 {
            return Err(format!("AddRef(0xdeadbeef): {n}, expected 0"));
        }
        // private data: the surface itself as the IUnknown, replaced, then freed
        let sp = m::<SetPriv>(s, 40);
        ck(
            "SetPrivateData(self)",
            sp(s, &TAG, s as *const c_void, 4, 1),
        )?;
        ck(
            "SetPrivateData(self again)",
            sp(s, &TAG, s as *const c_void, 4, 1),
        )?;
        ck("FreePrivateData", m::<FreePriv>(s, 42)(s, &TAG))?;
        if sp(s, &TAG, std::ptr::null(), 0, 0) >= 0 {
            return Err("SetPrivateData(NULL, 0) succeeded".into());
        }
        // per-interface counts: Surface4 starts at 1, Surface7 stays at 1
        let mut s4: P = null_mut();
        ck("QI Surface4", m::<Qi>(s, 0)(s, &IID_SURF4, &mut s4))?;
        let n = m::<Rel>(s, 1)(s);
        if n != 2 {
            return Err(format!("Surface7 AddRef after QI: {n}, expected 2"));
        }
        let _ = m::<Rel>(s, 2)(s);
        let n = m::<Rel>(s4, 1)(s4);
        if n != 2 {
            return Err(format!("Surface4 AddRef: {n}, expected 2"));
        }
        let _ = m::<Rel>(s4, 2)(s4);
        let n = m::<Rel>(s4, 2)(s4);
        if n != 0 {
            return Err(format!("Surface4 Release: {n}, expected 0"));
        }
        let n = m::<Rel>(s, 2)(s);
        if n != 0 {
            return Err(format!("Surface7 Release: {n}, expected 0"));
        }
        // a flipping mip chain is refused
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW | 0x20; // DDSD_BACKBUFFERCOUNT
        d.width = 8;
        d.height = 8;
        d.back = 1;
        d.caps[0] = 0x1000 | 0x40_0000 | 0x8 | 0x10; // TEXTURE | MIPMAP | COMPLEX | FLIP
        if mk(&mut d).is_ok() {
            return Err("MIPMAP | FLIP surface created".into());
        }
    }
    Ok(())
}

/// ddraw-v4: cube maps (32-bit: six faces with mip chains: the root holds the other faces, -Z
/// first; face levels report their face bit; sublevels refuse colour keys; only the root has a
/// priority; a Direct3D 7 device binds it; 64-bit: refused with E_NOINTERFACE, CU-4),
/// SetSurfaceDesc shares CreateSurface's client-memory rules, and clipper/palette final releases racing a surface's free (the
/// over-release Windows allows) neither crash nor hang.
fn review_v4(dd: P, dev: P, mk: &Mk) -> std::result::Result<(), String> {
    type Rel = unsafe extern "system" fn(P) -> u32;
    type GetAtt = unsafe extern "system" fn(P, *const [u32; 4], *mut P) -> i32;
    type GetCaps = unsafe extern "system" fn(P, *mut [u32; 4]) -> i32;
    type SetCk = unsafe extern "system" fn(P, u32, *const [u32; 2]) -> i32;
    type GetPrio = unsafe extern "system" fn(P, *mut u32) -> i32;
    type Lock = unsafe extern "system" fn(P, *const RECT, *mut Desc2, u32, HANDLE) -> i32;
    type Unlock = unsafe extern "system" fn(P, *const RECT) -> i32;
    type SetTex = unsafe extern "system" fn(P, u32, P) -> i32;
    type SetDesc = unsafe extern "system" fn(P, *mut Desc2, u32) -> i32;
    type CreateClipper = unsafe extern "system" fn(P, u32, *mut P, P) -> i32;
    type SetClipper = unsafe extern "system" fn(P, P) -> i32;
    const CUBE: u32 = 0x200;
    const ALLFACES: u32 = 0xfc00;
    const NEGZ: u32 = 0x8000;
    const SUBLEVEL: u32 = 0x10000;
    // SAFETY: DirectDraw calls on objects of this process with valid arguments; the clipper
    // over-release is the one Windows tolerates (Wine's ddraw tests test_clipper_refcount).
    unsafe {
        // a managed 16x16 cube map with a full mip chain (5 levels per face)
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW | DDSD_PIXELFORMAT;
        d.width = 16;
        d.height = 16;
        d.pf = PF_ARGB;
        d.caps[0] = 0x1000 | 0x40_0000 | 0x8; // TEXTURE | MIPMAP | COMPLEX
        d.caps[1] = CUBE | ALLFACES | 0x10; // TEXTUREMANAGE
        if cfg!(target_pointer_width = "64") {
            // a 64-bit DirectDraw refuses cube maps (docs/specs/d3d9-tables.md CU-4)
            match mk(&mut d) {
                Err(e) if e.ends_with("0x80004002") => {}
                r => {
                    return Err(format!(
                        "64-bit cube map CreateSurface: {r:?}, expected E_NOINTERFACE"
                    ));
                }
            }
        } else {
            let cube = mk(&mut d)?;
            let mut c = [0u32; 4];
            ck("GetCaps (cube root)", m::<GetCaps>(cube, 14)(cube, &mut c))?;
            if c[1] & ALLFACES != 0x400 || c[1] & CUBE == 0 {
                return Err(format!(
                    "cube root caps2 {:#x}, expected CUBEMAP | POSITIVEX",
                    c[1]
                ));
            }
            let mut f: P = null_mut();
            let want = [0x8u32, NEGZ, 0, 0];
            ck(
                "GetAttachedSurface (-Z)",
                m::<GetAtt>(cube, 12)(cube, &want, &mut f),
            )?;
            ck("GetCaps (-Z)", m::<GetCaps>(f, 14)(f, &mut c))?;
            if c[1] & ALLFACES != NEGZ || c[1] & SUBLEVEL != 0 {
                return Err(format!("-Z face caps2 {:#x}", c[1]));
            }
            let mut prio = 0xdead_beef_u32;
            if m::<GetPrio>(f, 46)(f, &mut prio) >= 0 || prio != 0xdead_beef {
                return Err("GetPriority on a non-root cube face succeeded".into());
            }
            // its level 1 (8x8) is a sublevel: no colour key of its own
            let mut l1: P = null_mut();
            ck(
                "GetAttachedSurface (-Z level 1)",
                m::<GetAtt>(f, 12)(f, &want, &mut l1),
            )?;
            ck("GetCaps (-Z level 1)", m::<GetCaps>(l1, 14)(l1, &mut c))?;
            if c[1] & SUBLEVEL == 0 || c[1] & ALLFACES != NEGZ {
                return Err(format!("-Z level 1 caps2 {:#x}", c[1]));
            }
            let key = [0xffu32, 0xff];
            let hr = m::<SetCk>(l1, 29)(l1, 8, &key); // DDCKEY_SRCBLT
            if hr != 0x8876_025b_u32 as i32 {
                return Err(format!(
                    "SetColorKey on a sublevel: {hr:#x}, expected NOTONMIPMAPSUBLEVEL"
                ));
            }
            step("review_v4: cube upload");
            // fill the -Z top level, then bind the cube on the device (uploads all faces)
            let mut ld = desc();
            ck(
                "Lock (-Z)",
                m::<Lock>(f, 25)(f, std::ptr::null(), &mut ld, 1, HANDLE::default()),
            )?;
            if ld.width != 16 || ld.surface.is_null() {
                return Err(format!("-Z face desc {}x{}", ld.width, ld.height));
            }
            *(ld.surface as *mut u32) = 0xff12_3456;
            ck("Unlock (-Z)", m::<Unlock>(f, 32)(f, std::ptr::null()))?;
            ck("SetTexture (cube)", m::<SetTex>(dev, 35)(dev, 0, cube))?;
            ck(
                "SetTexture (none)",
                m::<SetTex>(dev, 35)(dev, 0, null_mut()),
            )?;
            let _ = m::<Rel>(l1, 2)(l1);
            let _ = m::<Rel>(f, 2)(f);
            let n = m::<Rel>(cube, 2)(cube);
            if n != 0 {
                return Err(format!("cube root Release: {n}, expected 0"));
            }
            step("review_v4: cube face sets");
            // a cube map holds exactly the faces it names, CreateSurface returns the first, and
            // the root's own face and the unnamed ones are not attached
            // (docs/specs/d3d9-tables.md CU-2)
            for (faces, root) in [
                (0x400u32, 0x400u32),
                (NEGZ, NEGZ),
                (0x400 | 0x800 | 0x4000, 0x400),
                (0x2000 | 0x1000, 0x1000),
            ] {
                let mut d = desc();
                d.flags = DDSD_CAPS | DDSD_HW | DDSD_PIXELFORMAT;
                d.width = 16;
                d.height = 16;
                d.pf = PF_ARGB;
                d.caps[0] = 0x1000 | 0x8 | 0x800; // TEXTURE | COMPLEX | SYSTEMMEMORY
                d.caps[1] = CUBE | faces;
                let cube = mk(&mut d)?;
                ck("GetCaps (face set)", m::<GetCaps>(cube, 14)(cube, &mut c))?;
                if c[1] & ALLFACES != root {
                    return Err(format!("face set {faces:#x}: root caps2 {:#x}", c[1]));
                }
                for i in 0..6 {
                    let face = 0x400u32 << i;
                    let want = [0, face, 0, 0];
                    let mut s: P = null_mut();
                    let hr = m::<GetAtt>(cube, 12)(cube, &want, &mut s);
                    if faces & face != 0 && face != root {
                        ck("GetAttachedSurface (named face)", hr)?;
                        ck("GetCaps (named face)", m::<GetCaps>(s, 14)(s, &mut c))?;
                        let _ = m::<Rel>(s, 2)(s);
                        if c[1] & ALLFACES != face {
                            return Err(format!(
                                "face set {faces:#x}: face {face:#x} caps2 {:#x}",
                                c[1]
                            ));
                        }
                    } else if hr != 0x8876_00ff_u32 as i32 {
                        return Err(format!(
                            "face set {faces:#x}: GetAttachedSurface({face:#x}) {hr:#x}, expected DDERR_NOTFOUND"
                        ));
                    }
                }
                let n = m::<Rel>(cube, 2)(cube);
                if n != 0 {
                    return Err(format!("face set {faces:#x}: Release {n}, expected 0"));
                }
            }
        }
        step("review_v4: cube flip rules");
        // cube maps never flip
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW | 0x20; // DDSD_BACKBUFFERCOUNT
        d.width = 8;
        d.height = 8;
        d.back = 1;
        d.caps[0] = 0x1000 | 0x8 | 0x10; // TEXTURE | COMPLEX | FLIP
        d.caps[1] = CUBE | ALLFACES;
        if mk(&mut d).is_ok() {
            return Err("flipping cube map created".into());
        }
        step("review_v4: SetSurfaceDesc");
        // SetSurfaceDesc: a pitch shorter than a row is refused, a whole row accepted
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW | DDSD_PIXELFORMAT;
        d.width = 8;
        d.height = 8;
        d.pf = PF_XRGB;
        d.caps[0] = 0x40 | 0x800; // OFFSCREENPLAIN | SYSTEMMEMORY
        let s = mk(&mut d)?;
        let mut mem = vec![0u32; 8 * 8];
        let mut sd = desc();
        sd.flags = 0x800 | 0x4 | 0x8 | 0x2; // LPSURFACE | WIDTH | PITCH | HEIGHT
        sd.width = 8;
        sd.height = 8;
        sd.pitch = 16;
        sd.surface = mem.as_mut_ptr() as P;
        if m::<SetDesc>(s, 39)(s, &mut sd, 0) >= 0 {
            return Err("SetSurfaceDesc with a 16-byte pitch for 8 XRGB pixels succeeded".into());
        }
        sd.pitch = 32;
        ck("SetSurfaceDesc", m::<SetDesc>(s, 39)(s, &mut sd, 0))?;
        let _ = m::<Rel>(s, 2)(s);
        step("review_v4: clipper release race");
        // final clipper releases racing surface frees (re-review low): 200 rounds
        for _ in 0..200 {
            let mut d = desc();
            d.flags = DDSD_CAPS | DDSD_HW;
            d.width = 4;
            d.height = 4;
            d.caps[0] = 0x40;
            let s = mk(&mut d)?;
            let mut cl: P = null_mut();
            ck(
                "CreateClipper (race)",
                m::<CreateClipper>(dd, 4)(dd, 0, &mut cl, null_mut()),
            )?;
            ck("SetClipper (race)", m::<SetClipper>(s, 28)(s, cl))?;
            // (the method pointer is read before the clipper can be freed; the stale-pointer
            // calls after that are validated by the clipper registry)
            let rel: Rel = m::<Rel>(cl, 2);
            let cu = cl as usize;
            let t = std::thread::spawn(move || {
                // the app's reference, then the surface's (over-release: frees it attached)
                let _ = rel(cu as P);
                let _ = rel(cu as P);
            });
            let _ = m::<Rel>(s, 2)(s);
            t.join().map_err(|_| "clipper release thread panicked")?;
        }
    }
    Ok(())
}

type CreateEx = unsafe extern "system" fn(*const GUID, *mut P, *const GUID, P) -> i32;

/// A 3D flip chain on its own DirectDraw object (ddraw-v2): the D3D7 device renders into the
/// back buffer after the app released the front and its back buffer reference (review finding
/// 1: the device's render target keeps the chain alive); a Flip moves the back buffer's
/// contents to the front.
fn flip_device_lifetime(create: CreateEx, hwnd: HWND) -> std::result::Result<(), String> {
    type Rel = unsafe extern "system" fn(P) -> u32;
    type GetAtt = unsafe extern "system" fn(P, *const [u32; 4], *mut P) -> i32;
    type Clear = unsafe extern "system" fn(P, u32, *const c_void, u32, u32, f32, u32) -> i32;
    // SAFETY: DirectDraw calls on objects of this process with valid arguments.
    unsafe {
        let mut dd: P = null_mut();
        ck(
            "DirectDrawCreateEx (2)",
            create(std::ptr::null(), &mut dd, &IID_DD7, null_mut()),
        )?;
        ck(
            "SetCooperativeLevel (2)",
            m::<unsafe extern "system" fn(P, HWND, u32) -> i32>(dd, 20)(dd, hwnd, 8),
        )?;
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW | DDSD_PIXELFORMAT | 0x20; // DDSD_BACKBUFFERCOUNT
        d.width = 64;
        d.height = 64;
        d.back = 1;
        d.pf = PF_XRGB;
        d.caps[0] = 0x40 | 0x2000 | 0x8 | 0x10; // OFFSCREENPLAIN | 3DDEVICE | COMPLEX | FLIP
        let mut front: P = null_mut();
        ck(
            "CreateSurface (3D flip chain)",
            m::<unsafe extern "system" fn(P, *mut Desc2, *mut P, P) -> i32>(dd, 6)(
                dd,
                &mut d,
                &mut front,
                null_mut(),
            ),
        )?;
        let caps = [0x4u32, 0, 0, 0]; // DDSCAPS_BACKBUFFER
        let mut back: P = null_mut();
        ck(
            "GetAttachedSurface (back buffer)",
            m::<GetAtt>(front, 12)(front, &caps, &mut back),
        )?;
        let mut d3d: P = null_mut();
        ck(
            "QI IDirect3D7 (2)",
            m::<unsafe extern "system" fn(P, *const GUID, *mut P) -> i32>(dd, 0)(
                dd, &IID_D3D7, &mut d3d,
            ),
        )?;
        let mut dev: P = null_mut();
        ck(
            "CreateDevice (flip back buffer)",
            m::<unsafe extern "system" fn(P, *const GUID, P, *mut P) -> i32>(d3d, 4)(
                d3d, &IID_HAL, back, &mut dev,
            ),
        )?;
        ck(
            "Flip (3D offscreen chain)",
            m::<unsafe extern "system" fn(P, P, u32) -> i32>(front, 11)(front, null_mut(), 1),
        )?;
        // the app lets go of the chain; the device still renders into its back buffer
        m::<Rel>(back, 2)(back);
        m::<Rel>(front, 2)(front);
        m::<Rel>(d3d, 2)(d3d);
        ck(
            "Clear (after the chain's release)",
            m::<Clear>(dev, 10)(dev, 0, std::ptr::null(), 1, 0xff00_ff00, 1.0, 0),
        )?;
        let n = m::<Rel>(dev, 2)(dev);
        if n != 0 {
            return Err(format!("device Release: {n}, expected 0"));
        }
        let n = m::<Rel>(dd, 2)(dd);
        if n != 0 {
            return Err(format!("DirectDraw (2) Release: {n}, expected 0"));
        }
    }
    Ok(())
}

fn go() -> std::result::Result<i32, String> {
    // SAFETY: Win32 and DirectDraw calls with valid arguments on objects of this process.
    unsafe {
        let inst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = w!("VmmateDdraw");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("vmmate ddraw draw"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            120,
            120,
            480,
            360,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right as u32, rc.bottom as u32);
        let lib = LoadLibraryW(w!("ddraw.dll")).map_err(|e| e.to_string())?;
        let create =
            GetProcAddress(lib, s!("DirectDrawCreateEx")).ok_or("no DirectDrawCreateEx")?;
        let create: CreateEx = std::mem::transmute(create);
        step("flip_device_lifetime");
        flip_device_lifetime(create, hwnd)?;
        step("setup");
        let mut dd: P = null_mut();
        ck(
            "DirectDrawCreateEx",
            create(std::ptr::null(), &mut dd, &IID_DD7, null_mut()),
        )?;
        ck(
            "SetCooperativeLevel",
            m::<unsafe extern "system" fn(P, HWND, u32) -> i32>(dd, 20)(dd, hwnd, 8),
        )?;
        type Create = unsafe extern "system" fn(P, *mut Desc2, *mut P, P) -> i32;
        let mk = |d: &mut Desc2| -> std::result::Result<P, String> {
            let mut s: P = null_mut();
            ck(
                "CreateSurface",
                m::<Create>(dd, 6)(dd, d, &mut s, null_mut()),
            )?;
            Ok(s)
        };
        // primary + clipper
        let mut d = desc();
        d.flags = DDSD_CAPS;
        d.caps[0] = 0x200;
        let primary = mk(&mut d)?;
        let mut clip: P = null_mut();
        ck(
            "CreateClipper",
            m::<unsafe extern "system" fn(P, u32, *mut P, P) -> i32>(dd, 4)(
                dd,
                0,
                &mut clip,
                null_mut(),
            ),
        )?;
        ck(
            "SetHWnd",
            m::<unsafe extern "system" fn(P, u32, HWND) -> i32>(clip, 8)(clip, 0, hwnd),
        )?;
        ck(
            "SetClipper",
            m::<unsafe extern "system" fn(P, P) -> i32>(primary, 28)(primary, clip),
        )?;
        // back buffer (3D) + Z
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW | DDSD_PIXELFORMAT;
        d.width = w;
        d.height = h;
        d.pf = PF_XRGB;
        d.caps[0] = 0x40 | 0x2000 | 0x4000; // OFFSCREENPLAIN | 3DDEVICE | VIDEOMEMORY
        let back = mk(&mut d)?;
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW | DDSD_PIXELFORMAT;
        d.width = w;
        d.height = h;
        d.pf = PF_Z16;
        d.caps[0] = 0x20000 | 0x4000;
        let z = mk(&mut d)?;
        ck(
            "AddAttachedSurface",
            m::<unsafe extern "system" fn(P, P) -> i32>(back, 3)(back, z),
        )?;
        let mut d3d: P = null_mut();
        ck(
            "QI IDirect3D7",
            m::<unsafe extern "system" fn(P, *const GUID, *mut P) -> i32>(dd, 0)(
                dd, &IID_D3D7, &mut d3d,
            ),
        )?;
        let mut dev: P = null_mut();
        ck(
            "CreateDevice",
            m::<unsafe extern "system" fn(P, *const GUID, P, *mut P) -> i32>(d3d, 4)(
                d3d, &IID_HAL, back, &mut dev,
            ),
        )?;
        // 2x2 texture filled through Lock
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW | DDSD_PIXELFORMAT;
        d.width = 2;
        d.height = 2;
        d.pf = PF_ARGB;
        d.caps[0] = 0x1000;
        d.caps[1] = 0x10; // TEXTUREMANAGE
        let tex = mk(&mut d)?;
        type Lock = unsafe extern "system" fn(P, *const RECT, *mut Desc2, u32, HANDLE) -> i32;
        type Unlock = unsafe extern "system" fn(P, *const RECT) -> i32;
        let fill = |s: P,
                    f: &dyn Fn(u32, u32) -> u32,
                    w: u32,
                    h: u32|
         -> std::result::Result<(), String> {
            let mut ld = desc();
            ck(
                "Lock",
                m::<Lock>(s, 25)(s, std::ptr::null(), &mut ld, 1, HANDLE::default()),
            )?;
            for y in 0..h {
                let row = (ld.surface as *mut u8).add((y as i32 * ld.pitch) as usize) as *mut u32;
                for x in 0..w {
                    *row.add(x as usize) = f(x, y);
                }
            }
            ck("Unlock", m::<Unlock>(s, 32)(s, std::ptr::null()))
        };
        fill(
            tex,
            &|x, y| {
                [[0xff00_ff00, 0xffff_ff00], [0xffff_00ff, 0xffff_ffff]][y as usize][x as usize]
            },
            2,
            2,
        )?;
        // keyed sprite: left half cyan, right half the key (magenta)
        let (sw, sh) = (w / 2, h / 2);
        let mut d = desc();
        d.flags = DDSD_CAPS | DDSD_HW | DDSD_PIXELFORMAT | 0x10000; // DDSD_CKSRCBLT
        d.width = sw;
        d.height = sh;
        d.pf = PF_XRGB;
        d.ck[6] = 0xff00ff;
        d.ck[7] = 0xff00ff;
        d.caps[0] = 0x40;
        let sprite = mk(&mut d)?;
        fill(
            sprite,
            &|x, _| if x < sw / 2 { 0x00_ffff } else { 0xff_00ff },
            sw,
            sh,
        )?;
        step("lifetimes");
        lifetimes(dd, &mk)?;
        step("review_v3");
        review_v3(dd, &mk)?;
        step("review_v4: cube");
        review_v4(dd, dev, &mk)?;
        step("frames");
        report(&format!("{{\"ok\":true,\"width\":{w},\"height\":{h}}}\n"));

        type Rs = unsafe extern "system" fn(P, u32, u32) -> i32;
        type Draw = unsafe extern "system" fn(P, u32, u32, *const c_void, u32, u32) -> i32;
        type Blt =
            unsafe extern "system" fn(P, *const RECT, P, *const RECT, u32, *const u32) -> i32;
        let (hw, hh) = ((w / 2) as f32, (h / 2) as f32);
        let mut msg = MSG::default();
        let mut frames = 0u32;
        loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(0);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            m::<unsafe extern "system" fn(P, u32, *const c_void, u32, u32, f32, u32) -> i32>(
                dev, 10,
            )(dev, 0, std::ptr::null(), 3, 0xff00_00ff, 1.0, 0);
            m::<unsafe extern "system" fn(P) -> i32>(dev, 5)(dev);
            m::<Rs>(dev, 20)(dev, 137, 0); // LIGHTING off
            m::<Rs>(dev, 20)(dev, 22, 1); // CULLMODE none
            // top-left: red quad
            let q: Vec<[u32; 5]> = vec![
                rhw(0.0, 0.0, 0xffff_0000),
                rhw(hw, 0.0, 0xffff_0000),
                rhw(0.0, hh, 0xffff_0000),
                rhw(hw, hh, 0xffff_0000),
            ];
            m::<unsafe extern "system" fn(P, u32, P) -> i32>(dev, 35)(dev, 0, null_mut());
            m::<Draw>(dev, 25)(dev, 5, 0x44, q.as_ptr() as *const c_void, 4, 0);
            // top-right: the texture, point sampled
            m::<unsafe extern "system" fn(P, u32, P) -> i32>(dev, 35)(dev, 0, tex);
            m::<unsafe extern "system" fn(P, u32, u32, u32) -> i32>(dev, 37)(dev, 0, 16, 1); // MAGFILTER POINT
            m::<unsafe extern "system" fn(P, u32, u32, u32) -> i32>(dev, 37)(dev, 0, 17, 1); // MINFILTER POINT
            let t = |x: f32, y: f32, u: f32, v: f32| {
                [
                    x.to_bits(),
                    y.to_bits(),
                    0.5f32.to_bits(),
                    1f32.to_bits(),
                    u.to_bits(),
                    v.to_bits(),
                ]
            };
            let tq = [
                t(hw, 0.0, 0.0, 0.0),
                t(hw * 2.0, 0.0, 1.0, 0.0),
                t(hw, hh, 0.0, 1.0),
                t(hw * 2.0, hh, 1.0, 1.0),
            ];
            m::<Draw>(dev, 25)(dev, 5, 0x104, tq.as_ptr() as *const c_void, 4, 0);
            m::<unsafe extern "system" fn(P, u32, P) -> i32>(dev, 35)(dev, 0, null_mut());
            m::<unsafe extern "system" fn(P) -> i32>(dev, 6)(dev);
            // bottom-left: colour fill; bottom-right: keyed sprite
            let mut fx = [0u32; 25];
            fx[0] = 100;
            fx[20] = 0xff8000;
            let bl = RECT {
                left: 0,
                top: (h / 2) as i32,
                right: (w / 2) as i32,
                bottom: h as i32,
            };
            m::<Blt>(back, 5)(
                back,
                &bl,
                null_mut(),
                std::ptr::null(),
                0x400 | 0x0100_0000,
                fx.as_ptr(),
            );
            m::<unsafe extern "system" fn(P, u32, u32, P, *const RECT, u32) -> i32>(back, 7)(
                back,
                w / 2,
                h / 2,
                sprite,
                std::ptr::null(),
                0x1 | 0x10,
            );
            // present: back buffer -> the window's client rect on the primary
            let mut p = POINT::default();
            let _ = ClientToScreen(hwnd, &mut p);
            let dst = RECT {
                left: p.x,
                top: p.y,
                right: p.x + w as i32,
                bottom: p.y + h as i32,
            };
            let hr = m::<Blt>(primary, 5)(
                primary,
                &dst,
                back,
                std::ptr::null(),
                0x0100_0000,
                std::ptr::null(),
            );
            frames += 1;
            if frames == 30 {
                report(&format!(
                    "{{\"ok\":true,\"width\":{w},\"height\":{h},\"present\":{hr}}}\n"
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
    }
}
