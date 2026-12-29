//! D9N §6f S3 (docs/designs/d3d9-wow64-native.md §4 item 5, §6f S3): the i686 side of a native
//! Direct3D 9 device. The device itself lives in the provider; what stays here is what needs the
//! Wine thread or Win32: the **companion** (fullscreen9.rs's Fs9 as it is, the frame pacer, the
//! device cursor, the gamma ramp Present shows, the IDirect3D9 reference, the surface DCs), the
//! creation shim ([create]) and the shims of the i686-led rows ([shim]).
//!
//! The companion publishes its fullscreen state into the device's d9 block (the FsBlock seqlock,
//! wow64face::d9::FsCells) under its own mutex, at creation, at every Reset step and at the entry
//! of every shim that reads it, so a native read made during that call sees what the i686 side
//! saw. The block's REMOVED word is the provider's (rev 2 M2, d9::REMOVED).
//!
//! Teardown: the device's final Release ends with a WAKE TEARDOWN whose DEVICE entry
//! ([teardown_device]) drops the companion on that Wine thread (Fs9's drop leaves fullscreen and
//! unhooks the focus window, Cursor9's drop takes the cursor down, the IDirect3D9 reference is
//! released); a SURFACE_DC entry ([teardown_dc]) deletes a GetDC's DC whose surface is gone.
use super::*;
use crate::wow64face::d9::{self as wd9, Fs, FsCells, Shim};
use crate::wow64face::{self as w64, Guest as _, rt};
use abi::d9;
use abi::methods::METHODS;
use vmmate_d3d_w64abi as abi;

const INVALIDCALL: u32 = D3DERR_INVALIDCALL.0 as u32;

thread_local! {
    /// The companions whose Reset runs on this thread: a Reset the app's
    /// WndProc makes inside one is refused before PREPARE, so it never reaches Fs9's give_up or
    /// failed and leaves the outer Reset's fullscreen state and window alone.
    static IN_RESET: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// This thread's mark in [IN_RESET] for one Reset, dropped on every return.
struct InReset(u32);

impl Drop for InReset {
    fn drop(&mut self) {
        let _ = IN_RESET.try_with(|v| v.borrow_mut().retain(|&x| x != self.0));
    }
}

/// The implicit or an additional swap chain's presentation interval and window, as the shims
/// last saw them made.
#[derive(Clone, Copy, Debug)]
struct ScInfo {
    /// The swap chain's handle (0: the implicit one).
    handle: u32,
    interval: u32,
    hwnd: u32,
}

/// A native device's i686 parts.
pub(crate) struct Companion {
    id: u32,
    block: u32,
    ex: bool,
    params: D3DDEVICE_CREATION_PARAMETERS,
    /// The device face's handle (0 until the probe made it).
    handle: AtomicU32,
    face: AtomicU32,
    fs: fs9::Fs9,
    /// The FsBlock's writer lock (rev 2 M3).
    fs_pub: Mutex<()>,
    pacer: Mutex<FramePacer>,
    max_latency: AtomicU32,
    cursor: Mutex<Cursor9>,
    gamma: Mutex<Option<Box<crate::gamma::Ramp>>>,
    swap_chains: Mutex<Vec<ScInfo>>,
    /// The i686 IDirect3D9 the device was made from (one reference, released with the companion).
    d3d: usize,
}

// SAFETY: every field is an atomic, a mutex or plain data; the IDirect3D9 reference is only
// AddRef'd and released (Direct3D9 is free-threaded), and Fs9's window calls are made by whichever
// thread runs the shim, as the i686 Device9 does.
unsafe impl Send for Companion {}
// SAFETY: as above.
unsafe impl Sync for Companion {}

impl Drop for Companion {
    fn drop(&mut self) {
        let p = self.d3d as *mut c_void;
        if !p.is_null() {
            // SAFETY: the reference create took with into_raw.
            drop(unsafe { IDirect3D9::from_raw(p) });
        }
    }
}

static LIVE: Mutex<Vec<Arc<Companion>>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
/// Companions dropped by a DEVICE teardown entry (tests).
pub(crate) static TEARDOWNS: AtomicU32 = AtomicU32::new(0);

fn live() -> MutexGuard<'static, Vec<Arc<Companion>>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The companion of a native device face (None for a face that is not one of ours).
fn of_device(face: u32) -> Option<Arc<Companion>> {
    let w64::Obj::Native { face, .. } = w64::classify(face, &rt::dir(), &rt::InProc).ok()? else {
        return None;
    };
    live()
        .iter()
        .find(|c| c.handle.load(Ordering::Acquire) == face.handle)
        .cloned()
}

fn handle_of(face: u32) -> u32 {
    match w64::classify(face, &rt::dir(), &rt::InProc) {
        Ok(w64::Obj::Native { face, .. }) => face.handle,
        _ => 0,
    }
}

fn id(iface: &str, name: &str) -> u32 {
    u32::from(wd9::id_of(iface, name).unwrap_or(u16::MAX))
}

/// A face's own Release through its vtable (inline above 1, a crossing at 0).
fn release_face(face: u32) -> u32 {
    let Ok(vt) = w64::read_u32(&rt::InProc, face) else {
        return 0;
    };
    let Ok(f) = w64::read_u32(&rt::InProc, vt.wrapping_add(8)) else {
        return 0;
    };
    // SAFETY: IUnknown::Release of one of our faces (the generated inline Release).
    let release: extern "stdcall" fn(u32) -> u32 = unsafe { std::mem::transmute(f as usize) };
    release(face)
}

fn read_struct<T: Copy>(at: u32) -> Option<T> {
    let mut b = vec![0u8; size_of::<T>()];
    rt::InProc.read(at, &mut b).ok()?;
    // SAFETY: size_of::<T>() bytes of a plain C structure (any bit pattern is a value of T).
    Some(unsafe { std::ptr::read_unaligned(b.as_ptr().cast::<T>()) })
}

fn write_struct<T: Copy>(at: u32, v: &T) -> bool {
    // SAFETY: the bytes of a plain C structure.
    let b =
        unsafe { std::slice::from_raw_parts(std::ptr::from_ref(v).cast::<u8>(), size_of::<T>()) };
    rt::InProc.write(at, b).is_ok()
}

impl Companion {
    fn block_word(&self, off: u32) -> &AtomicU32 {
        // SAFETY: a 4-aligned word of this device's d9 block, which stays committed while the
        // device lives (its final teardown drops this companion first and frees the block once
        // nobody is inside it); callers hold the block entered or run inside a call on the device.
        unsafe { &*((self.block + off) as usize as *const AtomicU32) }
    }

    /// The FsBlock from Fs9's state (rev 2 M3: one writer under fs_pub, the sequence bumped with
    /// lock xadd before and after the stores).
    fn publish(&self) {
        let Some(at) = rt::BLOCKS.enter(self.block) else {
            return;
        };
        {
            let _w = self.fs_pub.lock().unwrap_or_else(|e| e.into_inner());
            let mut flags = 0;
            if self.fs.mode_changed.load(Ordering::SeqCst) {
                flags |= d9::fs_flags::MODE_CHANGED;
            }
            if self.fs.focus.occluded.load(Ordering::SeqCst) {
                flags |= d9::fs_flags::OCCLUDED;
            }
            if self.fs.minimized_unwatched() {
                flags |= d9::fs_flags::MINIMIZED_UNWATCHED;
            }
            // SAFETY: the block's first four words (entered above).
            let words = unsafe { &*(self.block as usize as *const [AtomicU32; 4]) };
            FsCells::of(words).publish(Fs {
                state: self.fs.state(),
                flags,
                window: self.fs.window().map_or(0, |w| w.0 as usize as u32),
            });
        }
        if rt::BLOCKS.leave(at) {
            rt::free_block(at);
        }
    }

    /// The provider's REMOVED word (acquire; rev 2 M2).
    /// Read from inside the block: a shim racing the device's final Release on another thread
    /// finds it gone (removed) instead of reading a freed block.
    fn removed(&self) -> bool {
        let Some(at) = rt::BLOCKS.enter(self.block) else {
            return true;
        };
        let removed = self.block_word(d9::REMOVED).load(Ordering::Acquire) != 0;
        if rt::BLOCKS.leave(at) {
            rt::free_block(at);
        }
        removed
    }

    fn face(&self) -> u32 {
        self.face.load(Ordering::Acquire)
    }

    fn step(&self, private: u16, arg: u32) -> u32 {
        rt::private(u32::from(private), &[0, self.face(), arg])
    }

    fn set_sc(&self, info: ScInfo) {
        let mut s = self.swap_chains.lock().unwrap_or_else(|e| e.into_inner());
        s.retain(|x| x.handle != info.handle);
        s.push(info);
    }

    fn sc(&self, handle: u32) -> Option<ScInfo> {
        self.swap_chains
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|x| x.handle == handle)
            .copied()
    }

    fn fpu(&self) {
        if self.params.BehaviorFlags & super::super::D3DCREATE_FPU_PRESERVE == 0
            && super::super::fpu_setup9()
        {
            super::super::fpu_setup();
        }
    }
}

/// D9N §6f S1 "Creation" (rev 2 H4), the i686 half: new_device's checks ran and filled pp; the
/// probe makes the native device (kind D3D9_DEVICE with this d9 block and companion), then the
/// mode and window work runs here on the Wine thread (fs.apply), then RESET_SETTLE (a native
/// Release instead if it fails, so the app never sees a half-made device), then the FPU setup
/// (G07). None: the provider refused, and today's Device9 is made.
#[allow(clippy::too_many_arguments, reason = "CreateDevice(Ex)'s arguments")]
pub(super) fn create(
    d3d: &IDirect3D9,
    adapter: u32,
    ty: D3DDEVTYPE,
    focus: HWND,
    flags: u32,
    pp: &mut D3DPRESENT_PARAMETERS,
    ex: bool,
    mode: Option<crate::modes::Mode>,
) -> Option<Result<IDirect3DDevice9Ex>> {
    if !rt::wanted9() {
        return None;
    }
    let hwnd = if pp.hDeviceWindow.0.is_null() {
        focus
    } else {
        pp.hDeviceWindow
    };
    // the probe reads the filled copy; the app's structure changes only when the device is made
    // natively (a refusal leaves it to today's path, NP-5a)
    let mut filled = *pp;
    fill_present_params(&mut filled, hwnd);
    let block = rt::alloc_block()?;
    let c = Arc::new(Companion {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        block,
        ex,
        params: D3DDEVICE_CREATION_PARAMETERS {
            AdapterOrdinal: adapter,
            DeviceType: ty,
            hFocusWindow: focus,
            BehaviorFlags: flags,
        },
        handle: AtomicU32::new(0),
        face: AtomicU32::new(0),
        fs: fs9::Fs9::new(ex, flags),
        fs_pub: Mutex::new(()),
        pacer: Mutex::new(FramePacer::new(
            display_clock(),
            vblank::DEFAULT_MAX_LATENCY,
        )),
        max_latency: AtomicU32::new(0),
        cursor: Mutex::new(Cursor9::default()),
        gamma: Mutex::new(None),
        swap_chains: Mutex::new(Vec::new()),
        d3d: d3d.clone().into_raw() as usize,
    });
    live().push(c.clone());
    let unregister = |c: &Arc<Companion>| live().retain(|x| x.id != c.id);
    let mut out = 0u32;
    let args = [
        adapter,
        ty.0 as u32,
        focus.0 as usize as u32,
        flags,
        std::ptr::from_ref(&filled) as usize as u32,
        u32::from(ex),
        std::ptr::from_mut(&mut out) as usize as u32,
        c.id,
    ];
    let hr = match rt::probe9(args, block) {
        None => {
            unregister(&c);
            rt::drop_block(block);
            return None;
        }
        Some(hr) => hr,
    };
    if hr < 0 || out == 0 {
        // the handle was never published, so no other thread can be inside the block
        unregister(&c);
        rt::drop_block(block);
        return Some(Err(
            HRESULT(if hr < 0 { hr } else { INVALIDCALL as i32 }).into()
        ));
    }
    c.handle.store(handle_of(out), Ordering::Release);
    c.face.store(out, Ordering::Release);
    c.set_sc(ScInfo {
        handle: 0,
        interval: filled.PresentationInterval,
        hwnd: hwnd.0 as usize as u32,
    });
    c.fs.apply(&filled, hwnd, focus, mode);
    c.publish();
    let settled = c.step(d9::private::RESET_SETTLE, 0) as i32;
    if settled < 0 {
        // the native device goes with its last Release; its DEVICE entry drops this companion
        release_face(out);
        return Some(Err(HRESULT(settled).into()));
    }
    *pp = filled;
    c.fpu();
    // SAFETY: the probe's face carries the one public reference the app now owns.
    Some(Ok(unsafe {
        IDirect3DDevice9Ex::from_raw(out as usize as *mut c_void)
    }))
}

/// D9N: the D3D9 device's companion and DCs a WAKE TEARDOWN's DEVICE entry names.
pub(crate) fn teardown_device(id: u32) {
    let c = {
        let mut l = live();
        let Some(i) = l.iter().position(|c| c.id == id) else {
            return;
        };
        l.swap_remove(i)
    };
    TEARDOWNS.fetch_add(1, Ordering::Relaxed);
    let face_handle = c.handle.load(Ordering::Acquire);
    dcs().retain(|d| {
        d.device != face_handle || {
            destroy(d);
            false
        }
    });
    drop(c);
}

/// A GetDC's DC (D3DKMTCreateDCFromMemory over the surface's locked copy).
struct Dc {
    /// The surface's handle.
    surface: u32,
    /// The device's handle (its teardown deletes what is left).
    device: u32,
    hdc: usize,
    bitmap: usize,
}

static DCS: Mutex<Vec<Dc>> = Mutex::new(Vec::new());

fn dcs() -> MutexGuard<'static, Vec<Dc>> {
    DCS.lock().unwrap_or_else(|e| e.into_inner())
}

fn destroy(d: &Dc) {
    use windows::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, HBITMAP, HDC};
    // SAFETY: the DC and bitmap GetDC made, deleted once (their record leaves DCS).
    unsafe {
        let _ = DeleteDC(HDC(d.hdc as *mut c_void));
        let _ = DeleteObject(HBITMAP(d.bitmap as *mut c_void).into());
    }
}

/// D9N: a SURFACE_DC teardown entry: the surface (handle id) went with a DC still out.
pub(crate) fn teardown_dc(id: u32) {
    dcs().retain(|d| {
        d.surface != id || {
            destroy(d);
            false
        }
    });
}

/// The i686 shim of a Class::Shim or Class::I686Only row (rt::shim_body): id the row, esp the
/// app's entry esp. Returns the method's eax.
pub(crate) fn shim(id: u32, esp: u32) -> u32 {
    let Some(m) = METHODS.get(id as usize) else {
        shim_refused(format_args!("row {id} is not a method"));
        return INVALIDCALL;
    };
    let Some(s) = wd9::shim_of(m) else {
        shim_refused(format_args!(
            "{}::{} (row {id}) has no shim",
            m.iface, m.name
        ));
        return INVALIDCALL;
    };
    let f = match w64::read_frame(id, esp, &rt::InProc) {
        Ok(f) => f,
        Err(e) => {
            shim_refused(format_args!(
                "{}::{} frame at {esp:#x}: {e:?}",
                m.iface, m.name
            ));
            return INVALIDCALL;
        }
    };
    let a = |i: usize| f.slots[i];
    let fwd = || {
        let mut res = 0u64;
        rt::forward(id, esp, &mut res)
    };
    match s {
        Shim::Present => device(f.this, |c| present(c, 0, a(0), a(1), a(2), 0)),
        Shim::PresentEx => device(f.this, |c| present(c, 0, a(0), a(1), a(2), a(4))),
        Shim::SwapChainPresent => {
            let sc = f.this;
            via_swap_chain(sc, |c| present(c, sc, a(0), a(1), a(2), a(4)))
        }
        Shim::Reset => device(f.this, |c| reset(c, a(0), None)),
        Shim::ResetEx => device(f.this, |c| reset(c, a(0), Some(a(1)))),
        Shim::SetMaximumFrameLatency => device(f.this, |c| {
            let n = a(0);
            if n > 30 {
                return INVALIDCALL;
            }
            c.max_latency.store(n, Ordering::Relaxed);
            if let Ok(mut p) = c.pacer.lock() {
                p.set_max_latency(if n == 0 {
                    vblank::DEFAULT_MAX_LATENCY
                } else {
                    n
                });
            }
            0
        }),
        Shim::GetMaximumFrameLatency => device(f.this, |c| {
            let n = match c.max_latency.load(Ordering::Relaxed) {
                0 => vblank::DEFAULT_MAX_LATENCY,
                n => n,
            };
            if a(0) == 0 || rt::InProc.write(a(0), &n.to_le_bytes()).is_err() {
                return INVALIDCALL;
            }
            0
        }),
        Shim::WaitForVBlank => device(f.this, |_| {
            if a(0) != 0 {
                return INVALIDCALL;
            }
            pace_sleep(display_clock().next_after(now_ns()));
            0
        }),
        Shim::GetRasterStatus => device(f.this, |_| raster(a(1))),
        Shim::SwapChainGetRasterStatus => raster(a(0)),
        Shim::SetCursorProperties => device(f.this, |c| cursor_properties(c, a(0), a(1), a(2))),
        Shim::SetCursorPosition => 0,
        Shim::ShowCursor => device(f.this, |c| show_cursor(c, a(0) != 0)),
        Shim::SetGammaRamp => device(f.this, |c| {
            if crate::gamma::enabled()
                && a(0) == 0
                && let Some(r) = read_struct::<crate::gamma::Ramp>(a(2))
                && let Ok(mut g) = c.gamma.lock()
            {
                *g = Some(Box::new(r));
            }
            // GetGammaRamp is native: the provider keeps the ramp too
            fwd();
            0
        }),
        Shim::GetDC => get_dc(f.this, a(0)),
        Shim::ReleaseDC => release_dc(f.this, a(0)),
        Shim::CreateAdditionalSwapChain => device(f.this, |c| {
            // the provider fills a zero size through the HOST CLIENT_SIZE query (A' rev 2.9),
            // which the wait stub answers with GetClientRect on this thread
            let hr = fwd();
            if (hr as i32) >= 0
                && let Some(pp) = read_struct::<D3DPRESENT_PARAMETERS>(a(0))
                && let Ok(sc) = w64::read_u32(&rt::InProc, a(1))
            {
                let hwnd = if pp.hDeviceWindow.0.is_null() {
                    c.params.hFocusWindow
                } else {
                    pp.hDeviceWindow
                };
                c.set_sc(ScInfo {
                    handle: handle_of(sc),
                    interval: pp.PresentationInterval,
                    hwnd: hwnd.0 as usize as u32,
                });
            }
            hr
        }),
        Shim::TestCooperativeLevel => device(f.this, test_cooperative_level),
        Shim::CheckDeviceState => device(f.this, |c| check_device_state(c, a(0))),
        Shim::GetDirect3D => device(f.this, |c| {
            if a(0) == 0 {
                return INVALIDCALL;
            }
            // SAFETY: the companion's reference, alive while it is.
            let raw = c.d3d as *mut c_void;
            // SAFETY: as above.
            let d = unsafe { IDirect3D9::from_raw_borrowed(&raw) };
            let Some(d) = d else {
                return INVALIDCALL;
            };
            let p = d.clone().into_raw() as usize as u32;
            if rt::InProc.write(a(0), &p.to_le_bytes()).is_err() {
                // SAFETY: the reference cloned just now.
                drop(unsafe { IDirect3D9::from_raw(p as usize as *mut c_void) });
                return INVALIDCALL;
            }
            0
        }),
    }
}

fn device(face: u32, f: impl FnOnce(&Companion) -> u32) -> u32 {
    match of_device(face) {
        Some(c) => f(&c),
        None => {
            let handles: Vec<u32> = live()
                .iter()
                .map(|c| c.handle.load(Ordering::Acquire))
                .collect();
            shim_refused(format_args!(
                "device {face:#x} is {:?}, live companions' handles {handles:#x?}",
                w64::classify(face, &rt::dir(), &rt::InProc)
            ));
            INVALIDCALL
        }
    }
}

/// D9N: the first shim of the process that answers D3DERR_INVALIDCALL before its own checks
/// (one line, so a W4 probe failure names its cause).
fn shim_refused(why: std::fmt::Arguments) {
    static SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SEEN.swap(true, Ordering::Relaxed) {
        eprintln!("vmmate-d3d: d3d9 shim: {why}: D3DERR_INVALIDCALL");
    }
}

/// A swap chain's device companion: GetDevice (one crossing), then that reference's Release.
fn via_swap_chain(sc: u32, f: impl FnOnce(&Companion) -> u32) -> u32 {
    let mut dev = 0u32;
    let hr = rt::private(
        id("IDirect3DSwapChain9", "GetDevice"),
        &[0, sc, std::ptr::from_mut(&mut dev) as usize as u32],
    );
    if (hr as i32) < 0 || dev == 0 {
        shim_refused(format_args!(
            "swap chain {sc:#x} GetDevice {hr:#x} gave {dev:#x}"
        ));
        return INVALIDCALL;
    }
    let r = device(dev, f);
    release_face(dev);
    r
}

/// Present, PresentEx and IDirect3DSwapChain9::Present (sc: the swap chain's face, 0 for the
/// implicit one): the i686 refusal checks (NL-4) and the pacer's sleeps, the native commit
/// (PRESENT_COMMIT, whose WAKE tail kicks the executor on this thread), then fg_sleep.
fn present(c: &Companion, sc: u32, src: u32, dst: u32, hwnd: u32, flags: u32) -> u32 {
    if c.removed() {
        return removed_hr(c.ex).0 as u32;
    }
    c.publish();
    if let Some(hr) = present_refusal(c.ex, c.fs.state(), || c.fs.minimized_unwatched()) {
        return hr.0 as u32;
    }
    let sc_handle = if sc == 0 { 0 } else { handle_of(sc) };
    let info = c
        .sc(sc_handle)
        .or_else(|| (sc != 0).then(|| query_sc(sc)).flatten());
    let Some(info) = info else {
        return INVALIDCALL;
    };
    let sync = wd9::sync_of(info.interval);
    let fgp = vblank::fg_pace();
    let sync = match &fgp {
        Some(f) => c.pacer.lock().map_or(sync, |mut p| {
            p.set_clock(display_clock());
            p.fg_enter(f, now_ns(), sync).min(4)
        }),
        None => sync,
    };
    loop {
        let now = now_ns();
        let pace = match c.pacer.lock() {
            Ok(mut p) => {
                p.set_clock(display_clock());
                p.present(now, sync, true)
            }
            Err(_) => break,
        };
        match pace {
            Pace::Queued { vblank, .. } => {
                if fgp.is_some()
                    && let Ok(mut p) = c.pacer.lock()
                {
                    p.fg_queued(vblank, sync);
                }
                break;
            }
            Pace::WaitUntil(_) if flags & D3DPRESENT_DONOTWAIT != 0 => {
                return D3DERR_WASSTILLDRAWING_HR.0 as u32;
            }
            Pace::WaitUntil(t) => pace_sleep(t),
        }
    }
    let mut rec = [0u32; (d9::present::LEN / 4) as usize];
    let w = |rec: &mut [u32], off: u32, v: u32| rec[(off / 4) as usize] = v;
    w(&mut rec, d9::present::SWAP_CHAIN, sc);
    w(&mut rec, d9::present::SYNC, sync);
    w(
        &mut rec,
        d9::present::HWND,
        if hwnd == 0 { info.hwnd } else { hwnd },
    );
    if src != 0
        && let Some(r) = read_struct::<[i32; 4]>(src)
    {
        w(&mut rec, d9::present::HAS_SRC, 1);
        for (i, v) in r.iter().enumerate() {
            w(&mut rec, d9::present::SRC + 4 * i as u32, *v as u32);
        }
    }
    w(&mut rec, d9::present::STRETCH, u32::from(dst == 0));
    w(&mut rec, d9::present::FLAGS, flags);
    let gamma = (crate::gamma::enabled() && sc == 0)
        .then(|| {
            let g = c.gamma.lock().ok()?;
            crate::gamma::applied(g.as_deref(), c.fs.window().is_some()).copied()
        })
        .flatten();
    if let Some(g) = &gamma {
        w(&mut rec, d9::present::GAMMA, g.as_ptr() as usize as u32);
    }
    if vblank::lq1() {
        w(
            &mut rec,
            d9::present::FRAMES,
            vblank::d3d9ex_gpu_frames(c.max_latency.load(Ordering::Relaxed)),
        );
    }
    let hr = c.step(d9::private::PRESENT_COMMIT, rec.as_ptr() as usize as u32);
    if let Some(f) = &fgp {
        crate::com::fg_sleep(&c.pacer, f);
    }
    hr
}

/// An additional swap chain the shims did not see made (one handed out by GetSwapChain): its
/// GetPresentParameters (one crossing).
fn query_sc(sc: u32) -> Option<ScInfo> {
    let mut pp = D3DPRESENT_PARAMETERS::default();
    let hr = rt::private(
        id("IDirect3DSwapChain9", "GetPresentParameters"),
        &[0, sc, std::ptr::from_mut(&mut pp) as usize as u32],
    );
    ((hr as i32) >= 0).then(|| ScInfo {
        handle: handle_of(sc),
        interval: pp.PresentationInterval,
        hwnd: pp.hDeviceWindow.0 as usize as u32,
    })
}

/// Reset and ResetEx (rev 2 H3), com.rs reset_with's order with the native steps between: PREPARE
/// (RESETTING := this thread; release, DEFAULT-pool check), then Fs9's give_up and the fills and
/// checks here, REBUILD, fs.apply, then SETTLE (or FAILED: RESETTING cleared, its waiters woken),
/// then NC-4's cursor drop. Calls this thread makes from the app's WndProc meanwhile go ahead,
/// except a nested Reset or ResetEx of the same device, which is refused here (D3DERR_INVALIDCALL,
/// as the provider's PREPARE refuses it) before any step.
fn reset(c: &Companion, pp_at: u32, mode_at: Option<u32>) -> u32 {
    if c.removed() {
        return removed_hr(c.ex).0 as u32;
    }
    if IN_RESET.try_with(|v| v.borrow().contains(&c.id)) == Ok(true) {
        return INVALIDCALL;
    }
    let _in_reset = IN_RESET
        .try_with(|v| v.borrow_mut().push(c.id))
        .ok()
        .map(|()| InReset(c.id));
    let Some(mut pp) = read_struct::<D3DPRESENT_PARAMETERS>(pp_at).filter(|_| pp_at != 0) else {
        return INVALIDCALL;
    };
    let mode = match mode_at {
        None => None,
        Some(at) => {
            let m = (at != 0)
                .then(|| read_struct::<D3DDISPLAYMODEEX>(at))
                .flatten();
            if at != 0 && m.is_none() {
                return INVALIDCALL;
            }
            match reset_ex_mode(&pp, m.as_ref()) {
                Ok(m) => m,
                Err(e) => return e.code().0 as u32,
            }
        }
    };
    c.fpu();
    let failed = |e: u32, as_left: bool| {
        if !c.ex {
            c.fs.failed(as_left);
        }
        c.step(d9::private::RESET_FAILED, 0);
        c.publish();
        e
    };
    let was_fullscreen = c.fs.window().is_some();
    let state = c.fs.state();
    let prepared = c.step(d9::private::RESET_PREPARE, 0);
    if !c.ex {
        let acted = c.fs.give_up();
        if let Some(e) = r9::reset_lost(state, acted) {
            return failed(e as u32, true);
        }
    }
    if (prepared as i32) < 0 {
        return failed(prepared, false);
    }
    let hwnd = if pp.hDeviceWindow.0.is_null() {
        c.params.hFocusWindow
    } else {
        pp.hDeviceWindow
    };
    let mut filled = pp;
    fill_present_params(&mut filled, hwnd);
    // com.rs reset_with's order (NR-1 step 3, NP-5): the format is written back at once, before the
    // checks; the sizes and a zero count only by a call that succeeds (after SETTLE below)
    pp.BackBufferFormat = filled.BackBufferFormat;
    let _ = write_struct(pp_at, &pp);
    if let Err(e) = check_present_params(&filled, c.ex) {
        return failed(e.code().0 as u32, false);
    }
    let rebuilt = c.step(
        d9::private::RESET_REBUILD,
        std::ptr::from_ref(&filled) as usize as u32,
    );
    if (rebuilt as i32) < 0 {
        return failed(rebuilt, false);
    }
    c.set_sc(ScInfo {
        handle: 0,
        interval: filled.PresentationInterval,
        hwnd: hwnd.0 as usize as u32,
    });
    c.fs.apply(&filled, hwnd, c.params.hFocusWindow, mode);
    c.fs.focus.occluded.store(false, Ordering::SeqCst);
    if c.ex {
        c.fs.set_state(fs9::STATE_OK);
        let to_windowed = r9::reset_mode_changed(was_fullscreen, c.fs.window().is_some());
        c.fs.mode_changed.store(to_windowed, Ordering::SeqCst);
    } else {
        c.fs.settle(fs9::STATE_OK);
    }
    c.publish();
    let settled = c.step(d9::private::RESET_SETTLE, 0);
    if (settled as i32) < 0 {
        return failed(settled, false);
    }
    // the app's structure and NC-4's cursor drop only for a Reset that succeeded (com.rs order)
    let _ = write_struct(pp_at, &filled);
    if !c.ex {
        drop(std::mem::take(
            &mut *c.cursor.lock().unwrap_or_else(|e| e.into_inner()),
        ));
    }
    settled
}

fn test_cooperative_level(c: &Companion) -> u32 {
    if c.ex {
        return 0;
    }
    c.publish();
    if c.removed() {
        return D3DERR_DEVICELOST_HR.0 as u32;
    }
    match c.fs.state() {
        fs9::STATE_LOST => D3DERR_DEVICELOST_HR.0 as u32,
        fs9::STATE_NOT_RESET | fs9::STATE_FAILED => D3DERR_DEVICENOTRESET_HR.0 as u32,
        _ => 0,
    }
}

fn check_device_state(c: &Companion, window: u32) -> u32 {
    c.publish();
    if c.removed() {
        return D3DERR_DEVICEHUNG_HR.0 as u32;
    }
    let window = HWND(window as usize as *mut c_void);
    let operational = c.fs.state() == fs9::STATE_OK;
    let windowed = c.fs.window().is_none();
    if windowed
        && !cds_windowed(window)
        && cds_mode_changed(c.fs.mode_changed.load(Ordering::SeqCst))
    {
        return S_PRESENT_MODE_CHANGED_HR.0 as u32;
    }
    let occluded = match c.fs.window() {
        None => cds_windowed(window),
        Some(own) if own == window => cds_own_window(c.fs.focus.occluded.load(Ordering::SeqCst)),
        Some(_) => cds_other_window(operational, c.fs.unwatched()),
    };
    if occluded {
        S_PRESENT_OCCLUDED_HR.0 as u32
    } else {
        0
    }
}

/// GetRasterStatus from the virtual display's vblank clock (com.rs SwapChain9::get_raster_status).
fn raster(out: u32) -> u32 {
    if out == 0 {
        return INVALIDCALL;
    }
    let clock = display_clock();
    let now = now_ns();
    let next = clock.next_after(now);
    let period = (clock.period_fp() >> vmmate_gpucmd::vsync::PERIOD_FRAC_BITS).max(1);
    let into = period.saturating_sub(next.saturating_sub(now));
    let h = crate::com::sysmodes::current().height;
    let line = (into as u128 * u128::from(h + 45) / u128::from(period.max(1))) as u32;
    let st = D3DRASTER_STATUS {
        InVBlank: BOOL::from(line >= h),
        ScanLine: if line >= h { 0 } else { line },
    };
    if write_struct(out, &st) {
        0
    } else {
        INVALIDCALL
    }
}

/// The surface's description and a lock of its whole level (native rows through the private call).
fn lock_surface(
    surface: u32,
    flags: u32,
) -> std::result::Result<(D3DSURFACE_DESC, D3DLOCKED_RECT), u32> {
    let mut desc = D3DSURFACE_DESC::default();
    let hr = rt::private(
        id("IDirect3DSurface9", "GetDesc"),
        &[0, surface, std::ptr::from_mut(&mut desc) as usize as u32],
    );
    if (hr as i32) < 0 {
        return Err(hr);
    }
    let mut lr = D3DLOCKED_RECT::default();
    let hr = rt::private(
        id("IDirect3DSurface9", "LockRect"),
        &[
            0,
            surface,
            std::ptr::from_mut(&mut lr) as usize as u32,
            0,
            flags,
        ],
    );
    if (hr as i32) < 0 {
        return Err(hr);
    }
    Ok((desc, lr))
}

fn unlock_surface(surface: u32) -> u32 {
    rt::private(id("IDirect3DSurface9", "UnlockRect"), &[0, surface])
}

/// NC-2: an A8R8G8B8 surface that is no render target, power-of-two sides no larger than the
/// display mode and a hot spot inside it; the cursor is made here from a read-only lock.
fn cursor_properties(c: &Companion, x: u32, y: u32, surface: u32) -> u32 {
    use windows::Win32::UI::WindowsAndMessaging::{DestroyCursor, HCURSOR, SetCursor};
    if handle_of(surface) == 0 {
        return INVALIDCALL;
    }
    let (desc, lr) = match lock_surface(surface, c::lock::READONLY) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (w, h) = (desc.Width, desc.Height);
    let mode = crate::com::sysmodes::current();
    let refused = desc.Format.0 != d3dfmt::A8R8G8B8
        || desc.Usage & c::usage::RENDERTARGET != 0
        || x >= w
        || y >= h
        || !w.is_power_of_two()
        || !h.is_power_of_two()
        || w > mode.width
        || h > mode.height
        || lr.Pitch < 4 * w as i32;
    let handle = (!refused)
        .then(|| {
            let rows = (lr.Pitch as usize) * (h as usize - 1) + w as usize * 4;
            let mut px = vec![0u8; rows];
            rt::InProc.read(lr.pBits as usize as u32, &mut px).ok()?;
            make_cursor(&px, lr.Pitch as usize, w, h, x, y)
        })
        .flatten();
    let unlocked = unlock_surface(surface);
    let Some(handle) = handle.filter(|_| (unlocked as i32) >= 0) else {
        if let Some(h) = handle {
            // SAFETY: the cursor just made, never selected.
            let _ = unsafe { DestroyCursor(HCURSOR(h as *mut c_void)) };
        }
        return INVALIDCALL;
    };
    let mut cur = c.cursor.lock().unwrap_or_else(|e| e.into_inner());
    let old = std::mem::replace(&mut cur.handle, handle);
    if cur.visible && cur.handle != 0 {
        // SAFETY: plain Win32 call with the cursor just made.
        unsafe { SetCursor(Some(HCURSOR(cur.handle as *mut c_void))) };
    }
    if old != 0 {
        // SAFETY: the cursor this device made before, no longer selected.
        let _ = unsafe { DestroyCursor(HCURSOR(old as *mut c_void)) };
    }
    0
}

fn show_cursor(c: &Companion, show: bool) -> u32 {
    use windows::Win32::UI::WindowsAndMessaging::{HCURSOR, SetCursor};
    let mut cur = c.cursor.lock().unwrap_or_else(|e| e.into_inner());
    let was = cur.visible;
    if cur.handle != 0 {
        cur.visible = show;
        // SAFETY: plain Win32 calls with this device's cursor (or none: hidden).
        unsafe {
            if cur.visible {
                SetCursor(Some(HCURSOR(cur.handle as *mut c_void)));
            } else if was {
                SetCursor(None);
            }
        }
    }
    u32::from(was)
}

/// IDirect3DSurface9::GetDC: the GDI work here over the surface's native lock, held until
/// ReleaseDC (or until the surface's teardown deletes the DC).
fn get_dc(surface: u32, out: u32) -> u32 {
    use windows::Wdk::Graphics::Direct3D::{D3DKMT_CREATEDCFROMMEMORY, D3DKMTCreateDCFromMemory};
    use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteDC};
    let handle = handle_of(surface);
    if out == 0 || handle == 0 || dcs().iter().any(|d| d.surface == handle) {
        return INVALIDCALL;
    }
    let mut dev = 0u32;
    let hr = rt::private(
        id("IDirect3DResource9", "GetDevice"),
        &[0, surface, std::ptr::from_mut(&mut dev) as usize as u32],
    );
    if (hr as i32) < 0 || dev == 0 {
        return INVALIDCALL;
    }
    let device = handle_of(dev);
    release_face(dev);
    let (desc, lr) = match lock_surface(surface, 0) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // SAFETY: a memory DC for D3DKMTCreateDCFromMemory's device DC, deleted after.
    let dev_dc = unsafe { CreateCompatibleDC(None) };
    let mut k = D3DKMT_CREATEDCFROMMEMORY {
        pMemory: lr.pBits,
        Format: windows::Wdk::Graphics::Direct3D::D3DDDIFORMAT(desc.Format.0),
        Width: desc.Width,
        Height: desc.Height,
        Pitch: lr.Pitch as u32,
        hDeviceDc: dev_dc,
        ..Default::default()
    };
    // SAFETY: the locked copy (stable until ReleaseDC unlocks it) of Pitch-byte rows.
    let status = unsafe { D3DKMTCreateDCFromMemory(&mut k) };
    // SAFETY: the DC created above.
    unsafe {
        let _ = DeleteDC(dev_dc);
    }
    if status.is_err() || k.hDc.is_invalid() {
        unlock_surface(surface);
        return INVALIDCALL;
    }
    let hdc = k.hDc.0 as usize;
    if rt::InProc.write(out, &(hdc as u32).to_le_bytes()).is_err() {
        destroy(&Dc {
            surface: handle,
            device,
            hdc,
            bitmap: k.hBitmap.0 as usize,
        });
        unlock_surface(surface);
        return INVALIDCALL;
    }
    dcs().push(Dc {
        surface: handle,
        device,
        hdc,
        bitmap: k.hBitmap.0 as usize,
    });
    0
}

fn release_dc(surface: u32, hdc: u32) -> u32 {
    let handle = handle_of(surface);
    let d = {
        let mut l = dcs();
        let Some(i) = l
            .iter()
            .position(|d| d.surface == handle && d.hdc as u32 == hdc && handle != 0)
        else {
            return INVALIDCALL;
        };
        l.swap_remove(i)
    };
    destroy(&d);
    unlock_surface(surface)
}

/// d3d8.rs's one downcast (§4 item 10): when the Direct3D 8 device's inner device is a native face,
/// the converted declaration is made by the private CREATE_CONVERTED_DECL. None: not a face.
pub(crate) fn converted_declaration(
    dev: *mut c_void,
    els: &[u8],
    out: &mut *mut c_void,
) -> Option<i32> {
    let face = dev as usize as u32;
    of_device(face)?;
    let mut made = 0u32;
    let rec = [
        els.as_ptr() as usize as u32,
        u32::try_from(els.len()).ok()?,
        std::ptr::from_mut(&mut made) as usize as u32,
    ];
    const _: () = assert!(
        d9::private::converted_decl::ELEMENTS == 0
            && d9::private::converted_decl::LEN == 4
            && d9::private::converted_decl::OUT == 8
    );
    let hr = rt::private(
        u32::from(d9::private::CREATE_CONVERTED_DECL),
        &[0, face, rec.as_ptr() as usize as u32],
    ) as i32;
    if hr >= 0 {
        *out = made as usize as *mut c_void;
    }
    Some(hr)
}

#[cfg(test)]
pub(crate) fn live_count() -> usize {
    live().len()
}

#[cfg(test)]
pub(crate) fn fs_of(face: u32) -> Option<(u32, u32)> {
    let c = of_device(face)?;
    Some((c.block, c.id))
}

#[cfg(test)]
pub(crate) fn by_id_live(id: u32) -> bool {
    live().iter().any(|c| c.id == id)
}
