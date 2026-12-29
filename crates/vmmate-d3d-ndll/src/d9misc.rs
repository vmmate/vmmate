//! D9N §6f S2 group 5 (docs/designs/d3d9-wow64-native.md), first part: state block Capture and
//! Apply over the native holds, queries (never blocking), the swap chain rows and the device's
//! swap chain, display and creation getters, and the D3D9Ex priority and residency rows.

use crate::call::{Res, hr};
use crate::d3d9::stateblock as sb;
use crate::d9dev::{D3DERR_INVALIDCALL, Obj9, parts};
use crate::d9dispatch::Handler9;
use crate::d9state::{hand_out, put_face, settle_holds};
use crate::guest::Guest;
use crate::objects::Obj;
use crate::table::{Guard, Handle, Kind, Table};

/// S_FALSE (GetData: not yet).
const S_FALSE: u32 = 1;

/// The group's rows.
pub fn handler<G: Guest>(iface: &str, name: &str) -> Option<Handler9<G>> {
    let h: Handler9<G> = match (iface, name) {
        ("IDirect3DDevice9", "GetDeviceCaps") => {
            |_, g, _, _, a| put(g, a[0], &crate::d9caps::caps())
        }
        ("IDirect3DDevice9", "GetGammaRamp") => |_, g, guard, _, a| {
            if a[1] == 0 {
                return Ok(0);
            }
            let stored = parts(guard)
                .and_then(|(d, _)| d.gamma.as_deref().copied())
                .filter(|_| crate::gamma::enabled());
            let r = stored.unwrap_or_else(crate::gamma::identity);
            let b: Vec<u8> = r.iter().flat_map(|v| v.to_le_bytes()).collect();
            g.write(a[1], &b)?;
            Ok(0)
        },
        ("IDirect3DStateBlock9", "Capture") => |_, g, guard, h, _| block(g, guard, h, false),
        ("IDirect3DStateBlock9", "Apply") => |_, g, guard, h, _| block(g, guard, h, true),
        ("IDirect3DQuery9", "GetType") => {
            |_, _, guard, h, _| Ok(query(guard, h).map_or(0, |q| q.0))
        }
        ("IDirect3DQuery9", "GetDataSize") => |_, _, guard, h, _| {
            Ok(query(guard, h).map_or(0, |q| if matches!(q.0, 10 | 12) { 8 } else { 4 }))
        },
        ("IDirect3DQuery9", "Issue") => issue::<G>,
        ("IDirect3DQuery9", "GetData") => get_data::<G>,
        ("IDirect3DSwapChain9", "GetBackBuffer") => {
            |_, g, guard, h, a| back_buffer(g, guard, h, a[0], a[2])
        }
        ("IDirect3DSwapChain9", "GetPresentParameters") => |_, g, guard, h, a| {
            let Some(p) = swap_chain(guard, h, |s| Some(s.params)) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            put(g, a[0], &p)
        },
        ("IDirect3DSwapChain9", "GetDisplayMode") | ("IDirect3DDevice9", "GetDisplayMode") => {
            |_, g, _, _, a| put(g, *a.last().unwrap_or(&0), &display_mode())
        }
        ("IDirect3DSwapChain9Ex" | "IDirect3DDevice9Ex", "GetDisplayModeEx") => {
            display_mode_ex::<G>
        }
        // not implemented in com.rs either (its generator's NYI rows answer D3DERR_INVALIDCALL)
        ("IDirect3DSwapChain9Ex", "GetLastPresentCount" | "GetPresentStats")
        | (
            "IDirect3DDevice9",
            "ProcessVertices" | "DrawRectPatch" | "DrawTriPatch" | "DeletePatch",
        )
        | ("IDirect3DDevice9Ex", "SetConvolutionMonoKernel" | "ComposeRects") => {
            |_, _, _, _, _| Ok(D3DERR_INVALIDCALL)
        }
        ("IDirect3DDevice9", "GetSwapChain") => |_, g, guard, _, a| {
            let (i, out) = (a[0], a[1]);
            if out == 0 {
                return Ok(D3DERR_INVALIDCALL);
            }
            g.write_u32(out, 0)?;
            let dom = guard.handle();
            let Some((d, mut objs)) = parts(guard) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            let Some(&sc) = d.swap_chains.get(i as usize) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            let Some(face) = hand_out(&mut objs, sc, dom, "IDirect3DSwapChain9") else {
                return Ok(D3DERR_INVALIDCALL);
            };
            put_face(g, out, face);
            Ok(hr::S_OK)
        },
        ("IDirect3DDevice9", "GetNumberOfSwapChains") => {
            |_, _, guard, _, _| Ok(parts(guard).map_or(0, |(d, _)| d.swap_chains.len() as u32))
        }
        ("IDirect3DDevice9", "GetBackBuffer") => |_, g, guard, _, a| {
            let sc = parts(guard).and_then(|(d, _)| d.swap_chains.get(a[0] as usize).copied());
            match sc {
                Some(sc) => back_buffer(g, guard, sc, a[1], a[3]),
                None => Ok(D3DERR_INVALIDCALL),
            }
        },
        ("IDirect3DDevice9", "GetAvailableTextureMem") => |_, _, _, _, _| {
            let (dedicated, _) = crate::dxgi::display().video_memory();
            Ok(dedicated.min(u64::from(u32::MAX)) as u32 & !((1 << 20) - 1))
        },
        ("IDirect3DDevice9", "EvictManagedResources" | "SetDialogBoxMode") => {
            |_, _, _, _, _| Ok(hr::S_OK)
        }
        ("IDirect3DDevice9", "GetCreationParameters") => |_, g, guard, _, a| {
            let Some((d, _)) = parts(guard) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            let c = d.creation;
            put(g, a[0], &c)
        },
        ("IDirect3DDevice9Ex", "SetGPUThreadPriority") => |_, _, guard, _, a| {
            let p = a[0] as i32;
            let Some((d, _)) = parts(guard) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            if !(-7..=7).contains(&p) {
                return Ok(D3DERR_INVALIDCALL);
            }
            d.gpu_priority = p;
            Ok(hr::S_OK)
        },
        ("IDirect3DDevice9Ex", "GetGPUThreadPriority") => |_, g, guard, _, a| {
            let Some((d, _)) = parts(guard) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            let p = d.gpu_priority as u32;
            put(g, a[0], &[p])
        },
        // everything is resident (unified memory); a count without an array is invalid
        ("IDirect3DDevice9Ex", "CheckResourceResidency") => |_, _, _, _, a| {
            Ok(if a[1] != 0 && a[0] == 0 {
                D3DERR_INVALIDCALL
            } else {
                hr::S_OK
            })
        },
        _ => return None,
    };
    Some(h)
}

/// words to out (NULL: D3DERR_INVALIDCALL).
/// SetGammaRamp(swap chain, flags, ramp)'s native half (com.rs set_gamma_ramp): the implicit
/// swap chain's ramp, kept for GetGammaRamp, only with VMMATE_GAMMA=1. Returns nothing (void).
pub(crate) fn set_gamma_ramp(g: &impl Guest, guard: &mut Guard<'_>, a: &[u32]) -> Res {
    if !crate::gamma::enabled() || a[0] != 0 || a[2] == 0 {
        return Ok(0);
    }
    let mut b = [0u8; crate::gamma::ENTRIES * 2];
    g.read(a[2], &mut b)?;
    let mut r = [0u16; crate::gamma::ENTRIES];
    for (v, c) in r.iter_mut().zip(b.as_chunks::<2>().0) {
        *v = u16::from_le_bytes(*c);
    }
    if let Some((d, _)) = parts(guard) {
        d.gamma = Some(Box::new(r));
    }
    Ok(0)
}

fn put(g: &impl Guest, out: u32, w: &[u32]) -> Res {
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    g.write(out, &crate::d9state::bytes_of(w))?;
    Ok(hr::S_OK)
}

/// D3DDISPLAYMODE of the display the i686 side described (Width, Height, RefreshRate, Format).
fn display_mode() -> [u32; 4] {
    let d = crate::dxgi::display();
    let m = d.current();
    let hz = if m.hz == 0 { d.hz() } else { m.hz };
    [m.width, m.height, hz, crate::modes::d3d9_format(m.bpp)]
}

/// GetDisplayModeEx(mode, rotation): D3DDISPLAYMODEEX { Size (24), Width, Height, RefreshRate,
/// Format, ScanLineOrdering } and D3DDISPLAYROTATION_IDENTITY. The swap chain's form has no
/// swap chain index; the device's takes one first.
fn display_mode_ex<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let (out, rot) = if guard.objs().kind(h) == Some(Kind::Device9) {
        (a[1], a[2])
    } else {
        (a[0], a[1])
    };
    if out != 0 {
        if g.read_u32(out)? != 24 {
            return Ok(D3DERR_INVALIDCALL);
        }
        let m = display_mode();
        g.write(
            out.wrapping_add(4),
            &crate::d9state::bytes_of(&[m[0], m[1], m[2], m[3], 1]),
        )?;
    }
    if rot != 0 {
        g.write_u32(rot, 1)?;
    }
    Ok(hr::S_OK)
}

/// f on swap chain h.
fn swap_chain<T>(
    guard: &mut Guard<'_>,
    h: Handle,
    f: impl FnOnce(&crate::d9dev::SwapChain9) -> Option<T>,
) -> Option<T> {
    match guard.objs().get(h, Kind::SwapChain9) {
        Some(Obj::D9(Obj9::SwapChain(s))) => f(s),
        _ => None,
    }
}

/// GetBackBuffer(i, type, out) of swap chain sc.
fn back_buffer(g: &impl Guest, guard: &mut Guard<'_>, sc: Handle, i: u32, out: u32) -> Res {
    if out == 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    g.write_u32(out, 0)?;
    let Some(s) = swap_chain(guard, sc, |s| s.surfaces.get(i as usize).copied()) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let dom = guard.handle();
    let mut objs = guard.objs();
    let Some(face) = hand_out(&mut objs, s, dom, "IDirect3DSurface9") else {
        return Ok(D3DERR_INVALIDCALL);
    };
    put_face(g, out, face);
    Ok(hr::S_OK)
}

/// Capture (apply false) or Apply of state block h, refused while recording; the block's and the
/// device's holds follow the values that moved.
fn block(g: &impl Guest, guard: &mut Guard<'_>, h: Handle, apply: bool) -> Res {
    if parts(guard).is_none_or(|(d, _)| d.recording.is_some()) {
        return Ok(D3DERR_INVALIDCALL);
    }
    let (before, after) = {
        let Some((d, mut objs)) = parts(guard) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let Some(Obj::D9(Obj9::StateBlock(s))) = objs.get_mut(h, Kind::StateBlock9) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let mut before = crate::d9dev::device_holds(d);
        before.extend(held(&s.block));
        if apply {
            s.block.apply_app(&mut d.core, &mut d.bound);
        } else {
            s.block.capture(&d.core, &d.bound);
        }
        let mut after = crate::d9dev::device_holds(d);
        after.extend(held(&s.block));
        (before, after)
    };
    settle_holds(g, guard, before, after);
    Ok(hr::S_OK)
}

fn held(b: &sb::Block<crate::d9dev::NHolds>) -> Vec<Handle> {
    b.states
        .iter()
        .filter_map(|(_, v)| crate::d9dev::val_hold(v))
        .collect()
}

/// A query's type and last fence.
fn query(guard: &mut Guard<'_>, h: Handle) -> Option<(u32, u64, u64)> {
    match guard.objs().get(h, Kind::Query9) {
        Some(Obj::D9(Obj9::Query(q))) => Some((q.ty, q.fence, q.stamp)),
        _ => None,
    }
}

/// Issue(flags): END records the work fence (and a timestamp query's CPU time); BEGIN of a
/// timestamp or frequency query is D3DERR_INVALIDCALL.
fn issue<G: Guest>(_: &Table, _: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let flags = a[0];
    let Some((ty, _, _)) = query(guard, h) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if flags & 2 != 0 && matches!(ty, 10 | 12) {
        return Ok(D3DERR_INVALIDCALL);
    }
    if flags & 1 == 0 {
        return Ok(hr::S_OK);
    }
    let Some((d, mut objs)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let Some(r) = d.recorder.as_mut() else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let f = r.work_fence();
    let stamp = match ty {
        10 => crate::dxgi::display().now_ns(),
        12 => 1_000_000_000,
        _ => 0,
    };
    if let Some(Obj::D9(Obj9::Query(q))) = objs.get_mut(h, Kind::Query9) {
        q.fence = f;
        q.stamp = stamp;
        q.begun = false;
    }
    Ok(hr::S_OK)
}

/// GetData(data, size, flags): S_FALSE until the fence of the last Issue(END) completed (FLUSH
/// submits through it first). Never waits: an app spinning on a query polls again.
fn get_data<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, h: Handle, a: &[u32]) -> Res {
    let (data, size, flags) = (a[0], a[1], a[2]);
    let Some((ty, f, stamp)) = query(guard, h) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let (done, removed) = match parts(guard).and_then(|(d, _)| d.recorder.as_mut()) {
        Some(r) => {
            if flags & 1 != 0 {
                r.submit_through(f);
            }
            (r.completed_fence() >= f, r.gpu_removed())
        }
        None => (true, false),
    };
    if !done {
        return Ok(if removed {
            crate::d9present::D3DERR_DEVICELOST
        } else {
            S_FALSE
        });
    }
    if data == 0 {
        return Ok(hr::S_OK);
    }
    match ty {
        10 | 12 => {
            if size < 8 {
                return Ok(D3DERR_INVALIDCALL);
            }
            g.write(data, &stamp.to_le_bytes())?;
        }
        _ if size >= 4 => {
            let v = match ty {
                11 => 0,
                9 => 0x10_0000,
                _ => 1,
            };
            g.write_u32(data, v)?;
        }
        _ => {}
    }
    Ok(hr::S_OK)
}
