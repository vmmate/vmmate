//! D9N §6f S2 group 3 (docs/designs/d3d9-wow64-native.md): the native Create* rows (textures,
//! buffers, surfaces, the D3D9Ex surface creators, declarations, shaders, queries and state
//! blocks), ported from com.rs over the compiled-in core and rules. Arguments are copied in
//! before anything is created: a declaration up to D3DDECL_END (at most DECL_READ_MAX elements),
//! shader bytecode in 4 KiB windows up to its end token (at most MAX_SHADER_TOKENS).
//!
//! pSharedHandle (OC-9, OC-9a): the rules and the out pointer's NULL are com.rs's; natively no
//! device of another family can open a resource, so a non-NULL *pSharedHandle in the default pool
//! (a request to open one) is E_INVALIDARG as com.rs answers for a value it never wrote, and a
//! D3D9Ex system-memory resource on app memory keeps its own copy (OM-6a, today's answer without
//! VMMATE_D3D9_COMPAT).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use vmmate_d3d9::format::d3dfmt;
use vmmate_d3d9::fvf::{self, VertexElement};
use vmmate_d3d9::resource as rules;

use crate::call::{Res, hr};
use crate::d3d9::core::{self as c, Decl9, Image, ImageDesc, ImageKind, Shader9, pool, usage};
use crate::d3d9::stateblock as sb;
use crate::d9dev::{D3DERR_INVALIDCALL, Obj9, Query9, StateBlock9, Surf9, Tex9, new_object, parts};
use crate::d9dispatch::Handler9;
use crate::d9state::{put_face, with_holds};
use crate::guest::{Fault, Guest};
use crate::table::{Guard, Handle, Kind, Table};

/// D3DERR_NOTAVAILABLE.
pub const D3DERR_NOTAVAILABLE: u32 = 0x8876_086a;
/// The longest shader com.rs reads (sm::measure's bound, in tokens).
pub const MAX_SHADER_TOKENS: usize = 1 << 20;
/// Tokens per bytecode window (4 KiB).
const WINDOW: usize = 1024;

/// The group's rows (and the D3D9Ex surface creators, which share them).
pub fn handler<G: Guest>(iface: &str, name: &str) -> Option<Handler9<G>> {
    let h: Handler9<G> = match (iface, name) {
        ("IDirect3DDevice9", "CreateTexture") => create_texture::<G>,
        ("IDirect3DDevice9", "CreateVolumeTexture") => create_volume_texture::<G>,
        ("IDirect3DDevice9", "CreateCubeTexture") => create_cube_texture::<G>,
        ("IDirect3DDevice9", "CreateVertexBuffer") => {
            |_, g, guard, _, a| create_buffer(g, guard, a, Kind::VertexBuffer9)
        }
        ("IDirect3DDevice9", "CreateIndexBuffer") => {
            |_, g, guard, _, a| create_buffer(g, guard, a, Kind::IndexBuffer9)
        }
        ("IDirect3DDevice9", "CreateRenderTarget") => {
            |_, g, guard, _, a| target(g, guard, a, ImageKind::RenderTarget, 0, false)
        }
        ("IDirect3DDevice9", "CreateDepthStencilSurface") => {
            |_, g, guard, _, a| target(g, guard, a, ImageKind::DepthStencil, 0, false)
        }
        ("IDirect3DDevice9", "CreateOffscreenPlainSurface") => {
            |_, g, guard, _, a| offscreen(g, guard, a, None)
        }
        ("IDirect3DDevice9Ex", "CreateRenderTargetEx") => |_, g, guard, _, a| {
            ex_null_on_failure(
                g,
                a[6],
                target(g, guard, a, ImageKind::RenderTarget, a[8], true),
            )
        },
        ("IDirect3DDevice9Ex", "CreateDepthStencilSurfaceEx") => |_, g, guard, _, a| {
            ex_null_on_failure(
                g,
                a[6],
                target(g, guard, a, ImageKind::DepthStencil, a[8], true),
            )
        },
        ("IDirect3DDevice9Ex", "CreateOffscreenPlainSurfaceEx") => {
            |_, g, guard, _, a| ex_null_on_failure(g, a[4], offscreen(g, guard, a, Some(a[6])))
        }
        ("IDirect3DDevice9", "CreateVertexDeclaration") => create_decl::<G>,
        ("IDirect3DDevice9", "CreateVertexShader") => {
            |_, g, guard, _, a| create_shader(g, guard, a, true)
        }
        ("IDirect3DDevice9", "CreatePixelShader") => {
            |_, g, guard, _, a| create_shader(g, guard, a, false)
        }
        ("IDirect3DDevice9", "CreateQuery") => create_query::<G>,
        ("IDirect3DDevice9", "CreateStateBlock") => create_state_block::<G>,
        ("IDirect3DDevice9", "BeginStateBlock") => begin_state_block::<G>,
        ("IDirect3DDevice9", "EndStateBlock") => end_state_block::<G>,
        _ => return None,
    };
    Some(h)
}

/// The D3D9Ex creators' retval guard: a failure leaves *out NULL.
fn ex_null_on_failure(g: &impl Guest, out: u32, r: Res) -> Res {
    let r = r?;
    if r != hr::S_OK && out != 0 {
        g.write_u32(out, 0)?;
    }
    Ok(r)
}

macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return Ok(e as u32),
        }
    };
}

/// *pSharedHandle is not NULL.
fn shared_set(g: &impl Guest, sh: u32) -> Result<bool, Fault> {
    Ok(sh != 0 && g.read_u32(sh)? != 0)
}

/// com.rs null_out_for_shared (OC-9, OC-9a): a creation with a non-NULL pSharedHandle that fails
/// leaves *out NULL; on D3D9Ex only for a set *pSharedHandle, and the managed pool's textures and
/// buffers keep the value. Set before the creation, which writes over it.
fn null_out_for_shared(
    g: &impl Guest,
    out: u32,
    sh: u32,
    ex: bool,
    managed_keeps: bool,
) -> Res<()> {
    if sh == 0 || out == 0 || (ex && (!shared_set(g, sh)? || managed_keeps)) {
        return Ok(());
    }
    g.write_u32(out, 0)?;
    Ok(())
}

/// The shared-handle rules before a creation in pool: Err is the HRESULT.
fn shared_rules(
    g: &impl Guest,
    sh: u32,
    t: rules::Shared,
    pool_: u32,
    levels: u32,
    ex: bool,
) -> Res<Result<(), u32>> {
    if sh == 0 {
        return Ok(Ok(()));
    }
    let set = shared_set(g, sh)?;
    if let Err(e) = rules::check_shared(t, pool_, levels, set, ex) {
        return Ok(Err(e as u32));
    }
    // OC-9a: no native resource is opened by a value (com.rs: a value it never wrote)
    if set && (pool_ == pool::DEFAULT || t == rules::Shared::Target) {
        return Ok(Err(hr::E_INVALIDARG));
    }
    Ok(Ok(()))
}

/// OC-9: a D3D9Ex default-pool creation that succeeded writes a value into a NULL *pSharedHandle:
/// never NULL and never a kernel handle's value (multiples of 4 below 2^24).
fn write_shared_handle(g: &impl Guest, sh: u32) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    if sh == 0 || g.read_u32(sh) != Ok(0) {
        return;
    }
    let v = 0x4000_0001 | (NEXT.fetch_add(4, Ordering::Relaxed) & 0x3fff_fffc);
    let _ = g.write_u32(sh, v);
}

/// The device's ex bit, or the answer for a device that is gone.
macro_rules! ex {
    ($guard:expr) => {
        match parts($guard) {
            Some((d, _)) => d.ex,
            None => return Ok(D3DERR_INVALIDCALL),
        }
    };
}

/// com.rs new_image: D3D9's format, pool and usage rules, then the image (ms: the multisample
/// type and quality, (0, 0) for one sample).
#[allow(clippy::too_many_arguments, reason = "the D3D9 creation parameters")]
fn new_image(
    guard: &mut Guard<'_>,
    kind: ImageKind,
    (w, h, depth): (u32, u32, u32),
    levels: u32,
    usage_: u32,
    f: u32,
    pool_: u32,
    lockable: bool,
    ms: (u32, u32),
) -> Result<Arc<Image>, u32> {
    let (d, _) = parts(guard).ok_or(D3DERR_INVALIDCALL)?;
    let samples = match ms.0 {
        0 => 1,
        _ => vmmate_d3d9::msaa::samples(f, ms.0, ms.1).map_err(|e| e as u32)?,
    };
    let req = rules::CreateDesc {
        kind: match kind {
            ImageKind::Texture => rules::Kind::Texture,
            ImageKind::Cube => rules::Kind::Cube,
            ImageKind::Volume => rules::Kind::Volume,
            ImageKind::RenderTarget => rules::Kind::RenderTarget,
            ImageKind::DepthStencil => rules::Kind::DepthStencil,
            ImageKind::Offscreen => rules::Kind::Offscreen,
        },
        format: f,
        pool: pool_,
        usage: usage_,
        width: w,
        height: h,
        depth,
        levels,
        ex: d.ex,
    };
    rules::check_create_ext(&req, c::ext9(f)).map_err(|e| e as u32)?;
    let desc = ImageDesc {
        kind,
        d3dfmt: f,
        width: w,
        height: h,
        depth,
        levels,
        usage: usage_,
        pool: pool_,
        samples,
        lockable,
    };
    let mut img =
        c::create_image(d.recorder.as_mut(), &d.core.graveyard, desc).map_err(|e| e as u32)?;
    img.ms = ms;
    Ok(Arc::new(img))
}

/// obj as a new object of kind with public count 1, its face in out.
fn hand_new(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    kind: Kind,
    obj: Obj9,
    out: u32,
) -> Res<Result<Handle, u32>> {
    let dom = guard.handle();
    let Some((d, mut objs)) = parts(guard) else {
        return Ok(Err(D3DERR_INVALIDCALL));
    };
    let slab = d.slab.clone();
    g.write_u32(out, 0)?;
    Ok(match new_object(g, &slab, &mut objs, dom, kind, obj) {
        Ok((h, face)) => {
            put_face(g, out, face);
            Ok(h)
        }
        Err(e) => Err(e),
    })
}

fn done(r: Result<Handle, u32>) -> u32 {
    match r {
        Ok(_) => hr::S_OK,
        Err(e) => e,
    }
}

/// A texture of kind: (w, h, depth), levels, usage, format, pool, out, pSharedHandle.
#[allow(clippy::too_many_arguments, reason = "the D3D9 creation parameters")]
fn texture(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    kind: ImageKind,
    size: (u32, u32, u32),
    levels: u32,
    usage_: u32,
    f: u32,
    pool_: u32,
    out: u32,
    sh: u32,
) -> Res {
    let ex = ex!(guard);
    null_out_for_shared(g, out, sh, ex, pool_ == pool::MANAGED)?;
    let t = match kind {
        ImageKind::Cube => rules::Shared::Cube,
        ImageKind::Volume => rules::Shared::Volume,
        _ => rules::Shared::Texture,
    };
    tri!(shared_rules(g, sh, t, pool_, levels, ex)?);
    let img = tri!(new_image(
        guard,
        kind,
        size,
        levels,
        usage_,
        f,
        pool_,
        false,
        (0, 0)
    ));
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    let k = match kind {
        ImageKind::Cube => Kind::CubeTexture9,
        ImageKind::Volume => Kind::VolumeTexture9,
        _ => Kind::Texture9,
    };
    let r = hand_new(g, guard, k, Obj9::Texture(Box::new(Tex9::new(img))), out)?;
    if r.is_ok() && pool_ == pool::DEFAULT && ex {
        write_shared_handle(g, sh);
    }
    Ok(done(r))
}

fn create_texture<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    texture(
        g,
        guard,
        ImageKind::Texture,
        (a[0], a[1], 1),
        a[2],
        a[3],
        a[4],
        a[5],
        a[6],
        a[7],
    )
}

fn create_volume_texture<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    texture(
        g,
        guard,
        ImageKind::Volume,
        (a[0], a[1], a[2]),
        a[3],
        a[4],
        a[5],
        a[6],
        a[7],
        a[8],
    )
}

fn create_cube_texture<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    texture(
        g,
        guard,
        ImageKind::Cube,
        (a[0], a[0], 1),
        a[1],
        a[2],
        a[3],
        a[4],
        a[5],
        a[6],
    )
}

/// CreateVertexBuffer(len, usage, fvf, pool, out, sh) / CreateIndexBuffer(len, usage, format,
/// pool, out, sh). A static buffer's CPU copy (len bytes) is reserved before anything is made.
fn create_buffer(g: &impl Guest, guard: &mut Guard<'_>, a: &[u32], kind: Kind) -> Res {
    let (len, usage_, f, pool_, out, sh) = (a[0], a[1], a[2], a[3], a[4], a[5]);
    let ex = ex!(guard);
    null_out_for_shared(g, out, sh, ex, pool_ == pool::MANAGED)?;
    tri!(shared_rules(g, sh, rules::Shared::Buffer, pool_, 1, ex)?);
    let index = kind == Kind::IndexBuffer9;
    if index && f != d3dfmt::INDEX16 && f != d3dfmt::INDEX32 {
        return Ok(D3DERR_INVALIDCALL);
    }
    tri!(rules::check_buffer(pool_, usage_, ex));
    if len == 0 || len > 1 << 30 {
        return Ok(D3DERR_INVALIDCALL);
    }
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    if usage_ & usage::DYNAMIC == 0 {
        crate::d9arena::reserve(len as usize, 16)?;
    }
    let (fvf_, ifmt) = if index { (0, f) } else { (f, 0) };
    let b = {
        let Some((d, _)) = parts(guard) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        tri!(c::create_buffer(
            d.recorder.as_mut(),
            &d.core.graveyard,
            len,
            usage_,
            pool_,
            fvf_,
            ifmt
        ))
    };
    Ok(done(hand_new(
        g,
        guard,
        kind,
        Obj9::Buffer(Arc::new(b)),
        out,
    )?))
}

/// A standalone surface object of img, its face in out.
fn standalone(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    img: Arc<Image>,
    out: u32,
) -> Res<Result<Handle, u32>> {
    hand_new(
        g,
        guard,
        Kind::Surface9,
        Obj9::Surface(Box::new(Surf9::new(img, 0, false))),
        out,
    )
}

/// CreateRenderTarget / CreateDepthStencilSurface (w, h, format, ms, quality, lockable or
/// discard, out, sh) and their Ex forms (extra usage, ex_row).
fn target(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    a: &[u32],
    kind: ImageKind,
    extra: u32,
    ex_row: bool,
) -> Res {
    let (w, h, f, ms, q, flag, out, sh) = (a[0], a[1], a[2], a[3], a[4], a[5] != 0, a[6], a[7]);
    let ex = ex!(guard);
    null_out_for_shared(g, out, sh, ex, false)?;
    if !ex_row && sh != 0 {
        tri!(rules::check_shared(
            rules::Shared::Target,
            pool::DEFAULT,
            1,
            shared_set(g, sh)?,
            ex
        ));
    }
    if shared_set(g, sh)? {
        return Ok(hr::E_INVALIDARG);
    }
    let (base, lockable) = match kind {
        ImageKind::RenderTarget => (usage::RENDERTARGET, flag),
        _ => (usage::DEPTHSTENCIL, false),
    };
    let ms_on = crate::d3d9::msaa_on() && ms != 0;
    if !ms_on && ms > 1 {
        return Ok(D3DERR_NOTAVAILABLE);
    }
    tri!(rules::check_ex_surface_usage(extra));
    let (lockable, ms) = if ms_on {
        (false, (ms, q))
    } else {
        (lockable, (0, 0))
    };
    let img = tri!(new_image(
        guard,
        kind,
        (w, h, 1),
        1,
        base | extra,
        f,
        pool::DEFAULT,
        lockable,
        ms
    ));
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    let r = standalone(g, guard, img, out)?;
    if r.is_ok() && ex {
        write_shared_handle(g, sh);
    }
    Ok(done(r))
}

/// CreateOffscreenPlainSurface(w, h, format, pool, out, sh) and its Ex form (usage).
fn offscreen(g: &impl Guest, guard: &mut Guard<'_>, a: &[u32], extra: Option<u32>) -> Res {
    let (w, h, f, pool_, out, sh) = (a[0], a[1], a[2], a[3], a[4], a[5]);
    let ex = ex!(guard);
    null_out_for_shared(g, out, sh, ex, false)?;
    if let Some(u) = extra {
        tri!(rules::check_ex_surface_usage(u));
    }
    tri!(shared_rules(g, sh, rules::Shared::Offscreen, pool_, 1, ex)?);
    let img = tri!(new_image(
        guard,
        ImageKind::Offscreen,
        (w, h, 1),
        1,
        0,
        f,
        pool_,
        false,
        (0, 0)
    ));
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    let r = standalone(g, guard, img, out)?;
    if r.is_ok() && pool_ == pool::DEFAULT && ex {
        write_shared_handle(g, sh);
    }
    Ok(done(r))
}

/// The elements of the D3DVERTEXELEMENT9 array at at, up to D3DDECL_END (FV-5).
/// converted: D3D8's converted declaration (fvf::parse_converted_decl's rules).
pub(crate) fn read_decl(
    g: &impl Guest,
    at: u32,
    converted: bool,
    max: usize,
) -> Res<Result<Vec<VertexElement>, u32>> {
    let fault = std::cell::Cell::new(None);
    let parse = if converted {
        fvf::parse_converted_decl
    } else {
        fvf::parse_decl
    };
    let r = parse(
        |i| {
            let mut b = [0u8; 8];
            let e = (i as u32).checked_mul(8).and_then(|o| at.checked_add(o));
            match e.map(|e| g.read(e, &mut b)) {
                Some(Ok(())) => b,
                Some(Err(f)) => {
                    fault.set(Some(f));
                    [0xff, 0, 0, 0, 17, 0, 0, 0]
                }
                None => [0xff, 0, 0, 0, 17, 0, 0, 0],
            }
        },
        max,
    );
    if let Some(f) = fault.take() {
        return Err(f.into());
    }
    Ok(r.map_err(|e| e as u32))
}

/// CreateVertexDeclaration(elements, out): a NULL array or out is D3DERR_INVALIDCALL (FV-5).
fn create_decl<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let (at, out) = (a[0], a[1]);
    if at == 0 || out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let elems = tri!(read_decl(g, at, false, fvf::DECL_READ_MAX)?);
    new_decl(g, guard, elems, out)
}

/// The private CREATE_CONVERTED_DECL of d3d8.rs's CreateVertexShader with a declaration
/// (Appendix A, com.rs:1502): args[0] is the [d9::private::converted_decl] record (the
/// D3DVERTEXELEMENT9 bytes with their end element, their length, where the face goes); the parse
/// reads no element past the length.
pub(crate) fn create_converted_decl(g: &impl Guest, guard: &mut Guard<'_>, a: &[u32]) -> Res {
    use vmmate_d3d_w64abi::d9::private::converted_decl as rec;
    let at = a[0];
    if at == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let els = g.read_u32(at.wrapping_add(rec::ELEMENTS))?;
    let len = g.read_u32(at.wrapping_add(rec::LEN))?;
    let out = g.read_u32(at.wrapping_add(rec::OUT))?;
    let n = (len / 8) as usize;
    if els == 0 || out == 0 || !len.is_multiple_of(8) || n == 0 || n > fvf::DECL_READ_MAX {
        return Ok(D3DERR_INVALIDCALL);
    }
    let elems = tri!(read_decl(g, els, true, n)?);
    new_decl(g, guard, elems, out)
}

/// A declaration object of elems, its face in out (also CREATE_CONVERTED_DECL's).
pub(crate) fn new_decl(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    elems: Vec<VertexElement>,
    out: u32,
) -> Res {
    let d = Obj9::Decl(Arc::new(Decl9::new(elems, 0)));
    Ok(done(hand_new(g, guard, Kind::VertexDeclaration9, d, out)?))
}

/// The bytecode at at up to and with its end token, read in WINDOW-token windows; Err(code) for
/// a stream with no end token within MAX_SHADER_TOKENS.
pub(crate) fn read_shader(g: &impl Guest, at: u32) -> Res<Result<Vec<u32>, u32>> {
    let window = std::cell::RefCell::new((usize::MAX, [0u32; WINDOW]));
    let fault = std::cell::Cell::new(None);
    let read = |i: usize| -> u32 {
        let (w, o) = (i / WINDOW, i % WINDOW);
        let mut win = window.borrow_mut();
        if win.0 != w {
            let base = (w * WINDOW * 4) as u64 + u64::from(at);
            let mut b = [0u8; WINDOW * 4];
            let ok = u32::try_from(base).ok().is_some_and(|base| {
                // a window past the end of the app's mapping: read what is there word by word
                g.read(base, &mut b).is_ok()
                    || (0..WINDOW).all(|k| match g.read_u32(base.wrapping_add(4 * k as u32)) {
                        Ok(v) => {
                            b[4 * k..4 * k + 4].copy_from_slice(&v.to_le_bytes());
                            true
                        }
                        Err(f) => {
                            fault.set(Some(f));
                            false
                        }
                    })
            });
            if !ok && fault.get().is_none() {
                fault.set(Some(Fault {
                    addr: u32::MAX,
                    write: false,
                }));
            }
            win.0 = w;
            for (k, x) in win.1.iter_mut().enumerate() {
                *x = u32::from_le_bytes([b[4 * k], b[4 * k + 1], b[4 * k + 2], b[4 * k + 3]]);
            }
        }
        win.1[o]
    };
    let n = vmmate_d3d9::sm::measure(
        |i| {
            if fault.get().is_some() {
                0x0000_ffff
            } else {
                read(i)
            }
        },
        MAX_SHADER_TOKENS,
    );
    let Some(n) = n else {
        return match fault.take() {
            Some(f) => Err(f.into()),
            None => Ok(Err(D3DERR_INVALIDCALL)),
        };
    };
    let mut v = Vec::new();
    if v.try_reserve_exact(n).is_err() {
        return Ok(Err(hr::E_OUTOFMEMORY));
    }
    v.extend((0..n).map(read));
    match fault.take() {
        Some(f) => Err(f.into()),
        None => Ok(Ok(v)),
    }
}

/// CreateVertexShader / CreatePixelShader(function, out): a NULL function or out, bytecode that
/// does not parse or a shader of the other kind is D3DERR_INVALIDCALL.
fn create_shader(g: &impl Guest, guard: &mut Guard<'_>, a: &[u32], vertex: bool) -> Res {
    let (at, out) = (a[0], a[1]);
    if at == 0 || out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let tokens = tri!(read_shader(g, at)?);
    let s = {
        let Some((d, _)) = parts(guard) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        tri!(Shader9::new(tokens, &d.core.graveyard))
    };
    if s.is_vertex() != vertex {
        return Ok(D3DERR_INVALIDCALL);
    }
    let kind = if vertex {
        Kind::VertexShader9
    } else {
        Kind::PixelShader9
    };
    Ok(done(hand_new(
        g,
        guard,
        kind,
        Obj9::Shader(Arc::new(s)),
        out,
    )?))
}

/// The query types the native device answers: EVENT and OCCLUSION, and the timestamp three with
/// VMMATE_GPU_TIMESTAMPS (com.rs query_supported).
pub(crate) fn query_supported(ty: u32) -> bool {
    matches!(ty, 8 | 9) || (matches!(ty, 10..=12) && crate::recorder::ts::switch_on())
}

/// CreateQuery(type, out): a NULL out asks whether the type is supported (com.rs
/// create_query_checked).
fn create_query<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let (ty, out) = (a[0], a[1]);
    if !query_supported(ty) {
        return Ok(D3DERR_NOTAVAILABLE);
    }
    if out == 0 {
        return Ok(hr::S_OK);
    }
    let q = Obj9::Query(Box::new(Query9::new(ty)));
    Ok(done(hand_new(g, guard, Kind::Query9, q, out)?))
}

/// A state block object of block: its values' objects take a hold each.
fn new_block(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    block: sb::Block<crate::d9dev::NHolds>,
    out: u32,
) -> Res {
    let obj = Obj9::StateBlock(Box::new(StateBlock9 { block }));
    let held = crate::d9dev::obj_holds(&obj);
    let r = hand_new(g, guard, Kind::StateBlock9, obj, out)?;
    let Ok(h) = r else {
        return Ok(done(r));
    };
    let Some((d, mut objs)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    d.state_blocks.push(h);
    for o in held {
        objs.hold(o);
    }
    Ok(hr::S_OK)
}

fn create_state_block<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let (ty, out) = (a[0] as i32, a[1]);
    if out == 0 || !matches!(ty, sb::ALL | sb::PIXELSTATE | sb::VERTEXSTATE) {
        return Ok(D3DERR_INVALIDCALL);
    }
    let block = {
        let Some((d, _)) = parts(guard) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if d.recording.is_some() {
            return Ok(D3DERR_INVALIDCALL);
        }
        let mut b = sb::Block::capture_keys(&sb::keys_of(ty, &d.core), &d.core, &d.bound);
        b.keep_stream_offsets = true;
        b
    };
    new_block(g, guard, block, out)
}

/// SB-17: Begin while recording is D3DERR_INVALIDCALL and leaves the recording as it was.
fn begin_state_block<G: Guest>(
    _: &Table,
    _: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    _: &[u32],
) -> Res {
    let Some((d, _)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if d.recording.is_some() {
        return Ok(D3DERR_INVALIDCALL);
    }
    d.recording = Some(sb::Recording::default());
    Ok(hr::S_OK)
}

/// EndStateBlock(out): the recording becomes a state block (its holds move from the device to the
/// block); a NULL out or no recording is D3DERR_INVALIDCALL and the recording stays.
fn end_state_block<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let out = a[0];
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    if parts(guard).is_none_or(|(d, _)| d.recording.is_none()) {
        return Ok(D3DERR_INVALIDCALL);
    }
    let Some(r) = with_holds(g, guard, |d, objs| {
        let block = d.recording.take()?.finish();
        let obj = Obj9::StateBlock(Box::new(StateBlock9 { block }));
        for o in crate::d9dev::obj_holds(&obj) {
            objs.hold(o);
        }
        Some(obj)
    })
    .flatten() else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let held = crate::d9dev::obj_holds(&r);
    let created = hand_new(g, guard, Kind::StateBlock9, r, out)?;
    match created {
        Ok(h) => {
            if let Some((d, _)) = parts(guard) {
                d.state_blocks.push(h);
            }
            Ok(hr::S_OK)
        }
        Err(e) => {
            crate::d9state::settle_holds(g, guard, held, Vec::new());
            Ok(e)
        }
    }
}

#[cfg(test)]
#[path = "d9create_tests.rs"]
mod tests;
