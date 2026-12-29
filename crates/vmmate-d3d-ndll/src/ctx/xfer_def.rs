//! Map and Unmap on a deferred context (com/deferred.rs map and unmap, serial path): only
//! WRITE_DISCARD of DYNAMIC resources, and NO_OVERWRITE of a buffer after a DISCARD in the same list.
//! The app writes into a block of the guest readback region; Unmap copies the bytes out and records
//! an operation that, at execution, maps the resource on the executing context with the same type,
//! copies them in and unmaps it ([replay_map]), so the recorder sees the immediate context's calls.
//! A NO_OVERWRITE replays only the 64-byte granules it changed since the list's last Unmap.

use super::super::deferred::Def;
use super::super::world::World;
use super::xfer_mem::{self, Regions};
use super::{
    BLOCK_ALIGN, DIM_BUFFER, Fail, MAP_WRITE_DISCARD, MAP_WRITE_NO_OVERWRITE, USAGE_DYNAMIC,
    map_with, resource_info, unmap as imm_unmap,
};
use crate::call::hr;
use crate::ctx::call::Stop;
use crate::guest::Guest;
use crate::layout32::Mapped as Mapped32;
use crate::table::Handle;

/// A mapped subresource until Unmap: the block of the readback region the app writes.
struct Pending {
    res: Handle,
    sub: u32,
    ty: u32,
    /// (guest address, bytes).
    block: (u32, u32),
    row: u32,
}

/// The bytes this list's last Unmap of a buffer's subresource left.
struct Last {
    res: Handle,
    sub: u32,
    bytes: Vec<u8>,
}

/// A deferred context's maps (com/deferred.rs DeferredState maps and last).
#[derive(Default)]
pub struct DefMaps {
    maps: Vec<Pending>,
    last: Vec<Last>,
}

impl DefMaps {
    /// FinishCommandList: the next list's first map of each resource is a DISCARD again, and a map
    /// still open does not carry into it (com/deferred.rs clears last and maps).
    pub fn list_ended(&mut self) {
        self.last.clear();
        self.drop_maps();
    }

    /// ExecuteCommandList of a nested list: it may DISCARD what this list maps NO_OVERWRITE next
    /// (com/deferred.rs clears last).
    pub fn nested(&mut self) {
        self.last.clear();
    }

    fn drop_maps(&mut self) {
        for m in self.maps.drain(..) {
            xfer_mem::free(m.block.0, m.block.1);
        }
    }
}

impl Drop for DefMaps {
    fn drop(&mut self) {
        self.drop_maps();
    }
}

/// Map on a deferred context (com/deferred.rs map; the caller checked pMappedResource): the block
/// holds zeros, or for a buffer's NO_OVERWRITE what this list's last Unmap of it left. Err: the
/// HRESULT.
pub fn map<G: Guest>(
    d: &mut Def,
    w: &mut World<'_>,
    g: &G,
    res: Handle,
    sub: u32,
    ty: u32,
) -> Result<Mapped32, u32> {
    if !matches!(ty, MAP_WRITE_DISCARD | MAP_WRITE_NO_OVERWRITE) {
        return Err(hr::E_INVALIDARG);
    }
    let info = resource_info(&w.objs, Some(res));
    if info.usage != USAGE_DYNAMIC {
        return Err(hr::E_INVALIDARG);
    }
    let buffer = info.dim == DIM_BUFFER;
    let (len, row, slice) = if buffer {
        (info.byte_width, info.byte_width, info.byte_width)
    } else {
        let shape = info.shape.ok_or(hr::E_INVALIDARG)?;
        let g = shape.sub(sub);
        let slice = g.row_bytes.checked_mul(g.rows).ok_or(hr::E_OUTOFMEMORY)?;
        let len = slice.checked_mul(g.slices).ok_or(hr::E_OUTOFMEMORY)?;
        let n = |v: usize| u32::try_from(v).map_err(|_| hr::E_OUTOFMEMORY);
        (n(len)?, n(g.row_bytes)?, n(slice)?)
    };
    // NO_OVERWRITE of a buffer needs a DISCARD earlier in the list, whatever VMMATE_D3D11_CAPS
    // says; of a texture it is refused under next, zeros otherwise
    if ty == MAP_WRITE_NO_OVERWRITE && !buffer && w.dev.xfer.caps11_next {
        return Err(hr::E_INVALIDARG);
    }
    let start = if ty == MAP_WRITE_NO_OVERWRITE && buffer {
        let l = d.maps.last.iter().find(|l| (l.res, l.sub) == (res, sub));
        Some(
            l.filter(|l| l.bytes.len() == len as usize)
                .ok_or(hr::E_INVALIDARG)?
                .bytes
                .clone(),
        )
    } else {
        None
    };
    let a = xfer_mem::alloc(w.dev.xfer.readback.base, len, BLOCK_ALIGN).ok_or(hr::E_OUTOFMEMORY)?;
    let bytes = start.unwrap_or_else(|| vec![0; len as usize]);
    if g.write(a, &bytes).is_err() {
        xfer_mem::free(a, len);
        return Err(hr::E_OUTOFMEMORY);
    }
    let maps = &mut d.maps.maps;
    if let Some(i) = maps.iter().position(|m| (m.res, m.sub) == (res, sub)) {
        let old = maps.swap_remove(i);
        xfer_mem::free(old.block.0, old.block.1);
    }
    maps.push(Pending {
        res,
        sub,
        ty,
        block: (a, len),
        row,
    });
    Ok(Mapped32 {
        data: a,
        row_pitch: row,
        depth_pitch: slice,
    })
}

/// Unmap on a deferred context (com/deferred.rs unmap): the block is read first (a fault returns
/// before anything changed), then the operation that writes it at execution is recorded.
pub fn unmap<G: Guest>(
    d: &mut Def,
    w: &mut World<'_>,
    g: &G,
    res: Option<Handle>,
    sub: u32,
) -> Result<(), Stop> {
    let Some(res) = res else { return Ok(()) };
    let Some(i) = d
        .maps
        .maps
        .iter()
        .position(|m| (m.res, m.sub) == (res, sub))
    else {
        return Ok(());
    };
    let (a, n) = d.maps.maps[i].block;
    let mut bytes = vec![0u8; n as usize];
    g.read(a, &mut bytes)?;
    let Pending { ty, row, .. } = d.maps.maps.swap_remove(i);
    xfer_mem::free(a, n);
    if resource_info(&w.objs, Some(res)).dim == DIM_BUFFER {
        let last = &mut d.maps.last;
        match last.iter_mut().find(|l| (l.res, l.sub) == (res, sub)) {
            Some(l) if ty == MAP_WRITE_NO_OVERWRITE => {
                let parts: Vec<(usize, Vec<u8>)> = changed_ranges(&l.bytes, &bytes)
                    .into_iter()
                    .map(|r| (r.start, bytes[r].to_vec()))
                    .collect();
                let len = bytes.len();
                l.bytes = bytes;
                d.record(
                    w,
                    [res],
                    Box::new(move |_, w| replay_map(w, res, sub, ty, Write::Parts(len, &parts))),
                );
                return Ok(());
            }
            Some(l) => l.bytes.clone_from(&bytes),
            None => last.push(Last {
                res,
                sub,
                bytes: bytes.clone(),
            }),
        }
    }
    d.record(
        w,
        [res],
        Box::new(move |_, w| replay_map(w, res, sub, ty, Write::Rows(&bytes, row))),
    );
    Ok(())
}

/// What a replayed map writes: the list's bytes, rows row bytes apart; or a NO_OVERWRITE's changed
/// ranges (offset, bytes), only when the mapping holds the buffer's len bytes.
enum Write<'a> {
    Rows(&'a [u8], u32),
    Parts(usize, &'a [(usize, Vec<u8>)]),
}

/// com/deferred.rs unmap's operation on the executing context: Map(ty), the bytes copied in,
/// Unmap, through the immediate context's own Map and Unmap. A wait the immediate Map decides
/// (a DISCARD with every region busy) is waited for here under the lock: one ExecuteCommandList
/// cannot retry (a B5 gap for W4).
fn replay_map(w: &mut World<'_>, res: Handle, sub: u32, ty: u32, write: Write<'_>) {
    let g = Regions([w.dev.xfer.dynpool, w.dev.xfer.readback]);
    let mut waits = 0;
    let m = loop {
        match map_with(w, &g, res, sub, ty, 0, false) {
            Ok(m) => break m,
            Err(Fail::Stop(Stop::Fence(f) | Stop::Room(f))) if waits < 2 => {
                w.wait = None;
                waits += 1;
                w.rec.wait_completed(f);
            }
            Err(e) => {
                static LOGGED: std::sync::Once = std::sync::Once::new();
                w.wait = None;
                LOGGED.call_once(|| match e {
                    Fail::Hr(h) => {
                        eprintln!("vmmate-d3d-ndll: deferred context map dropped (hr={h:#010x})");
                    }
                    Fail::Stop(s) => {
                        eprintln!("vmmate-d3d-ndll: deferred context map dropped ({s:?})");
                    }
                });
                return;
            }
        }
    };
    if m.data == 0 {
        let _ = imm_unmap(w, &g, Some(res), sub);
        return;
    }
    let at = |off: usize| u32::try_from(off).ok().and_then(|o| m.data.checked_add(o));
    match write {
        Write::Rows(bytes, row) if m.row_pitch == row => {
            let _ = g.write(m.data, bytes);
        }
        Write::Rows(bytes, row) => {
            let (row, pitch) = (row.max(1) as usize, m.row_pitch as usize);
            let n = row.min(pitch);
            for y in 0..bytes.len() / row {
                if let Some(a) = at(y * pitch) {
                    let _ = g.write(a, &bytes[y * row..y * row + n]);
                }
            }
        }
        Write::Parts(len, parts) => {
            if m.row_pitch as usize >= len {
                for (off, b) in parts {
                    if let Some(a) = at(*off) {
                        let _ = g.write(a, b);
                    }
                }
            }
        }
    }
    let _ = imm_unmap(w, &g, Some(res), sub);
}

/// The 64-byte granules where new differs from old, adjacent ones merged; the whole of new when
/// the lengths differ (vmmate-d3d d3d11caps::changed_ranges, a module this crate does not compile in).
fn changed_ranges(old: &[u8], new: &[u8]) -> Vec<std::ops::Range<usize>> {
    if old.len() != new.len() {
        return std::iter::once(0..new.len()).collect();
    }
    const GRANULE: usize = 64;
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    for (i, (a, b)) in old.chunks(GRANULE).zip(new.chunks(GRANULE)).enumerate() {
        if a == b {
            continue;
        }
        let (start, end) = (i * GRANULE, i * GRANULE + b.len());
        match out.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => out.push(start..end),
        }
    }
    out
}
