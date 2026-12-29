//! D9N §6f S2 group 2 (docs/designs/d3d9-wow64-native.md): the native surface and texture copies,
//! StretchRect, UpdateSurface, UpdateTexture, GetRenderTargetData and GetFrontBufferData, ported
//! from com.rs (its copy_rect, copy_box and update_texture_images are Windows-only there, so they
//! live here over the same core). Rectangles and points are copied in before the core runs.

use std::sync::Arc;

use vmmate_d3d9::format::Palette;
use vmmate_d3d9::resource as rules;

use crate::call::{Res, hr};
use crate::d3d9::core::{self as c, Image, ImageKind};
use crate::d9dev::{D3DERR_INVALIDCALL, Obj9, parts};
use crate::d9dispatch::Handler9;
use crate::d9draw::with_rec;
use crate::d9state::{TEXTURES, object, surface, words};
use crate::guest::Guest;
use crate::objects::Obj;
use crate::recorder::Recorder;
use crate::table::{Guard, Handle, Kind, Table};

/// The group's rows.
pub fn handler<G: Guest>(iface: &str, name: &str) -> Option<Handler9<G>> {
    if (iface, name) == ("IDirect3DSwapChain9", "GetFrontBufferData") {
        return Some(|t, g, guard, h, a| front_buffer_data(t, g, guard, Some(h), a[0]));
    }
    if iface != "IDirect3DDevice9" {
        return None;
    }
    let h: Handler9<G> = match name {
        "StretchRect" => stretch_rect::<G>,
        "UpdateSurface" => update_surface::<G>,
        "UpdateTexture" => update_texture::<G>,
        "GetRenderTargetData" => get_render_target_data::<G>,
        "GetFrontBufferData" => get_front_buffer_data::<G>,
        _ => return None,
    };
    Some(h)
}

/// A RECT at at (None for NULL).
pub(crate) fn rect(g: &impl Guest, at: u32) -> Res<Option<[i32; 4]>> {
    Ok(words::<4>(g, at)?.map(|r| r.map(|x| x as i32)))
}

fn rect_u(r: [i32; 4]) -> [u32; 4] {
    r.map(|x| x.max(0) as u32)
}

/// com.rs stretch_rect_of: the whole level for NULL, else a non-empty rectangle inside it.
fn stretch_rect_of(r: Option<[i32; 4]>, w: u32, h: u32) -> Result<[u32; 4], u32> {
    let Some(r) = r else {
        return Ok([0, 0, w, h]);
    };
    if r[0] < 0 || r[1] < 0 {
        return Err(D3DERR_INVALIDCALL);
    }
    let r = rect_u(r);
    if r[0] >= r[2] || r[1] >= r[3] || r[2] > w || r[3] > h {
        return Err(D3DERR_INVALIDCALL);
    }
    Ok(r)
}

pub(crate) fn palette(c: &c::Core) -> Option<Palette> {
    c.palettes.get(&c.palette).copied()
}

/// A surface face's image and subresource (NULL: E_POINTER, windows-rs Ref::ok).
macro_rules! surf {
    ($t:expr, $g:expr, $guard:expr, $face:expr) => {{
        if $face == 0 {
            return Ok(hr::E_POINTER);
        }
        match surface($t, $g, $guard, $face) {
            Ok((_, img, sub, _)) => (img, sub),
            Err(e) => return Ok(e),
        }
    }};
}

/// com.rs copy_rect: rows of the rectangle sr of s's subresource ssub to the point dp of d's.
#[allow(clippy::too_many_arguments, reason = "com.rs copy_rect's parameters")]
pub(crate) fn copy_rect(
    rec: &mut Recorder,
    s: &Image,
    ssub: u32,
    sr: Option<[i32; 4]>,
    d: &Image,
    dsub: u32,
    dp: Option<(u32, u32)>,
    pal: Option<&Palette>,
) -> c::Hr<()> {
    let (sw, sh, _) = s.level_size(s.level_of(ssub));
    let r = sr.map_or([0, 0, sw, sh], rect_u);
    let (dx, dy) = dp.unwrap_or((0, 0));
    let (w, h) = (r[2].saturating_sub(r[0]), r[3].saturating_sub(r[1]));
    if s.d3dfmt != d.d3dfmt || w == 0 || h == 0 {
        return Err(c::D3DERR_INVALIDCALL);
    }
    let (Some(right), Some(bottom)) = (dx.checked_add(w), dy.checked_add(h)) else {
        return Err(c::D3DERR_INVALIDCALL);
    };
    let (sp, _) = s.level_layout(s.level_of(ssub));
    let (dpitch, _) = d.level_layout(d.level_of(dsub));
    let (bw, bh) = (s.fmt.block_w.max(1), s.fmt.block_h.max(1));
    let row = w.div_ceil(bw) as usize * s.fmt.block_bytes as usize;
    let src = s
        .source_bytes(rec, ssub)?
        .unwrap_or_else(|| vec![0; s.sub_bytes(ssub)]);
    // d3d9-tables-o.md OM-5: a destination whose copy was handed over is handed over again
    let lost = d.lost(dsub);
    let (dst_ptr, _, _) = d.lock(None, dsub, Some([dx, dy, right, bottom]), 0)?;
    for y in 0..h.div_ceil(bh) as usize {
        let so = (r[1] / bh) as usize * sp as usize
            + y * sp as usize
            + (r[0] / bw) as usize * s.fmt.block_bytes as usize;
        if let Some(srow) = src.get(so..so + row) {
            // SAFETY: the destination lock covers this rectangle's rows.
            unsafe {
                std::ptr::copy_nonoverlapping(srow.as_ptr(), dst_ptr.add(y * dpitch as usize), row)
            };
        }
    }
    d.unlock(rec, dsub, pal)?;
    if lost {
        d.release_subs([dsub]);
    }
    Ok(())
}

/// com.rs copy_box: the box b (left, top, front, right, bottom, back) of a volume level through
/// the CPU copies (d3d9-tables-o.md OL-5b).
fn copy_box(
    rec: &mut Recorder,
    s: &Image,
    ssub: u32,
    d: &Image,
    dsub: u32,
    b: [u32; 6],
    pal: Option<&Palette>,
) -> c::Hr<()> {
    let (sp, sslice) = s.level_layout(s.level_of(ssub));
    let (dp, dslice) = d.level_layout(d.level_of(dsub));
    let (bw, bh) = (s.fmt.block_w.max(1), s.fmt.block_h.max(1));
    let bb = s.fmt.block_bytes as usize;
    let x = (b[0] / bw) as usize * bb;
    let row = (b[3].div_ceil(bw).saturating_sub(b[0] / bw)) as usize * bb;
    let src = s.source_bytes(rec, ssub)?.unwrap_or_default();
    let len = dslice.saturating_mul(d.level_size(d.level_of(dsub)).2 as usize);
    let (dst, _, _) = d.lock(None, dsub, None, 0)?;
    for z in b[2] as usize..b[5] as usize {
        for y in (b[1] / bh) as usize..b[4].div_ceil(bh) as usize {
            let so = z
                .saturating_mul(sslice)
                .saturating_add(y.saturating_mul(sp as usize))
                .saturating_add(x);
            let o = z
                .saturating_mul(dslice)
                .saturating_add(y.saturating_mul(dp as usize))
                .saturating_add(x);
            if let Some(srow) = src.get(so..so.saturating_add(row))
                && o.saturating_add(row) <= len
            {
                // SAFETY: the destination lock covers the whole level, len bytes.
                unsafe { std::ptr::copy_nonoverlapping(srow.as_ptr(), dst.add(o), row) };
            }
        }
    }
    d.unlock(rec, dsub, pal)
}

/// com.rs update_texture_images: the source's dirty boxes, level by level from skip.
pub(crate) fn update_texture_images(
    r: &mut Recorder,
    s: &Image,
    d: &Image,
    skip: u32,
    pal: Option<&Palette>,
) -> c::Hr<()> {
    let mut copied = Vec::new();
    for face in 0..d.faces {
        for dirty in s.dirty_boxes(face) {
            for level in 0..d.levels.min(s.levels - skip) {
                let ss = face * s.levels + level + skip;
                let ds = face * d.levels + level;
                let size = s.level_size(level + skip);
                if size != d.level_size(level) {
                    continue;
                }
                let b = s.region_at(level + skip, dirty);
                let whole = b == [0, 0, 0, size.0, size.1, size.2];
                let copy = if whole && d.dc_out() {
                    Err(c::D3DERR_INVALIDCALL)
                } else if whole {
                    d.copy_from_cpu(r, s, ss, ds, pal, false).map(|()| {
                        if !copied.contains(&ds) {
                            copied.push(ds);
                        }
                    })
                } else if s.kind == ImageKind::Volume {
                    copy_box(r, s, ss, d, ds, b, pal)
                } else {
                    let rect = [b[0] as i32, b[1] as i32, b[3] as i32, b[4] as i32];
                    copy_rect(r, s, ss, Some(rect), d, ds, Some((b[0], b[1])), pal)
                };
                if let Err(e) = copy {
                    d.release_subs(copied);
                    return Err(e);
                }
            }
        }
    }
    // d3d9-tables-o.md OM-5, then OL-5b: a successful UpdateTexture leaves the source clean
    d.release_subs(copied);
    s.clean();
    Ok(())
}

/// UpdateSurface(src, srect, dst, dpoint): neither multisampled (MS-13); validates through
/// `check_update_surface`, then copies whole-to-whole via `copy_from_cpu` or rows via `copy_rect`.
fn update_surface<G: Guest>(t: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let s = surf!(t, g, guard, a[0]);
    let d = surf!(t, g, guard, a[2]);
    if s.0.samples > 1 || d.0.samples > 1 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let sr = rect(g, a[1])?;
    let dp = words::<2>(g, a[3])?.map(|p| p.map(|x| x as i32));
    let (sw, sh, _) = s.0.level_size(s.0.level_of(s.1));
    let (dw, dh, _) = d.0.level_size(d.0.level_of(d.1));
    let end = |i: &Image, w, h| rules::SurfaceEnd {
        d3dfmt: i.d3dfmt,
        depth: i.fmt.depth,
        pool: i.pool,
        size: [w, h],
        block: [i.fmt.block_w, i.fmt.block_h],
    };
    let (sr, dp) = match rules::check_update_surface(end(&s.0, sw, sh), end(&d.0, dw, dh), sr, dp) {
        Ok(v) => v,
        Err(e) => return Ok(e as u32),
    };
    if s.0.is_sub_busy(s.1) || d.0.is_sub_busy(d.1) {
        return Ok(D3DERR_INVALIDCALL);
    }
    let whole = dp == [0, 0] && (sw, sh) == (dw, dh) && sr.map(|v| v as u32) == [0, 0, sw, sh];
    Ok(with_rec(guard, |c, r| {
        let pal = palette(c);
        if whole {
            d.0.copy_from_cpu(r, &s.0, s.1, d.1, pal.as_ref(), true)
        } else {
            copy_rect(
                r,
                &s.0,
                s.1,
                Some(sr),
                &d.0,
                d.1,
                Some((dp[0] as u32, dp[1] as u32)),
                pal.as_ref(),
            )
        }
    }))
}

/// The image of a texture face of this device (com.rs image_of: anything else is an invalid
/// call; a NULL one E_POINTER).
pub(crate) fn texture_image(
    t: &Table,
    g: &impl Guest,
    guard: &mut Guard<'_>,
    face: u32,
) -> Result<Arc<Image>, u32> {
    if face == 0 {
        return Err(hr::E_POINTER);
    }
    let h = object(t, g, guard, face, &TEXTURES, D3DERR_INVALIDCALL)?;
    let objs = guard.objs();
    let kind = objs.kind(h).ok_or(D3DERR_INVALIDCALL)?;
    match objs.get(h, kind) {
        Some(Obj::D9(Obj9::Texture(x))) => Ok(x.img.clone()),
        _ => Err(D3DERR_INVALIDCALL),
    }
}

/// UpdateTexture(src, dst): SYSTEMMEM into DEFAULT, same format, kind and faces; the source level
/// whose size is the destination's top level starts the copy (D3D9 skips larger ones).
fn update_texture<G: Guest>(t: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let s = match texture_image(t, g, guard, a[0]) {
        Ok(s) => s,
        Err(e) => return Ok(e),
    };
    let d = match texture_image(t, g, guard, a[1]) {
        Ok(d) => d,
        Err(e) => return Ok(e),
    };
    if let Err(e) = rules::check_update_texture(s.pool, d.pool) {
        return Ok(e as u32);
    }
    if s.d3dfmt != d.d3dfmt || s.kind != d.kind || s.faces != d.faces {
        return Ok(D3DERR_INVALIDCALL);
    }
    let Some(skip) = (0..s.levels).find(|&l| s.level_size(l) == d.level_size(0)) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    Ok(with_rec(guard, |c, r| {
        update_texture_images(r, &s, &d, skip, palette(c).as_ref())
    }))
}

fn get_render_target_data<G: Guest>(
    t: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    let s = surf!(t, g, guard, a[0]);
    let d = surf!(t, g, guard, a[1]);
    Ok(with_rec(guard, |_, r| s.0.read_into(r, s.1, &d.0, d.1)))
}

/// A swap chain's presented back buffer, the implicit one's for None (com.rs SwapChain9::front).
pub(crate) fn front(guard: &mut Guard<'_>, sc: Option<Handle>) -> Option<Arc<Image>> {
    let (d, objs) = parts(guard)?;
    let h = sc.or_else(|| d.swap_chains.first().copied())?;
    match objs.get(h, Kind::SwapChain9) {
        Some(Obj::D9(Obj9::SwapChain(sc))) => sc.buffers.first().cloned(),
        _ => None,
    }
}

/// GetFrontBufferData(swap chain, dst): a multisampled front buffer reads through its presented
/// resolve.
fn get_front_buffer_data<G: Guest>(
    t: &Table,
    g: &G,
    guard: &mut Guard<'_>,
    _: Handle,
    a: &[u32],
) -> Res {
    front_buffer_data(t, g, guard, None, a[1])
}

/// GetFrontBufferData of swap chain sc (None: the implicit one) into dst.
fn front_buffer_data(
    t: &Table,
    g: &impl Guest,
    guard: &mut Guard<'_>,
    sc: Option<Handle>,
    dst: u32,
) -> Res {
    let Some(bb) = front(guard, sc) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let d = surf!(t, g, guard, dst);
    Ok(with_rec(guard, |c, r| {
        let front = if bb.samples > 1 {
            c.front_resolved(r, &bb).ok_or(c::D3DERR_INVALIDCALL)?
        } else {
            bb
        };
        front.read_into(r, 0, &d.0, d.1)
    }))
}

fn stretch_end(i: &Image) -> rules::StretchEnd {
    use rules::StretchEnd as E;
    match i.kind {
        ImageKind::RenderTarget => E::RenderTarget,
        ImageKind::DepthStencil => E::DepthStencil,
        ImageKind::Offscreen => E::Offscreen,
        _ if i.usage & c::usage::DEPTHSTENCIL != 0 => E::DepthTexture,
        _ if i.usage & c::usage::RENDERTARGET != 0 => E::RenderTarget,
        _ => E::Texture,
    }
}

/// StretchRect(src, srect, dst, drect, filter): com.rs's rules (OS-1..OS-3), then a resolve, a
/// draw (scaling or conversion) or a region copy.
fn stretch_rect<G: Guest>(t: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let s = surf!(t, g, guard, a[0]);
    let d = surf!(t, g, guard, a[2]);
    let filter = a[4];
    let (sw, sh, _) = s.0.level_size(s.0.level_of(s.1));
    let (dw, dh, _) = d.0.level_size(d.0.level_of(d.1));
    let (sr, dr) = match (
        stretch_rect_of(rect(g, a[1])?, sw, sh),
        stretch_rect_of(rect(g, a[3])?, dw, dh),
    ) {
        (Ok(sr), Ok(dr)) => (sr, dr),
        (Err(e), _) | (_, Err(e)) => return Ok(e),
    };
    let stretching = (sr[2] - sr[0], sr[3] - sr[1]) != (dr[2] - dr[0], dr[3] - dr[1]);
    if let Err(e) = rules::check_stretch(
        stretch_end(&s.0),
        s.0.pool,
        stretch_end(&d.0),
        d.0.pool,
        true,
        stretching,
    ) {
        return Ok(e as u32);
    }
    // d3d9-tables-o.md OS-2: NONE, POINT or LINEAR only
    if filter > 2 {
        return Ok(D3DERR_INVALIDCALL);
    }
    Ok(with_rec(guard, |c, r| {
        // OS-3: a multisampled source is resolved first; multisampled depth does not stretch
        let s = if s.0.samples > 1 {
            if s.0.fmt.depth || d.0.fmt.depth {
                return Err(c::D3DERR_INVALIDCALL);
            }
            let whole = sr == [0, 0, sw, sh] && dr == sr && (dw, dh) == (sw, sh);
            if whole
                && d.0.samples == 1
                && d.0.id != 0
                && s.0.id != 0
                && d.0.fmt.host == s.0.fmt.host
            {
                // straight into the destination
                r.resolve_subresource(d.0.id, d.1, s.0.id, s.1, s.0.fmt.host);
                d.0.gpu_wrote(d.1);
                d.0.touched(d.1);
                return Ok(());
            }
            (c.resolved(r, &s.0, 0).ok_or(c::D3DERR_INVALIDCALL)?, 0)
        } else {
            s
        };
        if d.0.samples > 1 && d.0.fmt.depth {
            return Err(c::D3DERR_INVALIDCALL);
        }
        if stretching || s.0.fmt.host != d.0.fmt.host || d.0.samples > 1 {
            return c.stretch_rect(r, (&s.0, s.1, sr), (&d.0, d.1, dr), filter >= 2);
        }
        r.copy_subresource_region(
            d.0.id,
            d.1,
            [dr[0], dr[1], 0],
            s.0.id,
            s.1,
            Some(vmmate_gpucmd::cmd::Box3 {
                left: sr[0],
                top: sr[1],
                front: 0,
                right: sr[2],
                bottom: sr[3],
                back: 1,
            }),
        );
        d.0.gpu_wrote(d.1);
        Ok(())
    }))
}

#[cfg(test)]
#[path = "d9copy_tests.rs"]
mod tests;
