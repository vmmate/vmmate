//! D9N §6f S2b: Reset's native steps (d9::private RESET_PREPARE, RESET_REBUILD, RESET_SETTLE and
//! RESET_FAILED), in com.rs reset_with's order with the i686 side's work between them (S3
//! face9::reset: PREPARE, give_up and the present parameter fills and checks, REBUILD, fs.apply,
//! then SETTLE or FAILED).
//!
//! - PREPARE takes RESETTING for the calling thread. The owner is kept here
//!   ([Dev9::reset_owner]), and the d9 block's [d9::RESETTING] word holds HELD | CONTENDED, the
//!   value a LOCK token's wait stub waits on, so every other thread's call tails to LOCK on it
//!   ([waits]) until SETTLE or FAILED clears it and wakes them. The owner's own calls (its app's
//!   WndProc while fs.apply runs) go ahead. A D3D9 (not Ex) device then ends a recording and gives
//!   up its bindings except the implicit targets (com.rs reset_release, NR-1 step 5).
//! - L6 (decided here): a D3D9Ex device's PREPARE gives nothing up and its REBUILD makes no
//!   DEFAULT-pool check, as com.rs reset_with runs both only for D3D9 (NR-7: Ex keeps its state
//!   and its resources).
//! - REBUILD (args[0]: the filled present parameters): a D3D9 device's DEFAULT-pool check (NR-1
//!   step 6, after the i686 side's check_present_params, com.rs's order), then the implicit swap
//!   chain's new back buffers and automatic depth stencil (com.rs reset_swapchain). The swap chain
//!   object stays; its old surfaces detach (an app reference keeps one alive, and its container is
//!   then the device). A D3D9 device's state is a new Core; a D3D9Ex device keeps all of its state
//!   except render targets 1-3, the viewport and the scissor.
//! - The i686 reset sends RESET_FAILED even when PREPARE failed before it
//!   took RESETTING, so FAILED clears it only for its owner. A nested Reset or ResetEx from the
//!   owner (its WndProc) is refused at PREPARE with D3DERR_INVALIDCALL, and that Reset's own
//!   FAILED leaves the outer Reset's RESETTING in place.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use vmmate_d3d_w64abi::{d9, lock_word};

use crate::call::{Res, hr};
use crate::d3d9::core::{Core, Viewport9, pool};
use crate::d3d9::stateblock as sb;
use crate::d9dev::{self, Bind9, D3DERR_INVALIDCALL, Dev9, Obj9, parts};
use crate::d9state::with_holds;
use crate::guest::Guest;
use crate::objects::Obj;
use crate::table::{Guard, Handle, Kind, Objs};

/// What RESETTING holds while a Reset runs: the LOCK token's wait value.
const BUSY: u32 = lock_word::HELD | lock_word::CONTENDED;

/// A thread's tag, live until the thread exits (its TLS destructor), and whether it ever took
/// RESETTING: only those are remembered once gone, so the list stays as short as the number of
/// threads that ever ran a Reset.
struct Tag(u64, std::cell::Cell<bool>);

impl Drop for Tag {
    fn drop(&mut self) {
        if self.1.get() {
            gone()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(self.0);
        }
    }
}

thread_local! {
    static TAG: Tag = Tag(next_tag(), std::cell::Cell::new(false));
}

fn next_tag() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Tags of exited threads that took RESETTING.
fn gone() -> &'static Mutex<Vec<u64>> {
    static GONE: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    &GONE
}

/// Whether the thread tagged t has exited.
fn exited(t: u64) -> bool {
    gone()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&t)
}

/// This thread's tag (never 0): the provider runs on the calling guest thread. u64::MAX once the
/// thread's TLS is gone (a call from a thread-exit destructor): such threads would share one tag
/// that never reaches GONE, so PREPARE refuses them.
pub(crate) fn this_thread() -> u64 {
    TAG.try_with(|t| t.0).unwrap_or(u64::MAX)
}

/// The host address of d's RESETTING word when another thread's Reset runs: the call tails to
/// LOCK on it and is re-issued once SETTLE or FAILED cleared it. A Reset
/// whose owner thread exited between PREPARE and SETTLE or FAILED ends here (RESETTING cleared,
/// its waiters woken), so no thread waits on it forever.
pub(crate) fn waits(g: &impl Guest, d: &mut Dev9) -> Option<u64> {
    if d.reset_owner == 0 || d.reset_owner == this_thread() {
        return None;
    }
    if exited(d.reset_owner) {
        abandoned(g, d);
        return None;
    }
    Some(g.host(d.block.wrapping_add(d9::RESETTING)))
}

/// A Reset its owner never ended: RESETTING cleared and its waiters woken (the owner's thread
/// exited, or the device is being destroyed).
pub(crate) fn abandoned(g: &impl Guest, d: &mut Dev9) {
    if d.reset_owner != 0 {
        ABANDONED.fetch_add(1, Ordering::Relaxed);
        clear(g, d);
    }
}

static ABANDONED: AtomicU64 = AtomicU64::new(0);

/// Resets whose owner thread exited or whose device died before SETTLE or FAILED.
pub fn abandoned_resets() -> u64 {
    ABANDONED.load(Ordering::Relaxed)
}

/// The Reset ended: RESETTING cleared and its waiters woken.
fn clear(g: &impl Guest, d: &mut Dev9) {
    d.reset_owner = 0;
    d.reset_nested = 0;
    if let Some(w) = d9dev::guest_word(g, d.block.wrapping_add(d9::RESETTING)) {
        w.store(0, Ordering::Release);
        crate::table::wake(w);
    }
}

/// Release the app references the device held as render targets or depth stencil (h's public
/// counts), each as its last Release would, then publish the cross-at word.
fn release_public(g: &impl Guest, guard: &mut Guard<'_>, public: Vec<Handle>) {
    for h in public {
        if guard.objs().release(h) == Some(0) {
            d9dev::release_locked(g, guard, h);
        }
    }
    d9dev::publish_cross_at(g, guard);
}

/// The app-bound targets taken out of d (render targets and depth stencil bound by a public
/// count).
fn take_public(d: &mut Dev9) -> Vec<Handle> {
    d.rts
        .iter_mut()
        .chain(std::iter::once(&mut d.ds))
        .filter_map(|b| b.take_if(|x| x.public).map(|x| x.h))
        .collect()
}

/// RESET_PREPARE.
pub(crate) fn prepare(g: &impl Guest, guard: &mut Guard<'_>) -> Res {
    let me = this_thread();
    let Some((d, _)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if me == u64::MAX {
        return Ok(D3DERR_INVALIDCALL);
    }
    if d.reset_owner == me {
        d.reset_nested = d.reset_nested.saturating_add(1);
        return Ok(D3DERR_INVALIDCALL);
    }
    d.reset_owner = me;
    let _ = TAG.try_with(|t| t.1.set(true));
    d9dev::store_release(g, d.block.wrapping_add(d9::RESETTING), BUSY);
    if d.ex {
        return Ok(hr::S_OK);
    }
    let public = with_holds(g, guard, |d, _| {
        drop(d.recording.take());
        d.bound = sb::Binds::default();
        let keep_rts = d.rts.map(|b| b.is_some_and(|b| !b.public));
        let keep_ds = d.ds.is_some_and(|b| !b.public);
        d.core.drop_bindings(keep_rts, keep_ds);
        take_public(d)
    })
    .unwrap_or_default();
    release_public(g, guard, public);
    Ok(hr::S_OK)
}

/// D3D9 refuses a Reset while the app holds a D3DPOOL_DEFAULT resource or an implicit surface
/// (com.rs reset_blocked).
fn default_pool_live(objs: &Objs<'_>) -> bool {
    objs.handles().iter().any(|&(h, k)| {
        objs.public(h).is_some_and(|n| n != 0)
            && match objs.get(h, k) {
                Some(Obj::D9(Obj9::Texture(t))) => t.img.pool == pool::DEFAULT,
                Some(Obj::D9(Obj9::Surface(s))) => s.implicit || s.img.pool == pool::DEFAULT,
                Some(Obj::D9(Obj9::Buffer(b))) => b.pool == pool::DEFAULT,
                Some(Obj::D9(Obj9::SwapChain(s))) => !s.implicit,
                _ => false,
            }
    })
}

/// RESET_REBUILD(present parameters).
pub(crate) fn rebuild(g: &impl Guest, guard: &mut Guard<'_>, a: &[u32]) -> Res {
    let params = d9dev::read_present_params(g, a[0])?;
    let Some((d, mut objs)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if d.reset_owner != this_thread() || d.reset_nested != 0 {
        return Ok(D3DERR_INVALIDCALL);
    }
    if !d.ex && default_pool_live(&objs) {
        return Ok(D3DERR_INVALIDCALL);
    }
    let Some(&sc) = d.swap_chains.first() else {
        return Ok(D3DERR_INVALIDCALL);
    };
    let (buffers, auto_ds) = match d9dev::chain_images(d, &params) {
        Ok(x) => x,
        Err(e) => return Ok(e),
    };
    let slab = d.slab.clone();
    let (surfaces, ds) =
        match d9dev::chain_surfaces(g, &slab, &mut objs, sc, &buffers, auto_ds.as_ref()) {
            Ok(x) => x,
            Err(e) => return Ok(e),
        };
    let old = match objs.get_mut(sc, Kind::SwapChain9) {
        Some(Obj::D9(Obj9::SwapChain(s))) => {
            s.params = params;
            s.buffers = buffers.clone();
            s.auto_ds = auto_ds.clone();
            let old_ds = std::mem::replace(&mut s.ds, ds);
            let mut old = std::mem::replace(&mut s.surfaces, surfaces.clone());
            old.extend(old_ds);
            old
        }
        _ => return Ok(D3DERR_INVALIDCALL),
    };
    for &h in &old {
        if let Some(Obj::D9(Obj9::Surface(s))) = objs.get_mut(h, Kind::Surface9) {
            s.container = None;
        }
    }
    let pp = d9dev::present_params(&params);
    let public = with_holds(g, guard, |d, _| {
        if d.ex {
            let (min_z, max_z) = (d.core.viewport.min_z, d.core.viewport.max_z);
            for t in 1..4 {
                d.core.set_render_target(t, None);
            }
            d.core.set_viewport(Viewport9 {
                x: 0,
                y: 0,
                width: pp.width,
                height: pp.height,
                min_z,
                max_z,
            });
            d.core
                .set_scissor([0, 0, pp.width as i32, pp.height as i32]);
            d.core.invalidate();
        } else {
            d.core = Core::new(
                d.core.graveyard.clone(),
                pp.width,
                pp.height,
                pp.auto_depth_stencil,
            );
        }
        d.core.set_render_target(0, Some((buffers[0].clone(), 0)));
        d.core
            .set_depth_stencil(auto_ds.as_ref().map(|i| (i.clone(), 0)));
        if let Some(r) = d.recorder.as_mut() {
            r.clear_state();
        }
        let public = take_public(d);
        d.rts = [None; 4];
        d.rts[0] = Some(Bind9 {
            h: surfaces[0],
            public: false,
        });
        d.ds = ds.map(|h| Bind9 { h, public: false });
        public
    })
    .unwrap_or_default();
    let dead: Vec<Handle> = {
        let mut objs = guard.objs();
        old.into_iter()
            .filter(|&h| objs.unhold(h) == Some(0) && objs.unused(h))
            .collect()
    };
    for h in dead {
        d9dev::destroy(g, guard, h);
    }
    release_public(g, guard, public);
    Ok(hr::S_OK)
}

/// RESET_SETTLE: the owner's Reset (or, with no owner, a creation) is done.
pub(crate) fn settle(g: &impl Guest, guard: &mut Guard<'_>) -> Res {
    let Some((d, _)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if d.reset_owner == this_thread() {
        clear(g, d);
    }
    Ok(hr::S_OK)
}

/// RESET_FAILED: clears RESETTING only for its owner, and not for a nested Reset's.
pub(crate) fn failed(g: &impl Guest, guard: &mut Guard<'_>) -> Res {
    let Some((d, _)) = parts(guard) else {
        return Ok(D3DERR_INVALIDCALL);
    };
    if d.reset_owner != this_thread() {
        return Ok(hr::S_OK);
    }
    if d.reset_nested != 0 {
        d.reset_nested -= 1;
        return Ok(hr::S_OK);
    }
    clear(g, d);
    Ok(hr::S_OK)
}

#[cfg(test)]
#[path = "d9reset_tests.rs"]
mod tests;
