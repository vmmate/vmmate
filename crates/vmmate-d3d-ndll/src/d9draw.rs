//! D9N §6f S2 group 2 (docs/designs/d3d9-wow64-native.md): the native draws, Clear and ColorFill,
//! ported from com.rs over the compiled-in core. The UP draws' vertex and index data and Clear's
//! rectangles are copied in before the core runs; every count is bounded before it is multiplied
//! (com.rs up_bytes: u32 checked, at most MaxPrimitiveCount primitives), and the copy's buffer is
//! reserved fallibly (a count the app's memory cannot hold answers E_OUTOFMEMORY, never an abort).

use vmmate_d3d9::format::d3dfmt;
use vmmate_d3d9::fvf;

use crate::call::{Res, hr};
use crate::d3d9::core as c;
use crate::d9dev::{D3DERR_INVALIDCALL, parts};
use crate::d9dispatch::Handler9;
use crate::d9state::{code, surface, with_holds, words};
use crate::guest::Guest;
use crate::table::{Guard, Handle, Table};

/// D3DCAPS9.MaxPrimitiveCount (com.rs MAX_PRIMITIVES).
const MAX_PRIMITIVES: u32 = 0x00ff_ffff;
/// The most rectangles one Clear reads (com.rs).
const MAX_RECTS: u32 = 4096;

/// The group's rows.
pub fn handler<G: Guest>(iface: &str, name: &str) -> Option<Handler9<G>> {
    if iface != "IDirect3DDevice9" {
        return None;
    }
    let h: Handler9<G> = match name {
        "DrawPrimitive" => draw::<G>,
        "DrawIndexedPrimitive" => draw_indexed::<G>,
        "DrawPrimitiveUP" => draw_up::<G>,
        "DrawIndexedPrimitiveUP" => draw_indexed_up::<G>,
        "Clear" => clear::<G>,
        "ColorFill" => color_fill::<G>,
        _ => return None,
    };
    Some(h)
}

/// n items of size bytes as a length: None when it overflows or passes u32::MAX (com.rs up_bytes).
fn up_bytes(n: u32, size: u32) -> Option<usize> {
    n.checked_mul(size).map(|b| b as usize)
}

/// len bytes at at, copied in; None when the host cannot hold them. A range past the 32-bit
/// space faults at once, and the copy grows by the chunk it read, so a count the app's memory
/// does not back faults before host memory is committed for it.
fn copy_in(g: &impl Guest, at: u32, len: usize) -> Res<Option<Vec<u8>>> {
    const CHUNK: usize = 1 << 16;
    if u64::from(at) + len as u64 > 1 << 32 {
        return Err(crate::guest::Fault {
            addr: u32::MAX,
            write: false,
        }
        .into());
    }
    let mut v = Vec::new();
    if v.try_reserve_exact(len).is_err() {
        return Ok(None);
    }
    let mut buf = [0u8; CHUNK];
    while v.len() < len {
        let n = (len - v.len()).min(CHUNK);
        g.read(at.wrapping_add(v.len() as u32), &mut buf[..n])?;
        v.extend_from_slice(&buf[..n]);
    }
    Ok(Some(v))
}

/// f with the device's core and recorder (com.rs Device9::with).
pub(crate) fn with_rec(
    guard: &mut Guard<'_>,
    f: impl FnOnce(&mut c::Core, &mut crate::recorder::Recorder) -> c::Hr<()>,
) -> u32 {
    match parts(guard) {
        Some((d, _)) => match d.recorder.as_mut() {
            Some(r) => code(f(&mut d.core, r)),
            None => D3DERR_INVALIDCALL,
        },
        None => D3DERR_INVALIDCALL,
    }
}

/// More primitives than the caps allow are refused before any work (a fan's generated index list
/// is sized by the count).
fn draw<G: Guest>(_: &Table, _: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let (pt, start, count) = (a[0], a[1], a[2]);
    if count > MAX_PRIMITIVES {
        return Ok(D3DERR_INVALIDCALL);
    }
    Ok(with_rec(guard, |c, r| c.draw(r, pt, start, count)))
}

fn draw_indexed<G: Guest>(_: &Table, _: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let (pt, base, start, count) = (a[0], a[1] as i32, a[4], a[5]);
    if count > MAX_PRIMITIVES {
        return Ok(D3DERR_INVALIDCALL);
    }
    Ok(with_rec(guard, |c, r| {
        c.draw_indexed(r, pt, base, start, count)
    }))
}

/// DrawPrimitiveUP: the stream-0 reset after it is not recorded by a state block (SB-14).
fn draw_up<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let (pt, count, data, stride) = (a[0], a[1], a[2], a[3]);
    let Some(n) = up_bytes(fvf::vertex_count(pt, count), stride) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if data == 0 || n == 0 || count > MAX_PRIMITIVES {
        return Ok(D3DERR_INVALIDCALL);
    }
    let Some(bytes) = copy_in(g, data, n)? else {
        return Ok(hr::E_OUTOFMEMORY);
    };
    let r = with_rec(guard, |c, r| c.draw_up(r, pt, count, &bytes, stride));
    if r != hr::S_OK {
        return Ok(r);
    }
    with_holds(g, guard, |d, _| d.bound.streams[0] = None);
    Ok(r)
}

fn draw_indexed_up<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let (pt, min, num, count, idx, ifmt, data, stride) =
        (a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]);
    let n = fvf::vertex_count(pt, count);
    let isz = if ifmt == d3dfmt::INDEX32 { 4 } else { 2 };
    if idx == 0 || data == 0 || n == 0 || count > MAX_PRIMITIVES {
        return Ok(D3DERR_INVALIDCALL);
    }
    let (Some(ilen), Some(vlen)) = (
        up_bytes(n, isz),
        min.checked_add(num).and_then(|v| up_bytes(v, stride)),
    ) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let (Some(ib), Some(vb)) = (copy_in(g, idx, ilen)?, copy_in(g, data, vlen)?) else {
        return Ok(hr::E_OUTOFMEMORY);
    };
    let r = with_rec(guard, |c, r| {
        c.draw_indexed_up(r, pt, min, num, count, &ib, ifmt, &vb, stride)
    });
    if r != hr::S_OK {
        return Ok(r);
    }
    with_holds(g, guard, |d, _| {
        d.bound.streams[0] = None;
        d.bound.indices = None;
    });
    Ok(r)
}

/// Clear(count, rects, flags, color, z, stencil): at most MAX_RECTS rectangles are read.
fn clear<G: Guest>(_: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    let (count, at, flags, color, z, stencil) =
        (a[0], a[1], a[2], a[3], f32::from_bits(a[4]), a[5]);
    let rects: Vec<[i32; 4]> = if count == 0 || at == 0 {
        Vec::new()
    } else {
        let n = count.min(MAX_RECTS) as usize;
        let mut b = vec![[0u8; 16]; n];
        g.read(at, b.as_flattened_mut())?;
        b.iter()
            .map(|r| {
                std::array::from_fn(|i| {
                    i32::from_le_bytes([r[4 * i], r[4 * i + 1], r[4 * i + 2], r[4 * i + 3]])
                })
            })
            .collect()
    };
    Ok(with_rec(guard, |c, r| {
        c.clear(r, &rects, flags, color, z, stencil)
    }))
}

/// ColorFill(surface, rect, color): DEFAULT-pool surfaces only; a NULL surface is E_POINTER
/// (windows-rs Ref::ok).
fn color_fill<G: Guest>(t: &Table, g: &G, guard: &mut Guard<'_>, _: Handle, a: &[u32]) -> Res {
    if a[0] == 0 {
        return Ok(hr::E_POINTER);
    }
    let (_, img, sub, _) = match surface(t, g, guard, a[0]) {
        Ok(s) => s,
        Err(e) => return Ok(e),
    };
    if img.pool != c::pool::DEFAULT {
        return Ok(D3DERR_INVALIDCALL);
    }
    let rect = words::<4>(g, a[1])?.map(|r| r.map(|x| x as i32));
    Ok(with_rec(guard, |c, r| {
        c.color_fill(r, &img, sub, rect, a[2])
    }))
}

#[cfg(test)]
#[path = "d9draw_tests.rs"]
mod tests;
