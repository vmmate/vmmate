//! D9N §6f S2 group 1 (docs/designs/d3d9-wow64-native.md): the native IDirect3DDevice9 setters
//! and getters, ported from com.rs's glue over the compiled-in core and the native holds. Each
//! handler runs under the device's lock inside the arena's run (crate::d9dispatch).
//!
//! - Arguments are read from guest memory before anything is committed, so a fault (an AV tail)
//!   re-runs a call that changed nothing.
//! - A set while a state block records (BeginStateBlock .. EndStateBlock) goes through stateblock.rs
//!   as com.rs's Touched drives it: the value just before the set is captured, the set runs, the
//!   new value goes to the recording and the old one back to the device (SB-13). The capture comes
//!   where com.rs's touch comes, so a refused set records the current value exactly as it does.
//! - Holds (com.rs Bound): textures, streams, indices, the declaration and the shaders are internal
//!   holds ([crate::table::Body::holds], the app's count unchanged); an app surface bound as a
//!   render target or depth stencil takes a public count, an implicit one an internal hold. The
//!   bindings are handles ([NHold]); [settle_holds] brings the objects' holds in step with them
//!   after a call that may have changed them, destroying what nothing holds any more.
//! - A NULL out pointer of an interface getter is D3DERR_INVALIDCALL (com.rs retval_guards), and
//!   GetTexture, GetVertexDeclaration, GetVertexShader, GetPixelShader and GetIndices write NULL
//!   before they look (com.rs null_first).

use std::sync::Arc;

use vmmate_d3d9::format::Palette;
use vmmate_d3d9::resource as rules;

use crate::call::{Res, hr};
use crate::d3d9::core::{self as c, Light9, Material9, Matrix, Stream, Viewport9};
use crate::d3d9::stateblock::{self as sb, Key, Val};
use crate::d9dev::{self, Bind9, D3DERR_INVALIDCALL, Dev9, NHold, NHolds, Obj9, expose, parts};
use crate::d9dispatch::Handler9;
use crate::faces::vtable_index;
use crate::guest::{Fault, Guest};
use crate::objects::Obj;
use crate::table::{Guard, Handle, Kind, Objs, Table};

/// D3DERR_NOTFOUND.
pub const D3DERR_NOTFOUND: u32 = 0x8876_0866;
/// D3DRS_POINTSIZE (the RESZ trigger, d3d9-tables.md MS-12).
const D3DRS_POINTSIZE: u32 = 154;
/// The most constants one recorded set names (com.rs RECORDED_CONSTANTS).
const RECORDED_CONSTANTS: usize = vmmate_d3d9::abi::VS_FLOAT_CONSTANTS as usize;
/// The most vectors or BOOLs one constant set reads (com.rs slice4 and slice1).
const MAX_CONSTANTS: u32 = 4096;
/// fullscreen9.rs STATE_FAILED: the last Reset failed (d3d9-tables-n.md NR-5a).
const FS_STATE_FAILED: u32 = 3;
/// D3DLIGHT9 in words.
const LIGHT_WORDS: usize = 26;
/// D3DMATERIAL9 in words.
const MATERIAL_WORDS: usize = 17;

/// The group's rows.
pub fn handler<G: Guest>(iface: &str, name: &str) -> Option<Handler9<G>> {
    if iface != "IDirect3DDevice9" {
        return None;
    }
    let h: Handler9<G> = match name {
        "SetRenderTarget" => set_render_target::<G>,
        "GetRenderTarget" => get_render_target::<G>,
        "SetDepthStencilSurface" => set_depth_stencil::<G>,
        "GetDepthStencilSurface" => get_depth_stencil::<G>,
        "BeginScene" => |_, _, guard, _, _| scene(guard, true),
        "EndScene" => |_, _, guard, _, _| scene(guard, false),
        "SetTransform" => set_transform::<G>,
        "GetTransform" => get_transform::<G>,
        "MultiplyTransform" => multiply_transform::<G>,
        "SetViewport" => set_viewport::<G>,
        "GetViewport" => get_viewport::<G>,
        "SetMaterial" => set_material::<G>,
        "GetMaterial" => get_material::<G>,
        "SetLight" => set_light::<G>,
        "GetLight" => get_light::<G>,
        "LightEnable" => light_enable::<G>,
        "GetLightEnable" => get_light_enable::<G>,
        "SetClipPlane" => set_clip_plane::<G>,
        "GetClipPlane" => get_clip_plane::<G>,
        "SetRenderState" => set_render_state::<G>,
        "GetRenderState" => get_render_state::<G>,
        "SetClipStatus" => |_, _, _, _, _| Ok(hr::S_OK),
        "GetClipStatus" => |_, g, _, _, a| {
            if a[0] != 0 {
                g.write(a[0], &[0; 8])?;
            }
            Ok(hr::S_OK)
        },
        "SetTexture" => set_texture::<G>,
        "GetTexture" => get_texture::<G>,
        "SetTextureStageState" => set_stage_state::<G>,
        "GetTextureStageState" => get_stage_state::<G>,
        "SetSamplerState" => set_sampler_state::<G>,
        "GetSamplerState" => get_sampler_state::<G>,
        "ValidateDevice" => |_, g, _, _, a| {
            if a[0] != 0 {
                g.write_u32(a[0], 1)?;
            }
            Ok(hr::S_OK)
        },
        "SetPaletteEntries" => set_palette_entries::<G>,
        "GetPaletteEntries" => get_palette_entries::<G>,
        "SetCurrentTexturePalette" => set_current_palette::<G>,
        "GetCurrentTexturePalette" => get_current_palette::<G>,
        "SetScissorRect" => set_scissor::<G>,
        "GetScissorRect" => get_scissor::<G>,
        "SetSoftwareVertexProcessing" | "SetNPatchMode" => |_, _, _, _, _| Ok(hr::S_OK),
        "GetSoftwareVertexProcessing" => |_, _, _, _, _| Ok(0),
        "GetNPatchMode" => |_, _, _, _, _| Ok(0f32.to_bits()),
        "SetVertexDeclaration" => set_decl::<G>,
        "GetVertexDeclaration" => get_decl::<G>,
        "SetFVF" => set_fvf::<G>,
        "GetFVF" => get_fvf::<G>,
        "SetVertexShader" => |t, g, guard, _, a| set_shader(t, g, guard, a[0], true),
        "GetVertexShader" => |_, g, guard, _, a| get_shader(g, guard, a[0], true),
        "SetPixelShader" => |t, g, guard, _, a| set_shader(t, g, guard, a[0], false),
        "GetPixelShader" => |_, g, guard, _, a| get_shader(g, guard, a[0], false),
        "SetVertexShaderConstantF" => |_, g, guard, _, a| set_f(g, guard, a, true),
        "SetPixelShaderConstantF" => |_, g, guard, _, a| set_f(g, guard, a, false),
        "SetVertexShaderConstantI" => |_, g, guard, _, a| set_i(g, guard, a, true),
        "SetPixelShaderConstantI" => |_, g, guard, _, a| set_i(g, guard, a, false),
        "SetVertexShaderConstantB" => |_, g, guard, _, a| set_b(g, guard, a, true),
        "SetPixelShaderConstantB" => |_, g, guard, _, a| set_b(g, guard, a, false),
        "GetVertexShaderConstantF" => |_, g, guard, _, a| get_consts(g, guard, a, Consts::VsF),
        "GetPixelShaderConstantF" => |_, g, guard, _, a| get_consts(g, guard, a, Consts::PsF),
        "GetVertexShaderConstantI" => |_, g, guard, _, a| get_consts(g, guard, a, Consts::VsI),
        "GetPixelShaderConstantI" => |_, g, guard, _, a| get_consts(g, guard, a, Consts::PsI),
        "GetVertexShaderConstantB" => |_, g, guard, _, a| get_consts(g, guard, a, Consts::VsB),
        "GetPixelShaderConstantB" => |_, g, guard, _, a| get_consts(g, guard, a, Consts::PsB),
        "SetStreamSource" => set_stream_source::<G>,
        "GetStreamSource" => get_stream_source::<G>,
        "SetStreamSourceFreq" => set_stream_freq::<G>,
        "GetStreamSourceFreq" => get_stream_freq::<G>,
        "SetIndices" => set_indices::<G>,
        "GetIndices" => get_indices::<G>,
        _ => return None,
    };
    Some(h)
}

pub(crate) fn code(r: c::Hr<()>) -> u32 {
    match r {
        Ok(()) => hr::S_OK,
        Err(e) => e as u32,
    }
}

/// N words at at, None for a NULL pointer.
pub(crate) fn words<const N: usize>(g: &impl Guest, at: u32) -> Result<Option<[u32; N]>, Fault> {
    if at == 0 {
        return Ok(None);
    }
    let mut b = [[0u8; 4]; N];
    g.read(at, b.as_flattened_mut())?;
    Ok(Some(b.map(u32::from_le_bytes)))
}

fn floats<const N: usize>(w: [u32; N]) -> [f32; N] {
    w.map(f32::from_bits)
}

pub(crate) fn bytes_of(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn fbytes(f: &[f32]) -> Vec<u8> {
    f.iter().flat_map(|x| x.to_bits().to_le_bytes()).collect()
}

/// The device's state, or the answer for a device that is gone.
macro_rules! dev {
    ($guard:expr) => {
        match parts($guard) {
            Some((d, _)) => d,
            None => return Ok(D3DERR_INVALIDCALL),
        }
    };
}

/// The values the keys hold just before a set, when a state block records (com.rs touch).
pub(crate) type Old = Vec<(Key, Val<NHolds>, bool)>;

pub(crate) fn touch(d: &Dev9, keys: impl FnOnce() -> Vec<Key>) -> Old {
    if d.recording.is_none() {
        return Vec::new();
    }
    let keys = keys();
    keys.iter()
        .map(|&k| {
            let side = matches!(k, Key::Light(i) if keys.contains(&Key::LightEnable(i)));
            (k, sb::capture(k, &d.core, &d.bound), side)
        })
        .collect()
}

/// After the set: its new values go to the recording, the old ones back to the device (com.rs
/// Touched's drop), in reverse order.
pub(crate) fn settle(d: &mut Dev9, old: Old) {
    if old.is_empty() {
        return;
    }
    let Dev9 {
        recording,
        core,
        bound,
        ..
    } = d;
    let Some(r) = recording.as_mut() else {
        return;
    };
    for (k, v, side) in old.iter().rev() {
        r.settle(*k, v, *side, core, bound);
    }
}

/// f on the device with its holds kept in step: the device's internal holds (bindings, implicit
/// targets, the recording) before and after f are compared and the objects' hold counts follow;
/// an object left unused ([Objs::unused]) is destroyed.
pub(crate) fn with_holds<G: Guest, T>(
    g: &G,
    guard: &mut Guard<'_>,
    f: impl FnOnce(&mut Dev9, &mut Objs<'_>) -> T,
) -> Option<T> {
    let (r, before, after) = {
        let (d, mut objs) = parts(guard)?;
        let before = d9dev::device_holds(d);
        let r = f(d, &mut objs);
        (r, before, d9dev::device_holds(d))
    };
    settle_holds(g, guard, before, after);
    Some(r)
}

/// Take a hold for each handle after has more of than before, drop one for each it has fewer of,
/// and destroy what that leaves unused ([Objs::unused]).
pub(crate) fn settle_holds(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    mut before: Vec<Handle>,
    mut after: Vec<Handle>,
) {
    if before == after {
        return;
    }
    before.sort_unstable_by_key(|h| h.0);
    after.sort_unstable_by_key(|h| h.0);
    let (mut i, mut j) = (0, 0);
    let (mut gained, mut lost) = (Vec::new(), Vec::new());
    loop {
        match (before.get(i), after.get(j)) {
            (Some(a), Some(b)) if a == b => {
                i += 1;
                j += 1;
            }
            (Some(a), Some(b)) if a.0 < b.0 => {
                lost.push(*a);
                i += 1;
            }
            (Some(a), None) => {
                lost.push(*a);
                i += 1;
            }
            (_, Some(b)) => {
                gained.push(*b);
                j += 1;
            }
            (None, None) => break,
        }
    }
    let mut dead = Vec::new();
    {
        let mut objs = guard.objs();
        for h in gained {
            objs.hold(h);
        }
        for h in lost {
            if objs.unhold(h) == Some(0) && objs.unused(h) {
                dead.push(h);
            }
        }
    }
    for h in dead {
        d9dev::destroy(g, guard, h);
    }
}

/// The live object of this device behind face, if its kind is one of kinds. Err: a face that is
/// not a live object of this device (E_INVALIDARG: a foreign or mixed-mode pointer, §4 item 2) or
/// of another kind (wrong).
pub(crate) fn object(
    t: &Table,
    g: &impl Guest,
    guard: &mut Guard<'_>,
    face: u32,
    kinds: &[Kind],
    wrong: u32,
) -> Result<Handle, u32> {
    let Some((h, p)) = t.resolve(g, face) else {
        return Err(hr::E_INVALIDARG);
    };
    if !std::ptr::eq(p.domain, guard.domain()) {
        return Err(hr::E_INVALIDARG);
    }
    match guard.objs().kind(h) {
        Some(k) if kinds.contains(&k) => Ok(h),
        Some(_) => Err(wrong),
        None => Err(hr::E_INVALIDARG),
    }
}

/// h's face for iface with a native AddRef (a Get* handing it out); None for a dead handle.
pub(crate) fn hand_out(objs: &mut Objs<'_>, h: Handle, dom: Handle, iface: &str) -> Option<u32> {
    let face = vtable_index(iface).and_then(|v| objs.face(h, v))?;
    expose(objs, h, dom);
    Some(face)
}

/// The fullscreen state the companion publishes in the d9 block (FsBlock seqlock, §6f rev 2 M3):
/// FS_STATE, FS_FLAGS and FS_WINDOW; None after 4 tries that found the sequence odd or changed.
pub(crate) fn fs_block(g: &impl Guest, block: u32) -> Option<[u32; 3]> {
    use vmmate_d3d_w64abi::d9;
    for _ in 0..4 {
        let s1 = g.read_u32(block.wrapping_add(d9::FS_SEQ)).ok()?;
        if s1 & 1 != 0 {
            continue;
        }
        let v = g.read_words::<3>(block.wrapping_add(d9::FS_STATE)).ok()?;
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        if g.read_u32(block.wrapping_add(d9::FS_SEQ)).ok()? == s1 {
            return Some(v);
        }
    }
    None
}

/// FS_STATE from [fs_block].
pub(crate) fn fs_state(g: &impl Guest, block: u32) -> Option<u32> {
    fs_block(g, block).map(|v| v[0])
}

fn reset_failed(g: &impl Guest, d: &Dev9) -> bool {
    fs_state(g, d.block) == Some(FS_STATE_FAILED)
}

/// A surface: its handle, image, subresource and whether it is implicit.
pub(crate) type SurfOf = (Handle, Arc<c::Image>, u32, bool);

/// A surface face of this device (com.rs surface_of).
pub(crate) fn surface(
    t: &Table,
    g: &impl Guest,
    guard: &mut Guard<'_>,
    face: u32,
) -> Result<SurfOf, u32> {
    let h = object(t, g, guard, face, &[Kind::Surface9], hr::E_NOINTERFACE)?;
    match guard.objs().get(h, Kind::Surface9) {
        Some(Obj::D9(Obj9::Surface(s))) => Ok((h, s.img.clone(), s.sub, s.implicit)),
        _ => Err(hr::E_NOINTERFACE),
    }
}

/// Bind a render target (slot Some) or the depth stencil (None) with com.rs's holds: the new one
/// first, then the old one's public count, which may destroy it.
fn bind_target(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    slot: Option<usize>,
    new: Option<Bind9>,
) -> Res {
    let dom = guard.handle();
    let Some(old) = with_holds(g, guard, |d, objs| {
        if let Some(b) = new.filter(|b| b.public) {
            expose(objs, b.h, dom);
        }
        let at = match slot {
            Some(i) => &mut d.rts[i],
            None => &mut d.ds,
        };
        std::mem::replace(at, new).filter(|b| b.public)
    }) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if let Some(b) = old
        && guard.objs().release(b.h) == Some(0)
    {
        d9dev::release_locked(g, guard, b.h);
    }
    d9dev::publish_cross_at(g, guard);
    Ok(hr::S_OK)
}

fn set_render_target<G: Guest>(
    t: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let (i, face) = (a[0], a[1]);
    if i >= 4 || (i == 0 && face == 0) {
        return Ok(D3DERR_INVALIDCALL);
    }
    let s = if face == 0 {
        None
    } else {
        match surface(t, g, guard, face) {
            Ok(s) => Some(s),
            Err(e) => return Ok(e),
        }
    };
    if s.as_ref()
        .is_some_and(|(_, img, _, _)| img.usage & c::usage::RENDERTARGET == 0)
    {
        return Ok(D3DERR_INVALIDCALL);
    }
    let d = dev!(guard);
    let size = s
        .as_ref()
        .map(|(_, img, sub, _)| img.level_size(img.level_of(*sub)));
    d.core.set_render_target(
        i as usize,
        s.as_ref().map(|(_, img, sub, _)| (img.clone(), *sub)),
    );
    // D3D9: setting render target 0 resets the viewport and scissor to it (SB-14)
    if i == 0
        && let Some((w, h, _)) = size
    {
        d.core.set_viewport(Viewport9 {
            x: 0,
            y: 0,
            width: w,
            height: h,
            min_z: 0.0,
            max_z: 1.0,
        });
        d.core.set_scissor([0, 0, w as i32, h as i32]);
    }
    let b = s.map(|(h, _, _, implicit)| Bind9 {
        h,
        public: !implicit,
    });
    bind_target(g, guard, Some(i as usize), b)
}

fn get_target<G: Guest>(g: &G, guard: &mut Guard<'_>, out: u32, slot: Option<u32>) -> Res {
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let dom = guard.handle();
    let Some((d, mut objs)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    // d3d9-tables-n.md NR-5a: no target 0 and no depth stencil after a failed Reset
    if slot.is_none_or(|i| i == 0) && reset_failed(g, d) {
        return Ok(D3DERR_INVALIDCALL);
    }
    let b = match slot {
        Some(i) => d.rts.get(i as usize).copied().flatten(),
        None => d.ds,
    };
    let Some(face) = b.and_then(|b| hand_out(&mut objs, b.h, dom, "IDirect3DSurface9")) else {
        return Ok(D3DERR_NOTFOUND);
    };
    put_face(g, out, face);
    Ok(hr::S_OK)
}

fn get_render_target<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    if a[1] != 0 {
        g.write_u32(a[1], 0)?;
    }
    get_target(g, guard, a[1], Some(a[0]))
}

fn set_depth_stencil<G: Guest>(
    t: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let s = if a[0] == 0 {
        None
    } else {
        match surface(t, g, guard, a[0]) {
            Ok(s) => Some(s),
            Err(e) => return Ok(e),
        }
    };
    if s.as_ref()
        .is_some_and(|(_, img, _, _)| img.usage & c::usage::DEPTHSTENCIL == 0)
    {
        return Ok(D3DERR_INVALIDCALL);
    }
    let d = dev!(guard);
    d.core
        .set_depth_stencil(s.as_ref().map(|(_, img, sub, _)| (img.clone(), *sub)));
    let b = s.map(|(h, _, _, implicit)| Bind9 {
        h,
        public: !implicit,
    });
    bind_target(g, guard, None, b)
}

fn get_depth_stencil<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    if a[0] != 0 {
        g.write_u32(a[0], 0)?;
    }
    get_target(g, guard, a[0], None)
}

/// A multisampled pass stays open at EndScene for the StretchRect or Present that resolves it.
fn scene(guard: &mut Guard<'_>, begin: bool) -> Res {
    let d = dev!(guard);
    if d.in_scene == begin {
        return Ok(D3DERR_INVALIDCALL);
    }
    d.in_scene = begin;
    if begin || (crate::d3d9::msaa_on() && d.core.pass_samples() > 1) {
        return Ok(hr::S_OK);
    }
    if let Some(r) = d.recorder.as_mut() {
        r.flush_hint();
    }
    Ok(hr::S_OK)
}

fn matrix(w: [u32; 16]) -> Matrix {
    let f = floats(w);
    std::array::from_fn(|i| std::array::from_fn(|j| f[i * 4 + j]))
}

fn set_transform<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let m = words::<16>(g, a[1])?;
    let d = dev!(guard);
    let old = touch(d, || vec![Key::Transform(a[0])]);
    if let Some(m) = m {
        d.core.set_transform(a[0], matrix(m));
    }
    settle(d, old);
    Ok(if m.is_some() {
        hr::S_OK
    } else {
        D3DERR_INVALIDCALL
    })
}

fn get_transform<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let d = dev!(guard);
    if a[1] == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let Some(m) = d.core.transform(a[0]) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    g.write(a[1], &fbytes(m.as_flattened()))?;
    Ok(hr::S_OK)
}

/// MultiplyTransform goes straight to the device, recording or not, and is not recorded (SB-14).
fn multiply_transform<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let Some(m) = words::<16>(g, a[1])? else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let m = matrix(m);
    let d = dev!(guard);
    let Some(cur) = d.core.transform(a[0]) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let out: Matrix =
        std::array::from_fn(|i| std::array::from_fn(|j| (0..4).map(|k| m[i][k] * cur[k][j]).sum()));
    d.core.set_transform(a[0], out);
    Ok(hr::S_OK)
}

fn set_viewport<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let v = words::<6>(g, a[0])?;
    let d = dev!(guard);
    let old = touch(d, || vec![Key::Viewport]);
    if let Some(v) = v {
        d.core.set_viewport(Viewport9 {
            x: v[0],
            y: v[1],
            width: v[2],
            height: v[3],
            min_z: f32::from_bits(v[4]),
            max_z: f32::from_bits(v[5]),
        });
    }
    settle(d, old);
    Ok(if v.is_some() {
        hr::S_OK
    } else {
        D3DERR_INVALIDCALL
    })
}

fn get_viewport<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    if a[0] == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let v = dev!(guard).core.viewport;
    g.write(
        a[0],
        &bytes_of(&[
            v.x,
            v.y,
            v.width,
            v.height,
            v.min_z.to_bits(),
            v.max_z.to_bits(),
        ]),
    )?;
    Ok(hr::S_OK)
}

fn color(f: &[f32]) -> [f32; 4] {
    [f[0], f[1], f[2], f[3]]
}

fn set_material<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let m = words::<MATERIAL_WORDS>(g, a[0])?.map(floats);
    let d = dev!(guard);
    let old = touch(d, || vec![Key::Material]);
    if let Some(m) = m {
        d.core.set_material(Material9 {
            diffuse: color(&m[0..]),
            ambient: color(&m[4..]),
            specular: color(&m[8..]),
            emissive: color(&m[12..]),
            power: m[16],
        });
    }
    settle(d, old);
    Ok(if m.is_some() {
        hr::S_OK
    } else {
        D3DERR_INVALIDCALL
    })
}

fn get_material<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    if a[0] == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let m = dev!(guard).core.material;
    let mut f = Vec::with_capacity(MATERIAL_WORDS);
    for c in [m.diffuse, m.ambient, m.specular, m.emissive] {
        f.extend(c);
    }
    f.push(m.power);
    g.write(a[0], &fbytes(&f))?;
    Ok(hr::S_OK)
}

fn light_of(w: [u32; LIGHT_WORDS]) -> Light9 {
    let f = floats(w);
    Light9 {
        ty: w[0],
        diffuse: color(&f[1..]),
        specular: color(&f[5..]),
        ambient: color(&f[9..]),
        position: [f[13], f[14], f[15]],
        direction: [f[16], f[17], f[18]],
        range: f[19],
        falloff: f[20],
        attenuation: [f[21], f[22], f[23]],
        theta: f[24],
        phi: f[25],
    }
}

fn set_light<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let l = words::<LIGHT_WORDS>(g, a[1])?;
    let d = dev!(guard);
    let old = touch(d, || vec![Key::Light(a[0])]);
    let r = match l {
        Some(l) => code(d.core.set_light(a[0], light_of(l))),
        None => D3DERR_INVALIDCALL,
    };
    settle(d, old);
    Ok(r)
}

fn get_light<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    if a[1] == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let d = dev!(guard);
    let Some(l) = d.core.lights.get(a[0] as usize).copied().flatten() else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let mut f = Vec::with_capacity(LIGHT_WORDS);
    f.push(f32::from_bits(l.ty));
    for c in [l.diffuse, l.specular, l.ambient] {
        f.extend(c);
    }
    f.extend(l.position);
    f.extend(l.direction);
    f.extend([l.range, l.falloff]);
    f.extend(l.attenuation);
    f.extend([l.theta, l.phi]);
    g.write(a[1], &fbytes(&f))?;
    Ok(hr::S_OK)
}

/// Enabling an unset light creates it: its definition is part of the set.
fn light_enable<G: Guest>(_: &Table, _: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let d = dev!(guard);
    let old = touch(d, || vec![Key::Light(a[0]), Key::LightEnable(a[0])]);
    let r = code(d.core.light_enable(a[0], a[1] != 0));
    settle(d, old);
    Ok(r)
}

/// D3D9 reports an enabled light as 128, not TRUE (d3d9-tables.md section S).
fn get_light_enable<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    if a[1] == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let d = dev!(guard);
    let i = a[0] as usize;
    if d.core.lights.get(i).copied().flatten().is_none() {
        return Ok(D3DERR_INVALIDCALL);
    }
    g.write_u32(a[1], if d.core.light_enabled[i] { 128 } else { 0 })?;
    Ok(hr::S_OK)
}

fn set_clip_plane<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let i = rules::clip_plane_slot(a[0]);
    let Some(p) = words::<4>(g, a[1])? else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let d = dev!(guard);
    let old = touch(d, || vec![Key::ClipPlane(i as u32)]);
    let r = match d.core.clip_planes.get_mut(i) {
        Some(at) => {
            *at = floats(p);
            d.core.clip_planes_changed();
            hr::S_OK
        }
        None => D3DERR_INVALIDCALL,
    };
    settle(d, old);
    Ok(r)
}

fn get_clip_plane<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let i = rules::clip_plane_slot(a[0]);
    if a[1] == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let Some(p) = dev!(guard).core.clip_planes.get(i).copied() else {
        return Ok(D3DERR_INVALIDCALL);
    };
    g.write(a[1], &fbytes(&p))?;
    Ok(hr::S_OK)
}

fn set_render_state<G: Guest>(
    _: &Table,
    _: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let (s, v) = (a[0], a[1]);
    let d = dev!(guard);
    let old = touch(d, || vec![Key::Rs(s)]);
    d.core.set_render_state(s, v);
    let mut r = hr::S_OK;
    if s == D3DRS_POINTSIZE && v == vmmate_d3d9::msaa::RESZ_CODE && crate::d3d9::msaa_on() {
        match d.recorder.as_mut() {
            Some(rec) => d.core.resz(rec),
            None => r = D3DERR_INVALIDCALL,
        }
    }
    settle(d, old);
    Ok(r)
}

/// A u32 getter: a NULL out or a value the device does not hold is D3DERR_INVALIDCALL.
pub(crate) fn get_u32(g: &impl Guest, out: u32, v: Option<u32>) -> Res {
    let (Some(v), true) = (v, out != 0) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    g.write_u32(out, v)?;
    Ok(hr::S_OK)
}

fn get_render_state<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let v = dev!(guard).core.rs.get(a[0] as usize).copied();
    get_u32(g, a[1], v)
}

/// The texture kinds (IDirect3DBaseTexture9).
pub(crate) const TEXTURES: [Kind; 3] = [Kind::Texture9, Kind::CubeTexture9, Kind::VolumeTexture9];

fn set_texture<G: Guest>(t: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let (stage, face) = (a[0], a[1]);
    let tex = match face {
        0 => Ok(None),
        f => object(t, g, guard, f, &TEXTURES, D3DERR_INVALIDCALL).map(Some),
    };
    let r = with_holds(g, guard, |d, objs| {
        let slot = c::sampler_slot(stage);
        let old = touch(d, || {
            slot.map(|s| Key::Texture(s as u32)).into_iter().collect()
        });
        let r = (|| {
            let slot = slot.ok_or(D3DERR_INVALIDCALL)?;
            let h = tex.map_err(|_| D3DERR_INVALIDCALL)?;
            let img = match h {
                Some(h) => match objs.kind(h).and_then(|k| objs.get(h, k)) {
                    Some(Obj::D9(Obj9::Texture(x))) => Some(x.img.clone()),
                    _ => return Err(D3DERR_INVALIDCALL),
                },
                None => None,
            };
            d.core.set_texture(stage, img);
            d.bound.textures[slot] = h.map(NHold);
            Ok(())
        })();
        settle(d, old);
        r.err().unwrap_or(hr::S_OK)
    });
    Ok(r.unwrap_or(D3DERR_INVALIDCALL))
}

/// A bound object's face (null_first: NULL when nothing is bound), for an interface getter.
fn get_bound(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    out: u32,
    iface: &str,
    pick: impl FnOnce(&Dev9) -> Result<Option<NHold>, u32>,
) -> Res {
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    g.write_u32(out, 0)?;
    let dom = guard.handle();
    let Some((d, mut objs)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let h = match pick(d) {
        Ok(h) => h,
        Err(e) => return Ok(e),
    };
    if let Some(face) = h.and_then(|h| hand_out(&mut objs, h.0, dom, iface)) {
        put_face(g, out, face);
    }
    Ok(hr::S_OK)
}

fn get_texture<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    get_bound(g, guard, a[1], "IDirect3DBaseTexture9", |d| {
        let slot = c::sampler_slot(a[0]).ok_or(D3DERR_INVALIDCALL)?;
        Ok(d.bound.textures[slot])
    })
}

fn set_stage_state<G: Guest>(_: &Table, _: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let d = dev!(guard);
    let old = touch(d, || vec![Key::Tss(a[0], a[1])]);
    d.core.set_stage_state(a[0], a[1], a[2]);
    settle(d, old);
    Ok(hr::S_OK)
}

fn get_stage_state<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let d = dev!(guard);
    let v = d
        .core
        .tss
        .get(a[0] as usize)
        .and_then(|s| s.get(a[1] as usize))
        .copied();
    get_u32(g, a[2], v)
}

fn set_sampler_state<G: Guest>(
    _: &Table,
    _: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let d = dev!(guard);
    let old = touch(d, || {
        c::sampler_slot(a[0])
            .map(|s| Key::Ss(s as u32, a[1]))
            .into_iter()
            .collect()
    });
    d.core.set_sampler_state(a[0], a[1], a[2]);
    settle(d, old);
    Ok(hr::S_OK)
}

fn get_sampler_state<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    if a[2] == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let d = dev!(guard);
    let v = c::sampler_slot(a[0]).and_then(|s| d.core.ss[s].get(a[1] as usize).copied());
    get_u32(g, a[2], v)
}

fn set_palette_entries<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    if a[1] == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let mut b = [0u8; 1024];
    g.read(a[1], &mut b)?;
    let p: Palette = std::array::from_fn(|i| [b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    dev!(guard).core.palettes.insert(a[0], p);
    Ok(hr::S_OK)
}

fn get_palette_entries<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    if a[1] == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let Some(p) = dev!(guard).core.palettes.get(&a[0]).copied() else {
        return Ok(D3DERR_INVALIDCALL);
    };
    g.write(a[1], p.as_flattened())?;
    Ok(hr::S_OK)
}

fn set_current_palette<G: Guest>(
    _: &Table,
    _: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let d = dev!(guard);
    let old = touch(d, || vec![Key::Palette]);
    d.core.palette = a[0];
    settle(d, old);
    Ok(hr::S_OK)
}

fn get_current_palette<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let v = dev!(guard).core.palette;
    get_u32(g, a[0], Some(v))
}

fn set_scissor<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let r = words::<4>(g, a[0])?;
    let d = dev!(guard);
    let old = touch(d, || vec![Key::Scissor]);
    if let Some(r) = r {
        d.core.set_scissor(r.map(|x| x as i32));
    }
    settle(d, old);
    Ok(if r.is_some() {
        hr::S_OK
    } else {
        D3DERR_INVALIDCALL
    })
}

fn get_scissor<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    if a[0] == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let s = dev!(guard).core.scissor;
    g.write(a[0], &bytes_of(&s.map(|x| x as u32)))?;
    Ok(hr::S_OK)
}

fn set_decl<G: Guest>(t: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let h = match a[0] {
        0 => Ok(None),
        f => object(
            t,
            g,
            guard,
            f,
            &[Kind::VertexDeclaration9],
            hr::E_NOINTERFACE,
        )
        .map(Some),
    };
    let r = with_holds(g, guard, |d, objs| {
        let old = touch(d, || vec![Key::Decl]);
        let r = (|| {
            let decl = match h? {
                Some(h) => match objs.get(h, Kind::VertexDeclaration9) {
                    Some(Obj::D9(Obj9::Decl(x))) => Some((h, x.clone())),
                    _ => return Err(hr::E_NOINTERFACE),
                },
                None => None,
            };
            d.bound.decl = decl.as_ref().map(|(h, _)| NHold(*h));
            d.core.set_decl(decl.map(|(_, x)| x));
            Ok(())
        })();
        settle(d, old);
        r.err().unwrap_or(hr::S_OK)
    });
    Ok(r.unwrap_or(D3DERR_INVALIDCALL))
}

/// A declaration set through SetFVF has no object: GetVertexDeclaration makes one each time (as
/// com.rs does); FV-3a: none on a new device and after SetVertexDeclaration(NULL).
fn get_decl<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let out = a[0];
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    g.write_u32(out, 0)?;
    let dom = guard.handle();
    let Some((d, mut objs)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if let Some(h) = d.bound.decl {
        if let Some(face) = hand_out(&mut objs, h.0, dom, "IDirect3DVertexDeclaration9") {
            put_face(g, out, face);
        }
        return Ok(hr::S_OK);
    }
    let Some(decl) = d.core.decl.clone() else {
        return Ok(hr::S_OK);
    };
    let slab = d.slab.clone();
    match d9dev::new_object(
        g,
        &slab,
        &mut objs,
        dom,
        Kind::VertexDeclaration9,
        Obj9::Decl(decl),
    ) {
        Ok((_, face)) => {
            put_face(g, out, face);
            Ok(hr::S_OK)
        }
        Err(e) => Ok(e),
    }
}

/// A committed object's face into out (after commit a fault only loses the value, M1).
pub(crate) fn put_face(g: &impl Guest, out: u32, face: u32) {
    let _ = g.write_u32(out, face);
}

fn set_fvf<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let f = a[0];
    let r = with_holds(g, guard, |d, _| {
        // FV-3a: while a block records, SetFVF(0) neither records nor sets anything
        if !sb::set_fvf_sets(f, &d.recording) {
            return;
        }
        let old = touch(d, || sb::set_fvf_keys(f));
        d.core.set_fvf(f);
        d.bound.decl = None;
        settle(d, old);
    });
    Ok(r.map_or(D3DERR_INVALIDCALL, |()| hr::S_OK))
}

fn get_fvf<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let v = dev!(guard).core.decl.as_ref().map_or(0, |d| d.fvf);
    get_u32(g, a[0], Some(v))
}

/// SetVertexShader and SetPixelShader: the binding is internal (D3D9 leaves the count alone).
fn set_shader(t: &Table, g: &impl Guest, guard: &mut Guard<'_>, face: u32, vertex: bool) -> Res {
    let kind = if vertex {
        Kind::VertexShader9
    } else {
        Kind::PixelShader9
    };
    let h = match face {
        0 => Ok(None),
        f => object(t, g, guard, f, &[kind], D3DERR_INVALIDCALL).map(Some),
    };
    let r = with_holds(g, guard, |d, objs| {
        let old = touch(d, || vec![if vertex { Key::Vs } else { Key::Ps }]);
        let r = (|| {
            let sh = match h.map_err(|_| D3DERR_INVALIDCALL)? {
                Some(h) => match objs.get(h, kind) {
                    Some(Obj::D9(Obj9::Shader(s))) => Some((h, s.clone())),
                    _ => return Err(D3DERR_INVALIDCALL),
                },
                None => None,
            };
            let hold = sh.as_ref().map(|(h, _)| NHold(*h));
            if vertex {
                d.core.set_vertex_shader(sh.map(|(_, s)| s));
                d.bound.vs = hold;
            } else {
                d.core.set_pixel_shader(sh.map(|(_, s)| s));
                d.bound.ps = hold;
            }
            Ok(())
        })();
        settle(d, old);
        r.err().unwrap_or(hr::S_OK)
    });
    Ok(r.unwrap_or(D3DERR_INVALIDCALL))
}

fn get_shader(g: &impl Guest, guard: &mut Guard<'_>, out: u32, vertex: bool) -> Res {
    let iface = if vertex {
        "IDirect3DVertexShader9"
    } else {
        "IDirect3DPixelShader9"
    };
    get_bound(g, guard, out, iface, |d| {
        Ok(if vertex { d.bound.vs } else { d.bound.ps })
    })
}

/// The keys a constant set of n from start touches (com.rs: at most RECORDED_CONSTANTS).
fn const_keys(start: u32, n: u32, key: fn(u32) -> Key) -> Vec<Key> {
    (start..start.saturating_add(n))
        .take(RECORDED_CONSTANTS)
        .map(key)
        .collect()
}

/// n vectors of 4 words at at (n bounded to MAX_CONSTANTS first, as com.rs slice4 does), None
/// for a NULL pointer.
fn vectors(g: &impl Guest, at: u32, n: u32) -> Result<Option<Vec<[u32; 4]>>, Fault> {
    if at == 0 {
        return Ok(None);
    }
    let n = n.min(MAX_CONSTANTS) as usize;
    let mut b = vec![0u8; n * 16];
    g.read(at, &mut b)?;
    Ok(Some(
        b.as_chunks::<16>()
            .0
            .iter()
            .map(|c| {
                std::array::from_fn(|i| {
                    u32::from_le_bytes([c[4 * i], c[4 * i + 1], c[4 * i + 2], c[4 * i + 3]])
                })
            })
            .collect(),
    ))
}

fn set_f(g: &impl Guest, guard: &mut Guard<'_>, a: &[u32], vertex: bool) -> Res {
    let (start, n) = (a[0], a[2]);
    let v = vectors(g, a[1], n)?.map(|v| v.into_iter().map(floats).collect::<Vec<_>>());
    let d = dev!(guard);
    let old = touch(d, || {
        const_keys(start, n, if vertex { Key::VsF } else { Key::PsF })
    });
    let r = match v {
        Some(v) if vertex => code(d.core.set_vs_f(start, &v)),
        Some(v) => code(d.core.set_ps_f(start, &v)),
        None => D3DERR_INVALIDCALL,
    };
    settle(d, old);
    Ok(r)
}

fn set_i(g: &impl Guest, guard: &mut Guard<'_>, a: &[u32], vertex: bool) -> Res {
    let (start, n) = (a[0], a[2]);
    let v = vectors(g, a[1], n)?.map(|v| {
        v.into_iter()
            .map(|x| x.map(|y| y as i32))
            .collect::<Vec<_>>()
    });
    let d = dev!(guard);
    let old = touch(d, || {
        const_keys(start, n, if vertex { Key::VsI } else { Key::PsI })
    });
    let r = match v {
        Some(v) if vertex => code(d.core.set_vs_i(start, &v)),
        Some(v) => code(d.core.set_ps_i(start, &v)),
        None => D3DERR_INVALIDCALL,
    };
    settle(d, old);
    Ok(r)
}

fn set_b(g: &impl Guest, guard: &mut Guard<'_>, a: &[u32], vertex: bool) -> Res {
    let (start, n) = (a[0], a[2]);
    let v = if a[1] == 0 {
        None
    } else {
        let mut b = vec![0u8; n.min(MAX_CONSTANTS) as usize * 4];
        g.read(a[1], &mut b)?;
        Some(
            b.as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from(u32::from_le_bytes(*c) != 0))
                .collect::<Vec<_>>(),
        )
    };
    let d = dev!(guard);
    let old = touch(d, || {
        const_keys(start, n, if vertex { Key::VsB } else { Key::PsB })
    });
    let r = match v {
        Some(v) if vertex => code(d.core.set_vs_b(start, &v)),
        Some(v) => code(d.core.set_ps_b(start, &v)),
        None => D3DERR_INVALIDCALL,
    };
    settle(d, old);
    Ok(r)
}

#[derive(Clone, Copy)]
enum Consts {
    VsF,
    PsF,
    VsI,
    PsI,
    VsB,
    PsB,
}

/// Get*ShaderConstant*(start, out, n): the range first, then the pointer (com.rs copy_out).
fn get_consts(g: &impl Guest, guard: &mut Guard<'_>, a: &[u32], which: Consts) -> Res {
    let (start, out, n) = (a[0] as usize, a[1], a[2] as usize);
    let core = &dev!(guard).core;
    let Some(end) = start.checked_add(n) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let f = |s: &[[f32; 4]]| s.as_flattened().iter().map(|f| f.to_bits()).collect();
    let i = |s: &[[i32; 4]]| s.as_flattened().iter().map(|&i| i as u32).collect();
    let w: Option<Vec<u32>> = match which {
        Consts::VsF => core.vs_f.get(start..end).map(f),
        Consts::PsF => core.ps_f.get(start..end).map(f),
        Consts::VsI => core.vs_i.get(start..end).map(i),
        Consts::PsI => core.ps_i.get(start..end).map(i),
        Consts::VsB => core.vs_b.get(start..end).map(<[u32]>::to_vec),
        Consts::PsB => core.ps_b.get(start..end).map(<[u32]>::to_vec),
    };
    let Some(w) = w else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    g.write(out, &bytes_of(&w))?;
    Ok(hr::S_OK)
}

fn set_stream_source<G: Guest>(
    t: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let (i, face, offset, stride) = (a[0], a[1], a[2], a[3]);
    let h = match face {
        0 => Ok(None),
        f => object(t, g, guard, f, &[Kind::VertexBuffer9], hr::E_NOINTERFACE).map(Some),
    };
    let r = with_holds(g, guard, |d, objs| {
        let old = touch(d, || vec![Key::Stream(i)]);
        let r = (|| {
            if i >= 16 {
                return Err(D3DERR_INVALIDCALL);
            }
            let buf = match h? {
                Some(h) => match objs.get(h, Kind::VertexBuffer9) {
                    Some(Obj::D9(Obj9::Buffer(b))) => Some((h, b.clone())),
                    _ => return Err(hr::E_NOINTERFACE),
                },
                None => None,
            };
            d.bound.streams[i as usize] = buf.as_ref().map(|(h, _)| NHold(*h));
            let st = &mut d.core.streams[i as usize];
            // unbinding keeps the stream's offset and stride (d3d9-tables.md section S)
            *st = match buf {
                Some((_, b)) => Stream {
                    buffer: Some(b),
                    offset,
                    stride,
                },
                None => Stream {
                    buffer: None,
                    ..st.clone()
                },
            };
            Ok(())
        })();
        settle(d, old);
        r.err().unwrap_or(hr::S_OK)
    });
    Ok(r.unwrap_or(D3DERR_INVALIDCALL))
}

/// The offset and stride first; a NULL buffer out is then E_POINTER (windows-rs OutRef).
fn get_stream_source<G: Guest>(
    _: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let (i, out, poff, pstride) = (a[0], a[1], a[2], a[3]);
    if i >= 16 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let dom = guard.handle();
    let Some((d, mut objs)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let s = &d.core.streams[i as usize];
    if poff != 0 {
        g.write_u32(poff, s.offset)?;
    }
    if pstride != 0 {
        g.write_u32(pstride, s.stride)?;
    }
    if out == 0 {
        return Ok(hr::E_POINTER);
    }
    g.write_u32(out, 0)?;
    if let Some(face) = d.bound.streams[i as usize]
        .and_then(|h| hand_out(&mut objs, h.0, dom, "IDirect3DVertexBuffer9"))
    {
        put_face(g, out, face);
    }
    Ok(hr::S_OK)
}

fn set_stream_freq<G: Guest>(_: &Table, _: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let (i, f) = (a[0], a[1]);
    let d = dev!(guard);
    let old = touch(d, || vec![Key::StreamFreq(i)]);
    // stream 0 cannot hold instance data; a zero count is invalid
    let r = if i >= 16
        || (i == 0 && f & c::stream_freq::INSTANCEDATA != 0)
        || f & c::stream_freq::COUNT == 0
    {
        D3DERR_INVALIDCALL
    } else {
        d.core.stream_freq[i as usize] = f;
        hr::S_OK
    };
    settle(d, old);
    Ok(r)
}

fn get_stream_freq<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let v = dev!(guard).core.stream_freq.get(a[0] as usize).copied();
    get_u32(g, a[1], v)
}

fn set_indices<G: Guest>(t: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let h = match a[0] {
        0 => Ok(None),
        f => object(t, g, guard, f, &[Kind::IndexBuffer9], hr::E_NOINTERFACE).map(Some),
    };
    let r = with_holds(g, guard, |d, objs| {
        let old = touch(d, || vec![Key::Indices]);
        let r = (|| {
            let buf = match h? {
                Some(h) => match objs.get(h, Kind::IndexBuffer9) {
                    Some(Obj::D9(Obj9::Buffer(b))) => Some((h, b.clone())),
                    _ => return Err(hr::E_NOINTERFACE),
                },
                None => None,
            };
            d.bound.indices = buf.as_ref().map(|(h, _)| NHold(*h));
            d.core.indices = buf.map(|(_, b)| b);
            Ok(())
        })();
        settle(d, old);
        r.err().unwrap_or(hr::S_OK)
    });
    Ok(r.unwrap_or(D3DERR_INVALIDCALL))
}

fn get_indices<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    get_bound(g, guard, a[0], "IDirect3DIndexBuffer9", |d| {
        Ok(d.bound.indices)
    })
}

#[cfg(test)]
#[path = "d9state_tests.rs"]
pub(crate) mod tests;
