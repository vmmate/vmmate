//! Swap chains (W3b): IDXGIFactory::CreateSwapChain and IDXGIFactory2::CreateSwapChainForHwnd,
//! IDXGISwapChain..4 and Present, from their 32-bit guest arguments. The behaviour reference is
//! com.rs's Factory_Impl::make_swap_chain_ex and SwapChain_Impl (window swap chains on a D3D11
//! device; composition and D3D12 swap chains stay i686).
//!
//! - **Ownership.** A swap chain is an object of its DEVICE's lock domain (add_child: one public
//!   count on the device, as com.rs's SwapChain holds its device). It holds one public count on
//!   its factory across domains (dxgi.rs's header: taken under the factory lock at creation, which
//!   takes the factory lock and then the device lock; given back lock-free by
//!   [give_back_factory]). Its buffers are Texture2D objects of the device, held by it (a native
//!   hold, like com.rs's hidden refs::Kept slot), created on first use (GetBuffer or Present).
//! - **Present never blocks (design item 6).** com.rs records the Present and then waits for the
//!   frame-latency ticket. Here the call first asks the recorder whether that Present would wait
//!   ([crate::recorder::Recorder::next_present_wait]); if so it stops with [Stop::Fence] before
//!   anything is recorded, the wait stub waits for that fence, and the retry finds the frame
//!   completed and records without waiting. The stream is the same commands in the same order.
//! - **Not native:** com.rs's CPU frame pacer against the virtual display (FramePacer's sleeps),
//!   the desktop (winemac) GDI read-back and window-layer setup, the headless winemagic present
//!   without an executor, gamma and HDR state, and the frame-latency waitable object (a Win32
//!   handle): see the hand-back.

use std::sync::OnceLock;

use vmmate_d3d_w64abi::host_query;
use vmmate_gpucmd::cmd::{self as gc, present_flags as pf};

use crate::call::{Res, Stop, hr};
use crate::device::{add_child, lock_of, parts};
use crate::dxgi::{self, display, face_for_iid, locked, query_locked, read_iid};
use crate::guest::Guest;
use crate::objects::{Obj, SwapChain, Texture};
use crate::resdesc::Tex;
use crate::resource::{probe_out, put_out};
use crate::table::{Guard, Handle, Kind, Table};

/// DXGI_SWAP_EFFECT values.
pub mod effect {
    pub const DISCARD: u32 = 0;
    pub const SEQUENTIAL: u32 = 1;
    pub const FLIP_SEQUENTIAL: u32 = 3;
    pub const FLIP_DISCARD: u32 = 4;
}

/// DXGI_SWAP_CHAIN_FLAG_GDI_COMPATIBLE: the buffers take GetDC, which native mode does not cover.
pub const FLAG_GDI_COMPATIBLE: u32 = 0x4;
/// DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.
pub const FLAG_WAITABLE: u32 = 0x40;
/// DXGI_PRESENT_TEST.
pub const PRESENT_TEST: u32 = 0x1;
/// DXGI_PRESENT_DO_NOT_WAIT: a Present that would wait answers DXGI_ERROR_WAS_STILL_DRAWING.
pub const PRESENT_DO_NOT_WAIT: u32 = 0x8;
/// The device's frame latency when the app set none (vblank::DEFAULT_MAX_LATENCY).
pub const DEFAULT_MAX_LATENCY: u32 = 3;
/// vblank::MAX_FRAME_LATENCY and WAITABLE_MIN_GPU_FRAMES.
pub const MAX_FRAME_LATENCY: u32 = 16;
pub const WAITABLE_MIN_GPU_FRAMES: u32 = 2;

/// Indexes of [SwapChain::desc] (DXGI_SWAP_CHAIN_DESC1's words).
pub mod d {
    pub const WIDTH: usize = 0;
    pub const HEIGHT: usize = 1;
    pub const FORMAT: usize = 2;
    pub const SAMPLES: usize = 4;
    pub const QUALITY: usize = 5;
    pub const USAGE: usize = 6;
    pub const COUNT: usize = 7;
    pub const SCALING: usize = 8;
    pub const EFFECT: usize = 9;
    pub const FLAGS: usize = 11;
}

/// D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE.
const BIND_BUFFER: u32 = 0x20 | 0x8;

/// VMMATE_FRAME_LATENCY's LQ1 bounds (vblank::lq1).
fn lq1() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        use vmmate_gpucmd::latency::{DEEP_DEPTH, ENV, Mode};
        matches!(
            Mode::parse(vmmate_brand::var(ENV).ok().as_deref()),
            Mode::Adaptive | Mode::Fixed(DEEP_DEPTH)
        )
    })
}

/// Frames a Present may leave in flight (com.rs gpu_latency, vblank::gpu_frames): a waitable swap
/// chain's own latency with LQ1, else the device's (0: the default).
pub fn gpu_frames(device: u32, chain: Option<u32>, lq1: bool) -> u32 {
    let device = if device == 0 {
        DEFAULT_MAX_LATENCY
    } else {
        device
    };
    match chain {
        Some(n) if lq1 => n.clamp(WAITABLE_MIN_GPU_FRAMES, MAX_FRAME_LATENCY),
        _ => device,
    }
}

/// The Present's flags on the wire: DXGI's plus the swap chain's scaling (com.rs wire_flags).
pub fn wire_flags(scaling: u32, flags: u32) -> u32 {
    let mode = match scaling {
        1 => pf::SCALE_NONE,
        2 => pf::SCALE_ASPECT,
        _ => pf::SCALE_STRETCH,
    };
    pf::with_scaling(flags, mode)
}

/// `VMMATE_GPU_PROFILE` set (vmmate-gpu's shader::profiling): each swap chain's first Present
/// names its description and the buffer model its Presents carry (FLIP_*, the executor's
/// zero-copy presents).
fn profiling() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_brand::var_os("VMMATE_GPU_PROFILE").is_some())
}

fn refuse(what: &str) -> u32 {
    use std::sync::Mutex;
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut s = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !s.iter().any(|x| x == what) {
        s.push(what.to_string());
        eprintln!("vmmate-d3d-ndll: refused (native mode): {what}");
    }
    hr::E_INVALIDARG
}

/// Give back a swap chain's count on its factory (its destroy, under the device lock): a
/// lock-free decrement of the factory's count word; at 0 the factory's crossing is queued for
/// after the device lock (dxgi::run_deferred).
pub fn give_back_factory(sc: &SwapChain) {
    dxgi::give_back(sc.factory, sc.factory_count);
}

/// IDXGIFactory::CreateSwapChain(device, desc, out): DXGI_SWAP_CHAIN_DESC (60 bytes) as a
/// DESC1 with STRETCH scaling; created with fullscreen = false (the i686 shim enters fullscreen
/// afterwards when Windowed is FALSE).
pub fn create_swap_chain(
    t: &Table,
    g: &impl Guest,
    f: Handle,
    device: u32,
    desc: u32,
    out: u32,
) -> Res {
    if desc == 0 || device == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let w = g.read_words::<15>(desc)?;
    let d1 = [
        w[0], w[1], w[4], 0, w[7], w[8], w[9], w[10], 0, w[13], 0, w[14],
    ];
    let full = [w[2], w[3], w[5], w[6], w[12]];
    make(t, g, f, device, w[11], d1, full, out)
}

/// IDXGIFactory2::CreateSwapChainForHwnd(device, hwnd, desc1, fullscreen desc, restrict, out).
#[allow(
    clippy::too_many_arguments,
    reason = "the method's arguments, the table and the guest"
)]
pub fn create_swap_chain_for_hwnd(
    t: &Table,
    g: &impl Guest,
    f: Handle,
    device: u32,
    hwnd: u32,
    desc: u32,
    full: u32,
    _restrict: u32,
    out: u32,
) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    if desc == 0 || device == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let d1 = g.read_words::<12>(desc)?;
    let full = if full == 0 {
        [0; 5]
    } else {
        g.read_words::<5>(full)?
    };
    make(t, g, f, device, hwnd, d1, full, out)
}

/// The swap chain both creations make (com.rs make_swap_chain_ex).
#[allow(
    clippy::too_many_arguments,
    reason = "the creation's arguments, the table and the guest"
)]
fn make(
    t: &Table,
    g: &impl Guest,
    f: Handle,
    device: u32,
    hwnd: u32,
    mut desc: [u32; 12],
    full: [u32; 5],
    out: u32,
) -> Res {
    let fx = desc[d::EFFECT];
    let n = desc[d::COUNT];
    let flip = matches!(fx, effect::FLIP_SEQUENTIAL | effect::FLIP_DISCARD);
    if !matches!(
        fx,
        effect::DISCARD | effect::SEQUENTIAL | effect::FLIP_SEQUENTIAL | effect::FLIP_DISCARD
    ) || n == 0
        || n > 16
        || (flip && n < 2)
    {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    if desc[d::WIDTH] == 0 || desc[d::HEIGHT] == 0 {
        let Some(size) = window_size(hwnd)? else {
            return Ok(hr::DXGI_ERROR_INVALID_CALL);
        };
        (desc[d::WIDTH], desc[d::HEIGHT]) = size;
    }
    if desc[d::FORMAT] == 0 {
        desc[d::FORMAT] = dxgi::FORMAT_BGRA8;
    }
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    probe_out(g, out)?;
    let Some((dev, peek)) = t.resolve(g, device) else {
        return Ok(refuse("CreateSwapChain on a device that is not native"));
    };
    if peek.kind != Kind::Device {
        return Ok(refuse("CreateSwapChain on a device that is not native"));
    }
    if desc[d::FLAGS] & FLAG_GDI_COMPATIBLE != 0 {
        return Ok(refuse("CreateSwapChain with GDI-compatible buffers"));
    }
    let mut fguard = match locked(t, f, Kind::Factory)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let factory_count = fguard.objs().body(f).map_or(0, |(_, b)| b.faces.count);
    let mut dguard = match locked(t, dev, Kind::Device)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let sc = SwapChain {
        device: dev,
        factory: f,
        factory_count,
        window: hwnd,
        buffers: Vec::new(),
        desc,
        full,
        fullscreen: false,
        target: Handle(0),
        background: [0; 4],
        source: (0, 0),
        waitable_latency: (desc[d::FLAGS] & FLAG_WAITABLE != 0).then_some(1),
        presents: 0,
        present_vblank: 0,
        turns: Default::default(),
    };
    match add_child(
        g,
        &mut dguard,
        Kind::SwapChain,
        Obj::SwapChain(Box::new(sc)),
        0,
    ) {
        Ok((_, faces)) => {
            fguard.objs().add_ref(f);
            put_out(g, out, faces.first);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

/// f on the swap chain's payload in its locked device domain (None: sc is not a live swap chain).
fn chain<R>(guard: &mut Guard<'_>, sc: Handle, f: impl FnOnce(&mut SwapChain) -> R) -> Option<R> {
    match guard.objs().get_mut(sc, Kind::SwapChain) {
        Some(Obj::SwapChain(s)) => Some(f(s)),
        _ => None,
    }
}

/// Buffer i of the swap chain (com.rs back_buffer / new_back_texture, and GetBuffer's sequential
/// buffers): the existing one, or a new Texture2D (DEFAULT, render target and shader resource,
/// one mip, one sample), held by the swap chain. Ok((handle, new)): a new one has public count 1,
/// the caller's hand-out.
fn buffer(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    sc: Handle,
    i: usize,
) -> Result<(Handle, bool), u32> {
    let (desc, existing) = chain(guard, sc, |s| {
        (s.desc, s.buffers.get(i).copied().unwrap_or(Handle(0)))
    })
    .ok_or(hr::E_INVALIDARG)?;
    if guard.objs().kind(existing) == Some(Kind::Texture2D) {
        return Ok((existing, false));
    }
    let (w, h, format) = (desc[d::WIDTH], desc[d::HEIGHT], desc[d::FORMAT]);
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return Err(hr::E_INVALIDARG);
    }
    let (st, _) = parts(guard).ok_or(hr::DXGI_ERROR_DEVICE_REMOVED)?;
    let pitch = crate::format::row_pitch(format, w);
    let rows = crate::format::row_count(format, h);
    let keep = crate::retire2::keeps_shadow(crate::retire2::on(), st.executor, 0, 0, 0);
    let shadow = if keep {
        vec![0u8; pitch as usize * rows as usize]
    } else {
        Vec::new()
    };
    let stored = crate::format::stored_format(format, crate::format::a8_as_r8());
    let r = st.recorder.as_mut().ok_or(hr::DXGI_ERROR_DEVICE_REMOVED)?;
    let id = r.create_texture2d(
        gc::Texture2DDesc {
            width: w,
            height: h,
            mip_levels: 1,
            array_size: 1,
            format: stored,
            sample_count: 1,
            sample_quality: 0,
            usage: 0,
            bind_flags: BIND_BUFFER,
            cpu_access: 0,
            misc_flags: 0,
        },
        &[],
    );
    let obj = Obj::Texture(Box::new(Texture {
        id,
        desc: Tex {
            dims: 2,
            width: w,
            height: h,
            depth: 1,
            mips: 1,
            array: 1,
            format,
            samples: 1,
            quality: 0,
            usage: 0,
            bind: BIND_BUFFER,
            cpu: 0,
            misc: 0,
            ..Default::default()
        },
        pitch,
        backbuffer: i == 0,
        shadow,
        ctx: Default::default(),
    }));
    let (t2d, _) = add_child(g, guard, Kind::Texture2D, obj, id)?;
    guard.objs().hold(t2d);
    chain(guard, sc, |s| {
        if s.buffers.len() <= i {
            s.buffers.resize(i + 1, Handle(0));
        }
        s.buffers[i] = t2d;
    });
    Ok((t2d, true))
}

/// IDXGISwapChain::GetBuffer(i, riid, out): buffer 0, or buffers 1.. of sequential swap chains.
pub fn get_buffer(t: &Table, g: &impl Guest, sc: Handle, i: u32, riid: u32, out: u32) -> Res {
    let iid = read_iid(g, riid)?;
    if iid.is_some() {
        probe_out(g, out)?;
    }
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    if i > 0 {
        let desc = chain(&mut guard, sc, |s| s.desc).unwrap_or_default();
        if !matches!(
            desc[d::EFFECT],
            effect::SEQUENTIAL | effect::FLIP_SEQUENTIAL
        ) || i >= desc[d::COUNT]
        {
            return Ok(hr::DXGI_ERROR_INVALID_CALL);
        }
    }
    chain(&mut guard, sc, |s| s.turns.get_buffer(i));
    let (h, new) = match buffer(g, &mut guard, sc, i as usize) {
        Ok(x) => x,
        Err(e) => return Ok(e),
    };
    if !new {
        return Ok(query_locked(g, &mut guard, h, iid, out));
    }
    let dev = guard.handle();
    let mut objs = guard.objs();
    let face = iid
        .filter(|_| out != 0)
        .and_then(|iid| face_for_iid(&objs, h, &iid));
    if let Some(face) = face {
        put_out(g, out, face);
        return Ok(hr::S_OK);
    }
    // the buffer stays the swap chain's; the creation's hand-out count goes back
    objs.keep_internal(h, dev);
    Ok(if iid.is_none() || out == 0 {
        hr::E_POINTER
    } else {
        hr::E_NOINTERFACE
    })
}

/// Window hwnd's client size, each at least 1: the display's when it knows (tests), else the i686
/// side's GetClientRect through a HOST query (rev 2.9; nothing may be committed before this).
/// Ok(None): GetClientRect failed (an invalid window).
pub fn window_size(hwnd: u32) -> Res<Option<(u32, u32)>> {
    if let Some(s) = display().client_size(hwnd) {
        return Ok(Some(s));
    }
    match crate::ctx::call::host_answer(host_query::CLIENT_SIZE) {
        Some(0) => Ok(None),
        Some(v) => Ok(Some((v & 0xffff, v >> 16))),
        None => Err(Stop::Host {
            hwnd,
            query: host_query::CLIENT_SIZE,
        }),
    }
}

/// One dirty rectangle of DXGI_PRESENT_PARAMETERS (left, top, right, bottom).
type Rect = [i32; 4];

/// IDXGISwapChain::Present(sync, flags) (params 0) and IDXGISwapChain1::Present1(sync, flags,
/// params): the back buffer presented into the window, never blocking ([Stop::Fence]).
pub fn present(t: &Table, g: &impl Guest, sc: Handle, sync: u32, flags: u32, params: u32) -> Res {
    let rects: Option<Vec<Rect>> = if params == 0 {
        None
    } else {
        let [n, at, scroll, _] = g.read_words::<4>(params)?;
        if n == 0 || at == 0 || scroll != 0 {
            None
        } else {
            let mut b = vec![0u8; n.min(4096) as usize * 16];
            g.read(at, &mut b)?;
            Some(
                b.as_chunks::<16>()
                    .0
                    .iter()
                    .map(|r| {
                        let w = |i: usize| i32::from_le_bytes([r[i], r[i + 1], r[i + 2], r[i + 3]]);
                        [w(0), w(4), w(8), w(12)]
                    })
                    .collect(),
            )
        }
    };
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    if flags & PRESENT_TEST != 0 {
        return Ok(hr::S_OK);
    }
    let Some((desc, hwnd, waitable)) =
        chain(&mut guard, sc, |s| (s.desc, s.window, s.waitable_latency))
    else {
        return Ok(hr::E_INVALIDARG);
    };
    {
        let Some((st, _)) = parts(&mut guard) else {
            return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
        };
        let latency = gpu_frames(st.max_latency, waitable, lq1());
        let Some(r) = st.recorder.as_mut() else {
            return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
        };
        // the executor removed the device (`VMMATE_GPU_REMOVE_LATCH`), as com.rs's Present
        if r.gpu_removed() {
            return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
        }
        r.set_frames_in_flight(latency);
        crate::budget::note(r);
        if let Some(fence) = r.next_present_wait() {
            if flags & PRESENT_DO_NOT_WAIT != 0 {
                return Ok(hr::DXGI_ERROR_WAS_STILL_DRAWING);
            }
            return Err(Stop::Fence(fence, st.ctx.wait_handle));
        }
    }
    let Ok((tex, new)) = buffer(g, &mut guard, sc, 0) else {
        return Ok(hr::S_OK);
    };
    if new {
        // the buffer stays the swap chain's; the creation's hand-out count goes back (GetBuffer's)
        let dev = guard.handle();
        let mut objs = guard.objs();
        objs.keep_internal(tex, dev);
    }
    let id = match guard.objs().get(tex, Kind::Texture2D) {
        Some(Obj::Texture(x)) => x.id,
        _ => return Ok(hr::S_OK),
    };
    let region = rects
        .filter(|_| desc[d::EFFECT] != effect::DISCARD)
        .and_then(|r| crate::recorder::dirty_bounds(&r, desc[d::WIDTH], desc[d::HEIGHT]));
    let Some((flip, first)) = chain(&mut guard, sc, |s| {
        s.turns.present(region.is_some());
        let flip = s.turns.model(false, false, desc[d::EFFECT], desc[d::COUNT]);
        (flip, s.presents == 0)
    }) else {
        return Ok(hr::E_INVALIDARG);
    };
    if first && profiling() {
        eprintln!(
            "vmmate-d3d-ndll: swap chain {:#x} first Present: {}x{} format {} samples {} buffers {} effect {} flags {:#x}: flip model {flip}",
            hwnd,
            desc[d::WIDTH],
            desc[d::HEIGHT],
            desc[d::FORMAT],
            desc[d::SAMPLES],
            desc[d::COUNT],
            desc[d::EFFECT],
            desc[d::FLAGS],
        );
    }
    {
        let Some((st, _)) = parts(&mut guard) else {
            return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
        };
        let Some(r) = st.recorder.as_mut() else {
            return Ok(hr::DXGI_ERROR_DEVICE_REMOVED);
        };
        r.time_present_waits(crate::pwait::on());
        r.present_region(
            id,
            u64::from(hwnd),
            sync,
            pf::with_flip(wire_flags(desc[d::SCALING], flags), flip),
            region,
        );
    }
    let disp = display();
    let (vblank, _) = disp.vblank(disp.now_ns());
    chain(&mut guard, sc, |s| {
        s.presents = s.presents.wrapping_add(1);
        s.present_vblank = vblank + u64::from(sync.min(4));
    });
    Ok(hr::S_OK)
}

/// IDXGISwapChain::ResizeBuffers(count, w, h, format, flags) and IDXGISwapChain3::ResizeBuffers1
/// (its node masks and queues ignored, as com.rs): DXGI_ERROR_INVALID_CALL while any buffer is
/// referenced beyond the swap chain's own hold (the app's references, views, bindings).
#[allow(
    clippy::too_many_arguments,
    reason = "the method's arguments, the table and the guest"
)]
pub fn resize_buffers(
    t: &Table,
    g: &impl Guest,
    sc: Handle,
    count: u32,
    w: u32,
    h: u32,
    format: u32,
    flags: u32,
) -> Res {
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let Some((desc, hwnd, buffers)) =
        chain(&mut guard, sc, |s| (s.desc, s.window, s.buffers.clone()))
    else {
        return Ok(hr::E_INVALIDARG);
    };
    let flip = matches!(
        desc[d::EFFECT],
        effect::FLIP_SEQUENTIAL | effect::FLIP_DISCARD
    );
    if count != 0 && (count > 16 || (flip && count < 2)) {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    if flags & FLAG_GDI_COMPATIBLE != 0 {
        return Ok(refuse("ResizeBuffers to GDI-compatible buffers"));
    }
    {
        let objs = guard.objs();
        let busy = buffers.iter().any(|&b| {
            objs.body(b)
                .is_some_and(|(_, x)| x.holds > 1 || objs.public(b).unwrap_or(0) > 0)
        });
        if busy {
            return Ok(hr::DXGI_ERROR_INVALID_CALL);
        }
    }
    let (w, h) = if w == 0 || h == 0 {
        match window_size(hwnd)? {
            Some(size) => size,
            None => return Ok(hr::DXGI_ERROR_INVALID_CALL),
        }
    } else {
        (w, h)
    };
    chain(&mut guard, sc, |s| {
        s.desc[d::WIDTH] = w;
        s.desc[d::HEIGHT] = h;
        if count != 0 {
            s.desc[d::COUNT] = count;
        }
        if format != 0 {
            s.desc[d::FORMAT] = format;
        }
        s.desc[d::FLAGS] = flags;
        s.buffers.clear();
        s.turns.resize();
    });
    for b in buffers {
        let gone = {
            let mut objs = guard.objs();
            objs.unhold(b) == Some(0) && objs.unused(b)
        };
        if gone {
            crate::device::destroy(g, &mut guard, b);
        }
    }
    Ok(hr::S_OK)
}

/// IDXGISwapChain::GetDesc(out): DXGI_SWAP_CHAIN_DESC (60 bytes), the display's refresh rate.
pub fn get_desc(t: &Table, g: &impl Guest, sc: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let hz = display().hz();
    let Some(words) = chain(&mut guard, sc, |s| {
        let x = s.desc;
        [
            x[d::WIDTH],
            x[d::HEIGHT],
            hz,
            1,
            x[d::FORMAT],
            0,
            0,
            x[d::SAMPLES],
            x[d::QUALITY],
            x[d::USAGE],
            x[d::COUNT],
            s.window,
            u32::from(!s.fullscreen),
            x[d::EFFECT],
            x[d::FLAGS],
        ]
    }) else {
        return Ok(hr::E_INVALIDARG);
    };
    drop(guard);
    write_words(g, out, &words)
}

fn write_words(g: &impl Guest, out: u32, words: &[u32]) -> Res {
    let b: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    g.write(out, &b)?;
    Ok(hr::S_OK)
}

/// A u32 the swap chain answers (GetDesc1's words, GetHwnd, GetLastPresentCount, ...), with the
/// retval guard: null out is DXGI_ERROR_INVALID_CALL.
fn answer(
    t: &Table,
    g: &impl Guest,
    sc: Handle,
    out: u32,
    f: impl FnOnce(&SwapChain) -> Result<Vec<u32>, u32>,
) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let words = match chain(&mut guard, sc, |s| f(s)) {
        Some(Ok(w)) => w,
        Some(Err(e)) => return Ok(e),
        None => return Ok(hr::E_INVALIDARG),
    };
    drop(guard);
    write_words(g, out, &words)
}

/// IDXGISwapChain1::GetDesc1(out): the DXGI_SWAP_CHAIN_DESC1 words (48 bytes).
pub fn get_desc1(t: &Table, g: &impl Guest, sc: Handle, out: u32) -> Res {
    answer(t, g, sc, out, |s| Ok(s.desc.to_vec()))
}

/// IDXGISwapChain1::GetFullscreenDesc(out): creation's fullscreen words with Windowed = !fullscreen
/// (com/gamma.rs: E_NOTIMPL with VMMATE_GAMMA off; null out is E_INVALIDARG per retval_guards).
pub fn get_fullscreen_desc(t: &Table, g: &impl Guest, sc: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    if !vmmate_switches::GAMMA.on() {
        return Ok(hr::E_NOTIMPL);
    }
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let Some(full) = chain(&mut guard, sc, |s| {
        let mut f = s.full;
        f[4] = u32::from(!s.fullscreen);
        f
    }) else {
        return Ok(hr::E_INVALIDARG);
    };
    drop(guard);
    write_words(g, out, &full)
}

/// IDXGISwapChain1::SetBackgroundColor(pColor): stores DXGI_RGBA (4 words), null is E_INVALIDARG.
pub fn set_background_color(t: &Table, g: &impl Guest, sc: Handle, color: u32) -> Res {
    if color == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let c = g.read_words::<4>(color)?;
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    chain(&mut guard, sc, |s| s.background = c);
    Ok(hr::S_OK)
}

/// IDXGISwapChain1::GetBackgroundColor(out): the stored 4 DXGI_RGBA words.
pub fn get_background_color(t: &Table, g: &impl Guest, sc: Handle, out: u32) -> Res {
    answer(t, g, sc, out, |s| Ok(s.background.to_vec()))
}

/// IDXGISwapChain1::SetRotation(rotation): only UNSPECIFIED (0) or IDENTITY (1), as com.rs.
pub fn set_rotation(t: &Table, sc: Handle, rotation: u32) -> Res {
    if let Err(e) = locked(t, sc, Kind::SwapChain)? {
        return Ok(e);
    }
    Ok(if rotation <= 1 {
        hr::S_OK
    } else {
        hr::DXGI_ERROR_INVALID_CALL
    })
}

/// IDXGISwapChain1::GetRotation(out): DXGI_MODE_ROTATION_IDENTITY (1).
pub fn get_rotation(t: &Table, g: &impl Guest, sc: Handle, out: u32) -> Res {
    answer(t, g, sc, out, |_| Ok(vec![1]))
}

/// IDXGISwapChain2::SetSourceSize(w, h): non-zero and within the swap chain's dimensions.
pub fn set_source_size(t: &Table, sc: Handle, w: u32, h: u32) -> Res {
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    Ok(chain(&mut guard, sc, |s| {
        if w == 0 || h == 0 || w > s.desc[d::WIDTH] || h > s.desc[d::HEIGHT] {
            return hr::E_INVALIDARG;
        }
        s.source = (w, h);
        hr::S_OK
    })
    .unwrap_or(hr::E_INVALIDARG))
}

/// IDXGISwapChain2::GetSourceSize(pw, ph): stored source size, or the buffer's size if unset.
pub fn get_source_size(t: &Table, g: &impl Guest, sc: Handle, pw: u32, ph: u32) -> Res {
    if pw == 0 || ph == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let Some((sw, sh)) = chain(&mut guard, sc, |s| {
        if s.source.0 == 0 {
            (s.desc[d::WIDTH], s.desc[d::HEIGHT])
        } else {
            s.source
        }
    }) else {
        return Ok(hr::E_INVALIDARG);
    };
    drop(guard);
    g.write_u32(pw, sw)?;
    g.write_u32(ph, sh)?;
    Ok(hr::S_OK)
}

/// IDXGISwapChain2::SetMatrixTransform / GetMatrixTransform: composition swap chains only.
pub fn matrix_transform(t: &Table, sc: Handle) -> Res {
    Ok(match locked(t, sc, Kind::SwapChain)? {
        Ok(_) => hr::DXGI_ERROR_INVALID_CALL,
        Err(e) => e,
    })
}

/// IDXGISwapChain3::CheckColorSpaceSupport(cs, out): SDR sRGB (0) reports PRESENT (1), all other
/// colour spaces report 0 (HDR-off and SDR answer).
pub fn check_color_space_support(t: &Table, g: &impl Guest, sc: Handle, cs: u32, out: u32) -> Res {
    answer(t, g, sc, out, |_| Ok(vec![u32::from(cs == 0)]))
}

/// IDXGISwapChain3::SetColorSpace1(cs): SDR sRGB (0) succeeds, all others E_INVALIDARG.
pub fn set_color_space1(t: &Table, sc: Handle, cs: u32) -> Res {
    if let Err(e) = locked(t, sc, Kind::SwapChain)? {
        return Ok(e);
    }
    Ok(if cs == 0 { hr::S_OK } else { hr::E_INVALIDARG })
}

/// IDXGISwapChain4::SetHDRMetaData(type, size, data): HDR-off answer (S_OK).
pub fn set_hdr_meta_data(t: &Table, sc: Handle) -> Res {
    Ok(match locked(t, sc, Kind::SwapChain)? {
        Ok(_) => hr::S_OK,
        Err(e) => e,
    })
}

/// IDXGISwapChain1::GetHwnd(out).
pub fn get_hwnd(t: &Table, g: &impl Guest, sc: Handle, out: u32) -> Res {
    answer(t, g, sc, out, |s| Ok(vec![s.window]))
}

/// IDXGISwapChain::GetLastPresentCount(out): the Presents recorded.
pub fn get_last_present_count(t: &Table, g: &impl Guest, sc: Handle, out: u32) -> Res {
    answer(t, g, sc, out, |s| Ok(vec![s.presents]))
}

/// IDXGISwapChain2::GetMaximumFrameLatency(out): waitable swap chains only.
pub fn get_maximum_frame_latency(t: &Table, g: &impl Guest, sc: Handle, out: u32) -> Res {
    answer(t, g, sc, out, |s| {
        s.waitable_latency
            .map(|n| vec![n])
            .ok_or(hr::DXGI_ERROR_INVALID_CALL)
    })
}

/// IDXGISwapChain2::SetMaximumFrameLatency(n): waitable swap chains only, 1..=16.
pub fn set_maximum_frame_latency(t: &Table, sc: Handle, n: u32) -> Res {
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    Ok(chain(&mut guard, sc, |s| {
        if s.waitable_latency.is_none() || n == 0 || n > MAX_FRAME_LATENCY {
            return hr::DXGI_ERROR_INVALID_CALL;
        }
        s.waitable_latency = Some(n);
        hr::S_OK
    })
    .unwrap_or(hr::E_INVALIDARG))
}

/// IDXGISwapChain2::GetFrameLatencyWaitableObject: no handle natively (eax 0; a waitable object
/// is a Win32 handle the i686 side would have to own, see the hand-back).
pub fn get_frame_latency_waitable_object(t: &Table, sc: Handle) -> Res {
    match locked(t, sc, Kind::SwapChain)? {
        Ok(_) | Err(_) => Ok(0),
    }
}

/// IDXGISwapChain::GetFrameStatistics(out): Presents, the vblank the last one was queued for, the
/// display's vblank count and time now.
pub fn get_frame_statistics(t: &Table, g: &impl Guest, sc: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::E_INVALIDARG);
    }
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let Some((presents, at)) = chain(&mut guard, sc, |s| (s.presents, s.present_vblank)) else {
        return Ok(hr::E_INVALIDARG);
    };
    drop(guard);
    let disp = display();
    let (count, time) = disp.vblank(disp.now_ns());
    g.write(
        out,
        &dxgi::frame_statistics(
            presents,
            at as u32,
            count as u32,
            dxgi::ns_to_qpc(&*disp, time),
        ),
    )?;
    Ok(hr::S_OK)
}

/// IDXGISwapChain::SetFullscreenState(full, target): state setter called by the i686 shim after
/// it changed the window and display mode. Leaving fullscreen with a non-null target is
/// DXGI_ERROR_INVALID_CALL (com/fullscreen.rs); a target that is not a native output is refused.
pub fn set_fullscreen_state(t: &Table, g: &impl Guest, sc: Handle, full: u32, target: u32) -> Res {
    if full == 0 && target != 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    let target = if target == 0 {
        Handle(0)
    } else {
        match t.resolve(g, target) {
            Some((h, p)) if p.kind == Kind::Output => h,
            _ => return Ok(hr::E_INVALIDARG),
        }
    };
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    chain(&mut guard, sc, |s| {
        s.fullscreen = full != 0;
        s.target = if full != 0 { target } else { Handle(0) };
    });
    Ok(hr::S_OK)
}

/// IDXGISwapChain::GetFullscreenState(full, target): either may be null; the target with a native
/// AddRef (taken under the factory's lock once the device's is released).
pub fn get_fullscreen_state(t: &Table, g: &impl Guest, sc: Handle, full: u32, target: u32) -> Res {
    probe_out(g, target)?;
    let (on, tgt) = {
        let mut guard = match locked(t, sc, Kind::SwapChain)? {
            Ok(g) => g,
            Err(e) => return Ok(e),
        };
        match chain(&mut guard, sc, |s| (s.fullscreen, s.target)) {
            Some(x) => x,
            None => return Ok(hr::E_INVALIDARG),
        }
    };
    if full != 0 {
        g.write_u32(full, u32::from(on))?;
    }
    if target != 0
        && tgt.0 != 0
        && let Some(mut fg) = lock_of(t, tgt)?
    {
        let mut objs = fg.objs();
        if objs.kind(tgt) == Some(Kind::Output) {
            dxgi::expose(&mut objs, tgt);
            let face = objs.body(tgt).map_or(0, |(_, b)| b.faces.first);
            put_out(g, target, face);
        }
    }
    Ok(hr::S_OK)
}

/// IDXGISwapChain::GetContainingOutput(out): the device's adapter's output (locked in that
/// adapter's own factory domain, even when it differs from the swap chain's factory; or, when the
/// device has no adapter yet, the swap chain's factory's adapter 0's), with a native AddRef.
pub fn get_containing_output(t: &Table, g: &impl Guest, sc: Handle, out: u32) -> Res {
    if out == 0 {
        return Ok(hr::DXGI_ERROR_INVALID_CALL);
    }
    probe_out(g, out)?;
    let (factory, adapter) = {
        let mut guard = match locked(t, sc, Kind::SwapChain)? {
            Ok(g) => g,
            Err(e) => return Ok(e),
        };
        let Some(f) = chain(&mut guard, sc, |s| s.factory) else {
            return Ok(hr::E_INVALIDARG);
        };
        (f, guard.device().map_or(Handle(0), |d| d.adapter))
    };
    if adapter.0 != 0
        && let Ok(mut ag) = locked(t, adapter, Kind::Adapter)?
    {
        return match dxgi::output_of(g, &mut ag, adapter) {
            Ok(face) => {
                put_out(g, out, face);
                Ok(hr::S_OK)
            }
            Err(e) => Ok(e),
        };
    }
    let mut fg = match locked(t, factory, Kind::Factory)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let (a, temp) = if let Some(a) = dxgi::live_adapter(&mut fg) {
        (a, false)
    } else {
        match dxgi::adapter_new(g, &mut fg) {
            Ok((a, _)) => (a, true),
            Err(e) => return Ok(e),
        }
    };
    let face = dxgi::output_of(g, &mut fg, a);
    if temp && fg.objs().release(a) == Some(0) {
        dxgi::release_locked(g, &mut fg, a);
    }
    match face {
        Ok(face) => {
            put_out(g, out, face);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

/// IDXGIObject::GetParent of a swap chain: its factory (locked after the device is released).
pub fn get_parent(t: &Table, g: &impl Guest, sc: Handle, riid: u32, out: u32) -> Res {
    let iid = read_iid(g, riid)?;
    if iid.is_some() {
        probe_out(g, out)?;
    }
    let factory = {
        let mut guard = match locked(t, sc, Kind::SwapChain)? {
            Ok(g) => g,
            Err(e) => return Ok(e),
        };
        match chain(&mut guard, sc, |s| s.factory) {
            Some(f) => f,
            None => return Ok(hr::E_INVALIDARG),
        }
    };
    let mut fg = match locked(t, factory, Kind::Factory)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    Ok(query_locked(g, &mut fg, factory, iid, out))
}

/// IDXGIDeviceSubObject::GetDevice of a swap chain: its device.
pub fn get_device(t: &Table, g: &impl Guest, sc: Handle, riid: u32, out: u32) -> Res {
    let iid = read_iid(g, riid)?;
    if iid.is_some() {
        probe_out(g, out)?;
    }
    let mut guard = match locked(t, sc, Kind::SwapChain)? {
        Ok(g) => g,
        Err(e) => return Ok(e),
    };
    let dev = guard.handle();
    Ok(query_locked(g, &mut guard, dev, iid, out))
}

#[cfg(test)]
#[path = "swapchain_tests.rs"]
mod tests;
