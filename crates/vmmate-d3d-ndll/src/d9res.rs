//! D9N §6f S2 group 4 (docs/designs/d3d9-wow64-native.md): the native resource methods, ported
//! from com.rs: private data, priority, type, the base texture rows, level descriptions, level
//! surfaces and volumes (their faces share the texture's count word: D3D9 forwards a level's
//! AddRef and Release to its container), GetContainer, the locks, dirty regions, buffer locks and
//! descriptions, and the shader and declaration getters.
//!
//! A buffer Lock runs the core's decide step ([Buffer9::lock_step]): where the i686 device waits
//! for the GPU, the call tails FENCE with the wait parked on the thread; its retry takes the wait
//! with whether it timed out (the fence not complete), so the core forks a region as today. The
//! parked wait is kept until the Lock answers without a tail, so it survives a HOST tail taken on
//! the retry (§6e M6).

use std::cell::Cell;
use std::sync::Arc;

use vmmate_d3d9::format::d3dfmt;
use vmmate_d3d9::fvf::VertexElement;

use crate::call::{Res, Stop, hr};
use crate::d3d9::core::{Buffer9, FenceWait, Image, ImageKind};
use crate::d3d9::rules9::{dc_blocks_lock, dc_unlock, keeps_priority, locked_region};
use crate::d9copy::{palette, rect};
use crate::d9dev::{self, D3DERR_INVALIDCALL, Obj9, Surf9, expose, new_held, parts};
use crate::d9dispatch::Handler9;
use crate::d9draw::with_rec;
use crate::d9state::{D3DERR_NOTFOUND, put_face, words};
use crate::faces::vtable_index;
use crate::guest::Guest;
use crate::objects::Obj;
use crate::table::{Guard, Handle, Kind, Table};

/// D3DERR_MOREDATA.
pub const D3DERR_MOREDATA: u32 = 0x8876_0867;
/// D3DSPD_IUNKNOWN.
const SPD_IUNKNOWN: u32 = 1;
/// The most bytes one SetPrivateData keeps.
const MAX_PRIVATE: u32 = 1 << 24;

/// The group's rows.
pub fn handler<G: Guest>(iface: &str, name: &str) -> Option<Handler9<G>> {
    let h: Handler9<G> = match (iface, name) {
        ("IDirect3DResource9" | "IDirect3DVolume9", "SetPrivateData") => set_private::<G>,
        ("IDirect3DResource9" | "IDirect3DVolume9", "GetPrivateData") => get_private::<G>,
        ("IDirect3DResource9" | "IDirect3DVolume9", "FreePrivateData") => free_private::<G>,
        ("IDirect3DResource9", "SetPriority") => {
            |_, _, guard, h, a| Ok(priority(guard, h, Some(a[0])))
        }
        ("IDirect3DResource9", "GetPriority") => |_, _, guard, h, _| Ok(priority(guard, h, None)),
        ("IDirect3DResource9", "PreLoad") => |_, _, _, _, _| Ok(0),
        ("IDirect3DResource9", "GetType") => {
            |_, _, guard, h, _| Ok(resource_type(guard.objs().kind(h)))
        }
        ("IDirect3DBaseTexture9", "SetLOD" | "GetLOD") => |_, _, _, _, _| Ok(0),
        ("IDirect3DBaseTexture9", "GetLevelCount") => {
            |_, _, guard, h, _| Ok(texture(guard, h).map_or(0, |i| i.app_levels()))
        }
        ("IDirect3DBaseTexture9", "SetAutoGenFilterType") => set_filter::<G>,
        ("IDirect3DBaseTexture9", "GetAutoGenFilterType") => |_, _, guard, h, _| {
            Ok(texture(guard, h).map_or(0, |i| {
                i.autogen_filter.load(std::sync::atomic::Ordering::Relaxed)
            }))
        },
        ("IDirect3DBaseTexture9", "GenerateMipSubLevels") => |_, _, guard, h, _| {
            if let Some(i) = texture(guard, h) {
                i.touched(0);
            }
            Ok(0)
        },
        ("IDirect3DTexture9" | "IDirect3DCubeTexture9", "GetLevelDesc") => level_desc::<G>,
        ("IDirect3DVolumeTexture9", "GetLevelDesc") => level_desc::<G>,
        ("IDirect3DTexture9", "GetSurfaceLevel") => {
            |_, g, guard, h, a| level(g, guard, h, 0, a[0], a[1])
        }
        ("IDirect3DCubeTexture9", "GetCubeMapSurface") => {
            |_, g, guard, h, a| level(g, guard, h, a[0], a[1], a[2])
        }
        ("IDirect3DVolumeTexture9", "GetVolumeLevel") => {
            |_, g, guard, h, a| level(g, guard, h, 0, a[0], a[1])
        }
        ("IDirect3DTexture9", "LockRect") => |_, g, guard, h, a| {
            let Some(i) = texture(guard, h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            lock_rect(g, guard, &i, a[0], a[1], a[2], a[3])
        },
        ("IDirect3DTexture9", "UnlockRect") => |_, _, guard, h, a| {
            let i = texture(guard, h);
            unlock(guard, i, a[0], false)
        },
        ("IDirect3DCubeTexture9", "LockRect") => |_, g, guard, h, a| {
            let Some(i) = texture(guard, h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            if a[1] >= i.app_levels() || a[0] >= 6 {
                return Ok(D3DERR_INVALIDCALL);
            }
            lock_rect(g, guard, &i, a[0] * i.levels + a[1], a[2], a[3], a[4])
        },
        ("IDirect3DCubeTexture9", "UnlockRect") => |_, _, guard, h, a| {
            let i = texture(guard, h);
            let levels = i.as_ref().map_or(0, |i| i.levels);
            let Some(sub) = ((a[0] as i32).max(0) as u32)
                .checked_mul(levels)
                .and_then(|s| s.checked_add(a[1]))
            else {
                return Ok(D3DERR_INVALIDCALL);
            };
            unlock(guard, i, sub, true)
        },
        ("IDirect3DTexture9", "AddDirtyRect") => {
            |_, g, guard, h, a| dirty_rect(g, guard, h, 0, a[0])
        }
        ("IDirect3DCubeTexture9", "AddDirtyRect") => {
            |_, g, guard, h, a| dirty_rect(g, guard, h, a[0], a[1])
        }
        ("IDirect3DVolumeTexture9", "LockBox") => |_, g, guard, h, a| {
            let Some(i) = texture(guard, h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            lock_box(g, guard, &i, a[0], a[1], a[2], a[3])
        },
        ("IDirect3DVolumeTexture9", "UnlockBox") => |_, _, guard, h, a| {
            let i = texture(guard, h);
            unlock(guard, i, a[0], false)
        },
        ("IDirect3DVolumeTexture9", "AddDirtyBox") => add_dirty_box::<G>,
        ("IDirect3DSurface9" | "IDirect3DVolume9", "GetContainer") => get_container::<G>,
        ("IDirect3DSurface9", "GetDesc") => |_, g, guard, h, a| {
            let Some((i, sub, _)) = surface(guard, h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            put_desc(g, a[0], &surface_desc(&i, i.level_of(sub)))
        },
        ("IDirect3DVolume9", "GetDesc") => |_, g, guard, h, a| {
            let Some((i, sub, _)) = surface(guard, h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            put_desc(g, a[0], &volume_desc(&i, sub))
        },
        ("IDirect3DSurface9", "LockRect") => |_, g, guard, h, a| {
            let Some((i, sub, _)) = surface(guard, h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            lock_rect(g, guard, &i, sub, a[0], a[1], a[2])
        },
        ("IDirect3DSurface9", "UnlockRect") | ("IDirect3DVolume9", "UnlockBox") => {
            |_, _, guard, h, _| {
                let s = surface(guard, h);
                let sub = s.as_ref().map_or(0, |s| s.1);
                unlock(guard, s.map(|s| s.0), sub, false)
            }
        }
        ("IDirect3DVolume9", "LockBox") => |_, g, guard, h, a| {
            let Some((i, sub, _)) = surface(guard, h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            lock_box(g, guard, &i, sub, a[0], a[1], a[2])
        },
        ("IDirect3DVertexBuffer9" | "IDirect3DIndexBuffer9", "Lock") => buffer_lock::<G>,
        ("IDirect3DVertexBuffer9" | "IDirect3DIndexBuffer9", "Unlock") => |_, _, guard, h, _| {
            let Some(b) = buffer(guard, h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            Ok(with_rec(guard, |_, r| b.unlock(r)))
        },
        ("IDirect3DVertexBuffer9", "GetDesc") => |_, g, guard, h, a| {
            let Some(b) = buffer(guard, h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            put_desc(
                g,
                a[0],
                &[d3dfmt::VERTEXDATA, 6, b.usage, b.pool, b.size, b.fvf],
            )
        },
        ("IDirect3DIndexBuffer9", "GetDesc") => |_, g, guard, h, a| {
            let Some(b) = buffer(guard, h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            put_desc(g, a[0], &[b.index_format, 7, b.usage, b.pool, b.size])
        },
        ("IDirect3DVertexShader9" | "IDirect3DPixelShader9", "GetFunction") => get_function::<G>,
        ("IDirect3DVertexDeclaration9", "GetDeclaration") => get_declaration::<G>,
        _ => return None,
    };
    Some(h)
}

/// f on the payload of h, if it is one of the D3D9 objects.
pub(crate) fn with_obj<T>(
    guard: &mut Guard<'_>,
    h: Handle,
    f: impl FnOnce(&Obj9) -> Option<T>,
) -> Option<T> {
    let objs = guard.objs();
    match objs.get(h, objs.kind(h)?) {
        Some(Obj::D9(o)) => f(o),
        _ => None,
    }
}

pub(crate) fn texture(guard: &mut Guard<'_>, h: Handle) -> Option<Arc<Image>> {
    with_obj(guard, h, |o| match o {
        Obj9::Texture(t) => Some(t.img.clone()),
        _ => None,
    })
}

/// A surface's (or volume's) image, subresource and container.
pub(crate) fn surface(
    guard: &mut Guard<'_>,
    h: Handle,
) -> Option<(Arc<Image>, u32, Option<Handle>)> {
    with_obj(guard, h, |o| match o {
        Obj9::Surface(s) => Some((s.img.clone(), s.sub, s.container)),
        _ => None,
    })
}

fn buffer(guard: &mut Guard<'_>, h: Handle) -> Option<Arc<Buffer9>> {
    with_obj(guard, h, |o| match o {
        Obj9::Buffer(b) => Some(b.clone()),
        _ => None,
    })
}

/// The pool a resource was created in.
fn pool_of(guard: &mut Guard<'_>, h: Handle) -> Option<u32> {
    with_obj(guard, h, |o| match o {
        Obj9::Texture(t) => Some(t.img.pool),
        Obj9::Surface(s) => Some(s.img.pool),
        Obj9::Buffer(b) => Some(b.pool),
        _ => None,
    })
}

/// D3DRESOURCETYPE of kind.
fn resource_type(kind: Option<Kind>) -> u32 {
    match kind {
        Some(Kind::Surface9) => 1,
        Some(Kind::Volume9) => 2,
        Some(Kind::Texture9) => 3,
        Some(Kind::VolumeTexture9) => 4,
        Some(Kind::CubeTexture9) => 5,
        Some(Kind::VertexBuffer9) => 6,
        Some(Kind::IndexBuffer9) => 7,
        _ => 0,
    }
}

/// words to out (a NULL out is D3DERR_INVALIDCALL).
fn put_desc(g: &impl Guest, out: u32, w: &[u32]) -> Res {
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    g.write(out, &crate::d9state::bytes_of(w))?;
    Ok(hr::S_OK)
}

/// D3DSURFACE_DESC (8 words on i686).
fn surface_desc(img: &Image, level: u32) -> [u32; 8] {
    let (w, h, _) = img.level_size(level);
    [img.d3dfmt, 1, img.usage, img.pool, img.ms.0, img.ms.1, w, h]
}

/// D3DVOLUME_DESC (7 words).
fn volume_desc(img: &Image, level: u32) -> [u32; 7] {
    let (w, h, d) = img.level_size(level);
    [img.d3dfmt, 2, img.usage, img.pool, w, h, d]
}

fn guid(g: &impl Guest, at: u32) -> Res<Option<[u8; 16]>> {
    if at == 0 {
        return Ok(None);
    }
    let mut b = [0u8; 16];
    g.read(at, &mut b)?;
    Ok(Some(b))
}

/// SetPrivateData(guid, data, size, flags): the bytes are copied in. D3DSPD_IUNKNOWN (an
/// interface the store would hold) is not served natively: E_NOTIMPL.
fn set_private<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let Some(id) = guid(g, a[0])? else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let (d, n, flags) = (a[1], a[2], a[3]);
    if flags & SPD_IUNKNOWN != 0 {
        return Ok(if n != 4 || d == 0 {
            D3DERR_INVALIDCALL
        } else {
            hr::E_NOTIMPL
        });
    }
    if (d == 0 && n != 0) || n > MAX_PRIVATE {
        return Ok(D3DERR_INVALIDCALL);
    }
    let mut v = Vec::new();
    if v.try_reserve_exact(n as usize).is_err() {
        return Ok(hr::E_OUTOFMEMORY);
    }
    v.resize(n as usize, 0);
    if n != 0 {
        g.read(d, &mut v)?;
    }
    let Some((dev, _)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    dev.private.retain(|p| !(p.0 == h && p.1 == id));
    dev.private.push((h, id, v));
    Ok(hr::S_OK)
}

/// GetPrivateData(guid, data, size): *size gets the stored size; a smaller buffer is
/// D3DERR_MOREDATA; a NULL data asks for the size.
fn get_private<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let Some(id) = guid(g, a[0])? else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let (d, n_at) = (a[1], a[2]);
    let Some((dev, _)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let Some((_, _, v)) = dev.private.iter().find(|p| p.0 == h && p.1 == id) else {
        return Ok(D3DERR_NOTFOUND);
    };
    if n_at == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let room = g.read_u32(n_at)?;
    let size = v.len() as u32;
    g.write_u32(n_at, size)?;
    if d == 0 {
        return Ok(hr::S_OK);
    }
    if room < size {
        return Ok(D3DERR_MOREDATA);
    }
    g.write(d, v)?;
    Ok(hr::S_OK)
}

fn free_private<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let Some(id) = guid(g, a[0])? else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let Some((dev, _)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let n = dev.private.len();
    dev.private.retain(|p| !(p.0 == h && p.1 == id));
    Ok(if dev.private.len() == n {
        D3DERR_NOTFOUND
    } else {
        hr::S_OK
    })
}

/// SetPriority (Some: the new value, returns the old one) or GetPriority: MANAGED resources keep
/// one, and DEFAULT ones on a D3D9Ex device (OP-1, OP-1b); the others answer 0.
fn priority(guard: &mut Guard<'_>, h: Handle, set: Option<u32>) -> u32 {
    let Some(pool) = pool_of(guard, h) else {
        return 0;
    };
    let Some((dev, _)) = parts(guard) else {
        return 0;
    };
    if !keeps_priority(pool, dev.ex) {
        return 0;
    }
    let at = dev.priority.iter().position(|p| p.0 == h);
    let old = at.map_or(0, |i| dev.priority[i].1);
    if let Some(v) = set {
        match at {
            Some(i) => dev.priority[i].1 = v,
            None => dev.priority.push((h, v)),
        }
    }
    old
}

/// D3DTEXF_NONE is refused (always on volumes, which never autogenerate).
fn set_filter<G: Guest>(_: &Table, _: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let Some(i) = texture(guard, h) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if a[0] == 0 || i.kind == ImageKind::Volume {
        return Ok(D3DERR_INVALIDCALL);
    }
    i.autogen_filter
        .store(a[0], std::sync::atomic::Ordering::Relaxed);
    Ok(hr::S_OK)
}

fn level_desc<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let Some(i) = texture(guard, h) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if a[0] >= i.app_levels() {
        return Ok(D3DERR_INVALIDCALL);
    }
    if i.kind == ImageKind::Volume {
        put_desc(g, a[1], &volume_desc(&i, a[0]))
    } else {
        put_desc(g, a[1], &surface_desc(&i, a[0]))
    }
}

/// GetSurfaceLevel / GetCubeMapSurface / GetVolumeLevel: the level object of subresource
/// face * levels + level, made on first use and held by the texture, with an AddRef of the
/// texture's count (the level's faces share it).
fn level(g: &impl Guest, guard: &mut Guard<'_>, h: Handle, face: u32, lvl: u32, out: u32) -> Res {
    let Some(img) = texture(guard, h) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if lvl >= img.app_levels() || face >= img.faces || out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    g.write_u32(out, 0)?;
    let sub = face * img.levels + lvl;
    let volume = img.kind == ImageKind::Volume;
    let (kind, iface) = if volume {
        (Kind::Volume9, "IDirect3DVolume9")
    } else {
        (Kind::Surface9, "IDirect3DSurface9")
    };
    let dom = guard.handle();
    let Some((dev, mut objs)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let have = match objs.get(h, objs.kind(h).unwrap_or(Kind::Texture9)) {
        Some(Obj::D9(Obj9::Texture(t))) => t.subs.get(sub as usize).copied().flatten(),
        _ => None,
    };
    let s = match have {
        Some(s) => s,
        None => {
            let Some((_, body)) = objs.body(h) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            let f = body.faces;
            let shared = (f.first + f.n * 16, f.count);
            let mut surf = Surf9::new(img.clone(), sub, false);
            surf.container = Some(h);
            let slab = dev.slab.clone();
            let s = match new_held(
                g,
                &slab,
                &mut objs,
                kind,
                Obj9::Surface(Box::new(surf)),
                Some(shared),
            ) {
                Ok(s) => s,
                Err(e) => return Ok(e),
            };
            if let Some(Obj::D9(Obj9::Texture(t))) =
                objs.get_mut(h, objs.kind(h).unwrap_or(Kind::Texture9))
            {
                if t.subs.len() <= sub as usize {
                    t.subs.resize(sub as usize + 1, None);
                }
                t.subs[sub as usize] = Some(s);
            }
            s
        }
    };
    let Some(face) = vtable_index(iface).and_then(|v| objs.face(s, v)) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    expose(&mut objs, h, dom);
    put_face(g, out, face);
    Ok(hr::S_OK)
}

/// GetContainer(riid, out): a level's texture, a back buffer's swap chain, else the device, each
/// through its QueryInterface.
fn get_container<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let Some((_, _, c)) = surface(guard, h) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let target = c
        .filter(|&c| guard.objs().kind(c).is_some())
        .unwrap_or(guard.handle());
    d9dev::query_interface(g, guard, target, a[0], a[1])
}

/// The image's address in guest terms (CPU copies live below 4 GiB natively).
fn guest_ptr(p: *mut u8) -> Option<u32> {
    u32::try_from(p as usize).ok()
}

/// LockRect(sub, out, rect, flags) of img: D3DLOCKED_RECT { Pitch, pBits }.
fn lock_rect(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    img: &Image,
    sub: u32,
    out: u32,
    r: u32,
    flags: u32,
) -> Res {
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let b = rect(g, r)?.map(|r| [r[0], r[1], 0, r[2], r[3], 1]);
    // OL-4: no lock while the texture's DC is out
    if dc_blocks_lock(img, sub) {
        return Ok(D3DERR_INVALIDCALL);
    }
    let mut got = None;
    let code = with_rec(guard, |_, rec| {
        let (p, pitch, _) = img.app_lock(Some(rec), sub, b, flags)?;
        got = Some((p, pitch));
        Ok(())
    });
    let Some((p, pitch)) = got.filter(|_| code == hr::S_OK) else {
        return Ok(code);
    };
    let Some(p) = guest_ptr(p) else {
        with_rec(guard, |c, r| {
            img.unlock_via(r, sub, palette(c).as_ref(), false)
        });
        return Ok(hr::E_OUTOFMEMORY);
    };
    // d3d9-tables-o.md OL-5b
    img.lock_dirty(sub, flags, locked_region(img, sub, b));
    g.write(out, &crate::d9state::bytes_of(&[pitch, p]))?;
    Ok(hr::S_OK)
}

/// LockBox(sub, out, box, flags): D3DLOCKED_BOX { RowPitch, SlicePitch, pBits }; a failed
/// LockBox clears pBits.
fn lock_box(
    g: &impl Guest,
    guard: &mut Guard<'_>,
    img: &Image,
    sub: u32,
    out: u32,
    at: u32,
    flags: u32,
) -> Res {
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let b = words::<6>(g, at)?.map(|w| w.map(|v| v as i32));
    let mut got = None;
    let code = with_rec(guard, |_, rec| {
        got = Some(img.app_lock(Some(rec), sub, b, flags)?);
        Ok(())
    });
    let Some((p, pitch, slice)) = got.filter(|_| code == hr::S_OK) else {
        g.write_u32(out.wrapping_add(8), 0)?;
        return Ok(code);
    };
    let Some(p) = guest_ptr(p) else {
        with_rec(guard, |c, r| {
            img.unlock_via(r, sub, palette(c).as_ref(), false)
        });
        g.write_u32(out.wrapping_add(8), 0)?;
        return Ok(hr::E_OUTOFMEMORY);
    };
    img.lock_dirty(sub, flags, locked_region(img, sub, b));
    g.write(out, &crate::d9state::bytes_of(&[pitch, slice, p]))?;
    Ok(hr::S_OK)
}

/// UnlockRect / UnlockBox (via_cube: IDirect3DCubeTexture9::UnlockRect, OL-1).
fn unlock(guard: &mut Guard<'_>, img: Option<Arc<Image>>, sub: u32, via_cube: bool) -> Res {
    let Some(img) = img else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if let Some(r) = dc_unlock(&img, sub, via_cube) {
        return Ok(crate::d9state::code(r));
    }
    Ok(with_rec(guard, |c, r| {
        img.unlock_via(r, sub, palette(c).as_ref(), via_cube)
    }))
}

/// AddDirtyRect(face, rect) (OL-5, OL-5a, OL-5b).
fn dirty_rect(g: &impl Guest, guard: &mut Guard<'_>, h: Handle, face: u32, at: u32) -> Res {
    let Some(img) = texture(guard, h) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if face >= img.faces {
        return Ok(D3DERR_INVALIDCALL);
    }
    let b = match rect(g, at)? {
        None => None,
        Some(r) if r[0] < 0 || r[1] < 0 => return Ok(D3DERR_INVALIDCALL),
        Some(r) => Some([r[0] as u32, r[1] as u32, 0, r[2] as u32, r[3] as u32, 1]),
    };
    Ok(dirty_region(&img, face, b))
}

fn add_dirty_box<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let Some(img) = texture(guard, h) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let b = words::<6>(g, a[0])?;
    Ok(dirty_region(&img, 0, b))
}

/// b checked against level 0 and added to face's dirty region (com.rs dirty_region).
fn dirty_region(img: &Image, face: u32, b: Option<[u32; 6]>) -> u32 {
    if let Some(b) = b {
        let size = [img.width, img.height, img.depth];
        if !(0..3).all(|i| b[i] < b[i + 3] && b[i + 3] <= size[i]) {
            return D3DERR_INVALIDCALL;
        }
    }
    img.add_dirty(face, b);
    hr::S_OK
}

/// A buffer Lock's (buffer, offset, size, flags) and the wait it tailed FENCE for.
type ParkedWait = Option<((Handle, u32, u32, u32), FenceWait)>;

thread_local! {
    /// The buffer Lock this thread tailed FENCE for.
    static PARKED_WAIT: Cell<ParkedWait> = const { Cell::new(None) };
}

/// Lock(offset, size, out, flags) of a vertex or index buffer, through the core's decide step.
fn buffer_lock<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let (offset, size, out, flags) = (a[0], a[1], a[2], a[3]);
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let Some(b) = buffer(guard, h) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let key = (h, offset, size, flags);
    let parked = PARKED_WAIT
        .take()
        .filter(|(k, _)| *k == key)
        .map(|(_, w)| w);
    let Some((d, _)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let wait_handle = d.wait_handle;
    let Some(rec) = d.recorder.as_mut() else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let retry = parked.map(|w| w.waited(rec.completed_fence() < w.value));
    match b.lock_step(rec, offset, size, flags, retry) {
        Err(w) => {
            w.submit(rec);
            PARKED_WAIT.set(Some((key, w)));
            Err(Stop::Fence(w.value, wait_handle))
        }
        Ok(r) => {
            let code = crate::d9state::code(r.map(|_| ()));
            // §6e M6: a retry whose HOST tail re-runs it keeps its wait
            if code != hr::S_OK
                && crate::d9arena::will_rerun()
                && let Some(w) = parked
            {
                PARKED_WAIT.set(Some((key, w)));
            }
            let Ok(p) = r else {
                return Ok(code);
            };
            let Some(p) = guest_ptr(p) else {
                let _ = b.unlock(rec);
                return Ok(hr::E_OUTOFMEMORY);
            };
            put_face(g, out, p);
            Ok(hr::S_OK)
        }
    }
}

/// GetFunction(data, size): the bytecode; a smaller buffer is D3DERR_INVALIDCALL.
fn get_function<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let (data, size_at) = (a[0], a[1]);
    let Some(s) = with_obj(guard, h, |o| match o {
        Obj9::Shader(s) => Some(s.clone()),
        _ => None,
    }) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if size_at == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    let bytes = (s.tokens.len() as u32).saturating_mul(4);
    if data != 0 {
        if g.read_u32(size_at)? < bytes {
            return Ok(D3DERR_INVALIDCALL);
        }
        g.write(data, &crate::d9state::bytes_of(&s.tokens))?;
    }
    g.write_u32(size_at, bytes)?;
    Ok(hr::S_OK)
}

/// GetDeclaration(elements, count): *count = elements + D3DDECL_END; a non-NULL array gets them.
fn get_declaration<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let (out, n_at) = (a[0], a[1]);
    let Some(d) = with_obj(guard, h, |o| match o {
        Obj9::Decl(d) => Some(d.clone()),
        _ => None,
    }) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if n_at == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    g.write_u32(n_at, d.elements.len() as u32 + 1)?;
    if out != 0 {
        let bytes: Vec<u8> = d
            .elements
            .iter()
            .chain(std::iter::once(&VertexElement::END))
            .flat_map(|e| e.to_bytes())
            .collect();
        g.write(out, &bytes)?;
    }
    Ok(hr::S_OK)
}

#[cfg(test)]
#[path = "d9res_tests.rs"]
mod tests;
