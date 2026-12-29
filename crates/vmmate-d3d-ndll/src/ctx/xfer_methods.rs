//! The guest side of the transfer methods ([super::xfer]): copies, updates, Map/Unmap, the
//! DeviceContext1 clears and discards, and the DeviceContext2 tiled methods. Each handler reads its
//! arguments in validate, probes its outputs, runs the logic under the device lock and writes its
//! outputs after. On a deferred context (com/deferred.rs, serial path) the call is recorded with
//! its arguments and data copied, and replays the immediate context's logic at execution; Map and
//! Unmap are [super::xfer::xfer_def]'s.

use std::cell::RefCell;

use super::State;
use super::call::{Cx, Stop};
use super::imm::Imm;
use super::methods::{Handler, on, work};
use super::world::World;
use super::xfer::{self, Fail, xfer_def, xfer_view};
use crate::call::hr;
use crate::guest::{Fault, Guest};
use crate::layout32::{self as l32, Box3, Mapped as Mapped32, Rect};
use crate::table::{Handle, Kind};

pub(super) fn pick<G: Guest>(name: &str) -> Option<Handler<G>> {
    let h: Handler<G> = match name {
        "CopyResource" => copy_resource,
        "CopySubresourceRegion" | "CopySubresourceRegion1" => copy_subresource_region,
        "UpdateSubresource" | "UpdateSubresource1" => update_subresource,
        "ResolveSubresource" => resolve_subresource,
        "GenerateMips" => generate_mips,
        "Map" => map,
        "Unmap" => unmap,
        "DiscardResource" => discard_resource,
        "DiscardView" => discard_view,
        "DiscardView1" => discard_view1,
        "ClearView" => clear_view,
        "SetResourceMinLOD" => set_resource_min_lod,
        "UpdateTileMappings" => update_tile_mappings,
        "CopyTileMappings" => copy_tile_mappings,
        "CopyTiles" => copy_tiles,
        "UpdateTiles" => update_tiles,
        "ResizeTilePool" => resize_tile_pool,
        "TiledResourceBarrier" => tiled_resource_barrier,
        _ => return None,
    };
    Some(h)
}

pub(super) fn pick_device3<G: Guest>(name: &str) -> Option<Handler<G>> {
    let h: Handler<G> = match name {
        "WriteToSubresource" => write_to_subresource,
        "ReadFromSubresource" => read_from_subresource,
        _ => return None,
    };
    Some(h)
}

fn deferred<G: Guest>(cx: &Cx<'_, G>) -> bool {
    cx.peek.kind == Kind::Deferred
}

/// [work] recorded on a deferred context only when record says so (com/deferred.rs's discards
/// under VMMATE_D3D11_CAPS=next).
fn work_if<G: Guest, F>(
    cx: &Cx<'_, G>,
    keep: &[Option<Handle>],
    record: impl FnOnce(&World<'_>) -> bool,
    op: F,
) -> Result<u32, Stop>
where
    F: Fn(&mut Imm, &mut World<'_>) + Send + Sync + 'static,
{
    cx.locked(|s, w| match s {
        State::Immediate(c) => op(c, w),
        State::Deferred(d) => {
            if record(w) {
                d.record(w, keep.iter().flatten().copied(), Box::new(op));
            }
        }
    })
    .map(|()| 0)
}

/// An HRESULT method's outcome.
fn hresult(r: Result<(), Fail>) -> Result<u32, Stop> {
    match r {
        Ok(()) => Ok(hr::S_OK),
        Err(Fail::Hr(h)) => Ok(h),
        Err(Fail::Stop(s)) => Err(s),
    }
}

fn read_box<G: Guest>(cx: &Cx<'_, G>, p: u32) -> Result<Option<Box3>, Stop> {
    if p == 0 {
        return Ok(None);
    }
    let mut b = [0u8; Box3::SIZE as usize];
    cx.read(p, &mut b)?;
    Ok(Some(Box3::decode(&b)))
}

/// [work] for a copy: on the immediate context the source's mapped blocks reach its shadow first
/// ([xfer::pull_mapped]).
fn copy_work<G: Guest, F>(
    cx: &Cx<'_, G>,
    dst: Option<Handle>,
    src: Option<Handle>,
    op: F,
) -> Result<u32, Stop>
where
    F: Fn(&mut Imm, &mut World<'_>) + Send + Sync + 'static,
{
    cx.locked(|s, w| match s {
        State::Immediate(c) => {
            if let Some(h) = src {
                xfer::pull_mapped(w, cx.guest, h)?;
            }
            op(c, w);
            Ok(())
        }
        State::Deferred(d) => {
            d.record(w, [dst, src].into_iter().flatten(), Box::new(op));
            Ok(())
        }
    })?
    .map(|()| 0)
}

fn copy_resource<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (d, s) = (cx.obj(cx.arg(0))?, cx.obj(cx.arg(1))?);
    if (d.is_none() || s.is_none()) && deferred(cx) {
        return Ok(0);
    }
    copy_work(cx, d, s, move |_, w| xfer::copy_resource(w, d, s))
}

/// CopySubresourceRegion(1): the copy flags are promises about overlap; the copy is ordered.
fn copy_subresource_region<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let dst = cx.obj(cx.arg(0))?;
    let (ds, x, y, z) = (cx.arg(1), cx.arg(2), cx.arg(3), cx.arg(4));
    let (src, ss) = (cx.obj(cx.arg(5))?, cx.arg(6));
    let bx = read_box(cx, cx.arg(7))?;
    if (dst.is_none() || src.is_none()) && deferred(cx) {
        return Ok(0);
    }
    copy_work(cx, dst, src, move |_, w| {
        xfer::copy_subresource_region(w, dst, ds, x, y, z, src, ss, bx)
    })
}

thread_local! {
    /// UpdateSubresource's copy of the app's rows, kept between calls up to [SCRATCH_KEEP].
    pub(super) static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

const SCRATCH_KEEP: usize = 4 << 20;

/// The largest update the fast path copies under the device lock (one memcpy of the hold).
const UPD_FAST_MAX: usize = 4 << 10;

#[cfg(test)]
thread_local! {
    /// Tests run both arms of [upd_fast] on one thread.
    pub(super) static UPD_FAST_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// VMMATE_D3D_UPD_FAST (UPD1-A, default on, `0` off): an immediate context's update of at most
/// [UPD_FAST_MAX] bytes plans, copies the app's bytes (fault-guarded) and records in one locked
/// section, and the scratch copy only grows (no zero fill per call). Off: main's two locked
/// sections around a zero-filled scratch.
fn upd_fast() -> bool {
    #[cfg(test)]
    if let Some(v) = UPD_FAST_TEST.with(std::cell::Cell::get) {
        return v;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D_UPD_FAST").ok().as_deref() != Some("0"))
}

#[cfg(test)]
thread_local! {
    /// Tests run both arms of [upd_direct] on one thread.
    pub(super) static UPD_DIRECT_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// VMMATE_D3D_UPD_DIRECT (UPD1-B, default on, `0` off; only under [upd_fast]): the fast path's
/// update of an inline constant buffer with no CPU access copies the app's bytes (fault-guarded)
/// once, straight into the recorder's copy of the buffer, instead of through the scratch. Off: the
/// scratch copy, then the recorder's.
fn upd_direct() -> bool {
    #[cfg(test)]
    if let Some(v) = UPD_DIRECT_TEST.with(std::cell::Cell::get) {
        return v;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D_UPD_DIRECT").ok().as_deref() != Some("0"))
}

/// The first len bytes of the scratch, grown (zero-filled) only past its longest use so far.
fn scratch_of(s: &mut Vec<u8>, len: usize, grow_only: bool) -> &mut [u8] {
    if !grow_only {
        s.clear();
    }
    if s.len() < len {
        s.resize(len, 0);
    }
    &mut s[..len]
}

/// What the fast path's locked section did: the whole update, or nothing but the plan, which
/// the two-phase path takes on from.
enum Fast {
    Done,
    Slow(Option<xfer::UpdatePlan>),
}

/// UpdateSubresource(1) (the flags are hints; the update is ordered). Validate takes the lock once
/// to size the copy (the resource's description is under it), copies exactly the bytes the box and
/// pitches cover with no lock held, then the update runs under the lock. A deferred context records
/// the copy, replayed as the immediate context's update.
/// The rows of an update whose app pitches spread them past [SCRATCH_KEEP], read one by one and
/// packed (pitch row_bytes, slices row_bytes * rows): at most the box, which the subresource bounds,
/// where the span the pitches cover can reach 4 GB.
fn read_rows<G: Guest>(
    cx: &Cx<'_, G>,
    src: u32,
    row_bytes: usize,
    rows: usize,
    slices: usize,
    pitch: usize,
    slice_pitch: usize,
) -> Result<Vec<u8>, Stop> {
    let mut out = vec![0u8; row_bytes * rows * slices];
    for (k, row) in out.chunks_exact_mut(row_bytes).enumerate() {
        let at = (k / rows) as u64 * slice_pitch as u64 + (k % rows) as u64 * pitch as u64;
        let addr = u32::try_from(u64::from(src) + at).map_err(|_| {
            Stop::Fault(Fault {
                addr: u32::MAX,
                write: false,
            })
        })?;
        cx.read(addr, row)?;
    }
    Ok(out)
}

fn update_subresource<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (dst, sub) = (cx.obj(cx.arg(0))?, cx.arg(1));
    let bx = read_box(cx, cx.arg(2))?;
    let (src, pitch, depth) = (cx.arg(3), cx.arg(4), cx.arg(5));
    let Some(d) = dst else { return Ok(0) };
    if src == 0 {
        return Ok(0);
    }
    // The immediate context's update goes to the off-thread queue with the app's bytes,
    // as a deferred context records it (the description that sizes the copy is cached per handle)
    if !deferred(cx)
        && let Some(q) = super::cs::queue(cx.peek.domain)
        && let Some(mut p) = q.producer(cx.site.teb32)
        && let Some(info) = p.info(d)
    {
        let plan = xfer::update_plan(&info, sub, bx.as_ref(), pitch, depth);
        let len = plan.map_or(0, |p| p.len() as usize);
        if len <= super::cs::PAYLOAD_MAX {
            let op = super::cs::Bytes(move |_: &mut Imm, w: &mut World<'_>, bytes: &[u8]| {
                xfer::replay_update_subresource(w, dst, sub, bx, bytes, pitch, depth);
            });
            let fill = |b: &mut [u8]| {
                if b.is_empty() {
                    Ok(())
                } else {
                    cx.read(src, b)
                }
            };
            match p.push(len, fill, op)? {
                Ok(()) => return Ok(0),
                Err(_full) => {}
            }
        }
    }
    let fast = upd_fast();
    let plan = if fast && !deferred(cx) {
        let step = cx.locked(|s, w| {
            let State::Immediate(_) = s else {
                return Err(Stop::Invalid);
            };
            let info = xfer::resource_info(&w.objs, Some(d));
            let plan = xfer::update_plan(&info, sub, bx.as_ref(), pitch, depth);
            let len = plan.map_or(0, |p| p.len() as usize);
            if len > UPD_FAST_MAX {
                return Ok(Fast::Slow(plan));
            }
            if upd_direct() {
                let fill = |b: &mut [u8]| {
                    if b.is_empty() {
                        Ok(())
                    } else {
                        cx.read(src, b)
                    }
                };
                if let Some(done) = xfer::update_inline_planned(w, d, &info, plan, fill) {
                    done?;
                    return Ok(Fast::Done);
                }
            }
            SCRATCH.with(|s| {
                let mut s = s.borrow_mut();
                let bytes = scratch_of(&mut s, len, true);
                if len > 0 {
                    cx.read(src, bytes)?;
                }
                xfer::update_planned(w, d, &info, plan, sub, bx, bytes, false)
            })?;
            Ok(Fast::Done)
        })??;
        match step {
            Fast::Done => return Ok(0),
            Fast::Slow(plan) => plan,
        }
    } else {
        cx.locked(|_, w| xfer::update_plan_of(w, d, sub, bx.as_ref(), pitch, depth))?
    };
    if let Some(xfer::UpdatePlan::Texture {
        row_bytes,
        rows,
        slices,
        pitch: p,
        slice_pitch,
        len,
        ..
    }) = plan
        && len as usize > SCRATCH_KEEP.max(row_bytes * rows * slices)
    {
        let packed = read_rows(cx, src, row_bytes, rows, slices, p, slice_pitch)?;
        let (pitch, depth) = (row_bytes as u32, (row_bytes * rows) as u32);
        if deferred(cx) {
            return work(cx, &[dst], move |_, w| {
                xfer::replay_update_subresource(w, dst, sub, bx, &packed, pitch, depth)
            });
        }
        return on(cx, |_, w| {
            xfer::update_subresource(w, dst, sub, bx, &packed, pitch, depth)
        })?
        .map(|()| 0);
    }
    let len = plan.map(|p| p.len());
    if deferred(cx) {
        let mut bytes = vec![0u8; len.unwrap_or(0) as usize];
        if !bytes.is_empty() {
            cx.read(src, &mut bytes)?;
        }
        return work(cx, &[dst], move |_, w| {
            xfer::replay_update_subresource(w, dst, sub, bx, &bytes, pitch, depth)
        });
    }
    let run = |bytes: &[u8]| -> Result<u32, Stop> {
        on(cx, |_, w| {
            xfer::update_subresource(w, dst, sub, bx, bytes, pitch, depth)
        })?
        .map(|()| 0)
    };
    let Some(len) = len else { return run(&[]) };
    let len = len as usize;
    if len > SCRATCH_KEEP {
        let mut v = vec![0u8; len];
        cx.read(src, &mut v)?;
        return run(&v);
    }
    SCRATCH.with(|s| {
        let mut s = s.borrow_mut();
        let bytes = scratch_of(&mut s, len, fast);
        cx.read(src, bytes)?;
        run(bytes)
    })
}

fn resolve_subresource<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (dst, ds) = (cx.obj(cx.arg(0))?, cx.arg(1));
    let (src, ss, format) = (cx.obj(cx.arg(2))?, cx.arg(3), cx.arg(4));
    if (dst.is_none() || src.is_none()) && deferred(cx) {
        return Ok(0);
    }
    work(cx, &[dst, src], move |_, w| {
        xfer::resolve_subresource(w, dst, ds, src, ss, format)
    })
}

fn generate_mips<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let v = cx.obj(cx.arg(0))?;
    if v.is_none() && deferred(cx) {
        return Ok(0);
    }
    work(cx, &[v], move |_, w| xfer::generate_mips(w, v))
}

/// Map: D3D11_MAPPED_SUBRESOURCE (12 bytes on i686) is probed before anything is committed and
/// written after; a null pointer maps a default texture for Write/ReadFromSubresource (the
/// immediate context only).
fn map<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let res = cx.obj(cx.arg(0))?;
    let (sub, ty, flags, out) = (cx.arg(1), cx.arg(2), cx.arg(3), cx.arg(4));
    if deferred(cx) {
        let Some(res) = res else {
            return Ok(hr::E_POINTER);
        };
        if out == 0 {
            return Ok(hr::E_INVALIDARG);
        }
        cx.probe_out(out, Mapped32::SIZE as usize)?;
        let made = cx.locked(|s, w| match s {
            State::Deferred(d) => xfer_def::map(d, w, cx.guest, res, sub, ty),
            State::Immediate(_) => Err(hr::E_INVALIDARG),
        })?;
        return match made {
            Ok(m) => {
                let _ = cx.guest.write(out, &m.encode());
                Ok(hr::S_OK)
            }
            Err(h) => Ok(h),
        };
    }
    if out == 0 {
        return hresult(on(cx, |_, w| {
            xfer::map_null(w, cx.guest, res, sub, ty, flags)
        })?);
    }
    cx.probe_out(out, Mapped32::SIZE as usize)?;
    match on(cx, |_, w| xfer::map(w, cx.guest, res, sub, ty, flags))? {
        Ok(m) => {
            // committed: a write that fails now loses the value, as on Windows (A' item 7)
            let _ = cx.guest.write(out, &m.encode());
            Ok(hr::S_OK)
        }
        Err(e) => hresult(Err(e)),
    }
}

fn unmap<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (res, sub) = (cx.obj(cx.arg(0))?, cx.arg(1));
    cx.locked(|s, w| match s {
        State::Immediate(_) => xfer::unmap(w, cx.guest, res, sub),
        State::Deferred(d) => xfer_def::unmap(d, w, cx.guest, res, sub),
    })?
    .map(|()| 0)
}

/// A deferred context records the discards only under VMMATE_D3D11_CAPS=next (com/deferred.rs).
fn caps(w: &World<'_>) -> bool {
    w.dev.xfer.caps11_next
}

fn discard_resource<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let r = cx.obj(cx.arg(0))?;
    if r.is_none() && deferred(cx) {
        return Ok(0);
    }
    work_if(cx, &[r], caps, move |_, w| {
        xfer_view::discard_resource(w, r)
    })
}

fn discard_view<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let v = cx.obj(cx.arg(0))?;
    if v.is_none() && deferred(cx) {
        return Ok(0);
    }
    work_if(cx, &[v], caps, move |_, w| xfer_view::discard_view(w, v))
}

/// DiscardView1: only the rectangles' presence matters (with them nothing is discarded), which a
/// deferred context replays as a non-null pointer.
fn discard_view1<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (v, rects, n) = (cx.obj(cx.arg(0))?, cx.arg(1), cx.arg(2));
    if v.is_none() && deferred(cx) {
        return Ok(0);
    }
    let part = u32::from(rects != 0 && n > 0);
    work_if(cx, &[v], caps, move |_, w| {
        xfer_view::discard_view1(w, v, part, part)
    })
}

/// ClearView: com.rs reads nothing unless VMMATE_D3D11_CAPS=next is on and the call is not
/// predicated away, so a first look under the lock decides before the colour and rectangles are
/// copied in. A deferred context records the copies (com/deferred.rs clear_view).
/// The most rectangles a ClearView copies (16 bytes each): a longer list is dropped (com.rs reads
/// it in place). Rectangles may overlap, so no resource size bounds a list.
pub(super) const CLEAR_RECTS_MAX: u32 = 1 << 16;

fn clear_view<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let v = cx.obj(cx.arg(0))?;
    let (color, rects, n) = (cx.arg(1), cx.arg(2), cx.arg(3));
    let (caps, predicated) = cx.locked(|s, w| {
        let predicated = matches!(s, State::Immediate(c) if c.predicated);
        (w.dev.xfer.caps11_next, predicated)
    })?;
    if !caps {
        if !deferred(cx) {
            xfer_view::nyi("ID3D11DeviceContext1::ClearView");
        }
        return Ok(0);
    }
    if predicated || color == 0 || (n > 0 && rects == 0) || v.is_none() || n > CLEAR_RECTS_MAX {
        return Ok(0);
    }
    let mut cb = [0u8; 16];
    cx.read(color, &mut cb)?;
    let c4 = l32::f32x4(&cb);
    let list = if n > 0 {
        let Some(len) = l32::array_bytes(n, Rect::SIZE) else {
            return Ok(0);
        };
        let mut b = vec![0u8; len as usize];
        cx.read(rects, &mut b)?;
        Some(
            b.as_chunks::<{ Rect::SIZE as usize }>()
                .0
                .iter()
                .map(|r| {
                    let r = Rect::decode(r);
                    [r.left, r.top, r.right, r.bottom]
                })
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };
    work(cx, &[v], move |c, w| {
        if !c.predicated {
            xfer_view::clear_view(w, v, c4, list.as_deref());
        }
    })
}

/// SetResourceMinLOD: not implemented on the immediate context; a deferred context drops it
/// silently (com/deferred.rs).
fn set_resource_min_lod<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    if !deferred(cx) {
        xfer_view::nyi("ID3D11DeviceContext::SetResourceMinLOD");
    }
    Ok(0)
}

fn update_tile_mappings<G: Guest>(_cx: &Cx<'_, G>) -> Result<u32, Stop> {
    xfer_view::nyi("ID3D11DeviceContext2::UpdateTileMappings");
    Ok(hr::E_NOTIMPL)
}

fn copy_tile_mappings<G: Guest>(_cx: &Cx<'_, G>) -> Result<u32, Stop> {
    xfer_view::nyi("ID3D11DeviceContext2::CopyTileMappings");
    Ok(hr::E_NOTIMPL)
}

fn copy_tiles<G: Guest>(_cx: &Cx<'_, G>) -> Result<u32, Stop> {
    xfer_view::nyi("ID3D11DeviceContext2::CopyTiles");
    Ok(0)
}

fn update_tiles<G: Guest>(_cx: &Cx<'_, G>) -> Result<u32, Stop> {
    xfer_view::nyi("ID3D11DeviceContext2::UpdateTiles");
    Ok(0)
}

fn resize_tile_pool<G: Guest>(_cx: &Cx<'_, G>) -> Result<u32, Stop> {
    xfer_view::nyi("ID3D11DeviceContext2::ResizeTilePool");
    Ok(hr::E_NOTIMPL)
}

fn tiled_resource_barrier<G: Guest>(_cx: &Cx<'_, G>) -> Result<u32, Stop> {
    xfer_view::nyi("ID3D11DeviceContext2::TiledResourceBarrier");
    Ok(0)
}

/// Guest address of row `(z, y)` in an app buffer at `base` with `pitches = (row, depth)`,
/// checking that `[addr, addr + row_bytes)` stays inside the 32-bit guest address space.
fn rw_row_addr(
    base: u32,
    z: usize,
    y: usize,
    row_bytes: usize,
    pitches: (u32, u32),
    write: bool,
) -> Result<u32, Stop> {
    let (row_pitch, depth_pitch) = pitches;
    let addr = (z as u64)
        .checked_mul(u64::from(depth_pitch))
        .and_then(|d| {
            (y as u64)
                .checked_mul(u64::from(row_pitch))
                .and_then(|r| d.checked_add(r))
        })
        .and_then(|o| u64::from(base).checked_add(o))
        .and_then(|a| {
            a.checked_add(row_bytes as u64)
                .filter(|&end| end <= 1u64 << 32)
                .and_then(|_| u32::try_from(a).ok())
        });
    addr.ok_or(Stop::Fault(Fault {
        addr: u32::MAX,
        write,
    }))
}

/// Log the first failure reason once per process per method (neighbours' logging pattern).
pub(super) fn log_rw_fail_once(write: bool, reason: &'static str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WRITE_SEEN: AtomicBool = AtomicBool::new(false);
    static READ_SEEN: AtomicBool = AtomicBool::new(false);
    let (flag, method) = if write {
        (&WRITE_SEEN, "ID3D11Device3::WriteToSubresource")
    } else {
        (&READ_SEEN, "ID3D11Device3::ReadFromSubresource")
    };
    if !flag.swap(true, Ordering::Relaxed) {
        eprintln!("vmmate-d3d-ndll: {method} ignored: {reason}");
    }
}

/// ID3D11Device3::WriteToSubresource(dst, sub, box, src, row_pitch, depth_pitch): gated on
/// `VMMATE_D3D11_CAPS=next`; validates `box_span` before reading the app's rows outside the lock.
fn write_to_subresource<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (res_face, sub, box_ptr, src, row_pitch, depth_pitch) = (
        cx.arg(0),
        cx.arg(1),
        cx.arg(2),
        cx.arg(3),
        cx.arg(4),
        cx.arg(5),
    );
    if !cx.locked(|_, w| w.dev.xfer.caps11_next)? {
        xfer_view::nyi("ID3D11Device3::WriteToSubresource");
        return Ok(0);
    }
    let Some(res) = cx.obj(res_face)? else {
        return Ok(0);
    };
    if src == 0 {
        return Ok(0);
    }
    let bx = read_box(cx, box_ptr)?;
    let plan = match cx.locked(|_, w| xfer::rw_plan(w, res, sub, bx, true))? {
        Ok(p) => p,
        Err(reason) => {
            log_rw_fail_once(true, reason);
            return Ok(0);
        }
    };
    let s = plan.span;
    let pitches = (row_pitch, depth_pitch);
    rw_row_addr(src, s.slices - 1, s.rows - 1, s.row_bytes, pitches, false)?;
    let mut packed = vec![0u8; plan.total];
    let mut off = 0usize;
    for z in 0..s.slices {
        for y in 0..s.rows {
            let addr = rw_row_addr(src, z, y, s.row_bytes, pitches, false)?;
            cx.read(addr, &mut packed[off..off + s.row_bytes])?;
            off += s.row_bytes;
        }
    }
    if let Err(reason) = on(cx, |_, w| {
        xfer::write_to_subresource(w, cx.guest, res, sub, bx, &packed)
    })?? {
        log_rw_fail_once(true, reason);
    }
    Ok(0)
}

/// ID3D11Device3::ReadFromSubresource(dst, row_pitch, depth_pitch, src, sub, box): gated on
/// `VMMATE_D3D11_CAPS=next`; copies out under the lock, unmaps any implicit map, then writes the
/// rows to the app's guest memory.
fn read_from_subresource<G: Guest>(cx: &Cx<'_, G>) -> Result<u32, Stop> {
    let (dst, row_pitch, depth_pitch, res_face, sub, box_ptr) = (
        cx.arg(0),
        cx.arg(1),
        cx.arg(2),
        cx.arg(3),
        cx.arg(4),
        cx.arg(5),
    );
    if !cx.locked(|_, w| w.dev.xfer.caps11_next)? {
        xfer_view::nyi("ID3D11Device3::ReadFromSubresource");
        return Ok(0);
    }
    let Some(res) = cx.obj(res_face)? else {
        return Ok(0);
    };
    if dst == 0 {
        return Ok(0);
    }
    let bx = read_box(cx, box_ptr)?;
    let (s, out) = match on(cx, |_, w| {
        xfer::read_from_subresource(w, cx.guest, res, sub, bx)
    })?? {
        Ok(v) => v,
        Err(reason) => {
            log_rw_fail_once(false, reason);
            return Ok(0);
        }
    };
    let pitches = (row_pitch, depth_pitch);
    rw_row_addr(dst, s.slices - 1, s.rows - 1, s.row_bytes, pitches, true)?;
    let mut off = 0usize;
    for z in 0..s.slices {
        for y in 0..s.rows {
            let addr = rw_row_addr(dst, z, y, s.row_bytes, pitches, true)?;
            cx.guest.write(addr, &out[off..off + s.row_bytes])?;
            off += s.row_bytes;
        }
    }
    Ok(0)
}
