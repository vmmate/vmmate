//! D3D11's two reference counts on device children: the app's (what AddRef/Release
//! report) and the immediate context's, which keeps bound objects alive without counting
//! for the app (Wine: the wined3d object's references). VMMate's COM objects have one
//! count; the context's references on each object (bindings, the render-target list, the
//! predicate) are tallied here by object identity, and the Release slots of the vtables of
//! bindable objects are patched so that:
//!
//! - Release reports the app-visible count (the count minus the context's references);
//! - a Release once the app's references are gone (an app over-releasing an object it
//!   bound; Wine's tests do) is ignored instead of freeing an object the context still uses;
//! - the device can tell which of its references come from objects only the context keeps
//!   (`com::hidden_refs`), so it reports its app-visible count and frees the context (and
//!   with it those objects and itself) once the app's last reference goes.
//!
//! Invariant: every decrement of a bindable object's count that is not provably its last
//! happens under the tally's lock (`INTERNAL`), after a count check (`own_count` above 1
//! or above the context's references): `child_release`, the nudge's `give_back`,
//! `release_context_ref`. A decrement made outside the lock is one that may free the
//! object: the count was 1 under the lock (no one else holds a reference to give back or
//! to bind with, and the object is marked dying there, so the weak references of the
//! device's caches (`ResKeep`, `StateCache`), which upgrade only under the lock through
//! `live`, cannot hand out a new one). That holds for an object the context does not hold too (`child_release`
//! with nothing tallied): between an unlocked check and its decrement, other threads can
//! bind it, release their own reference and unbind it. Otherwise a check under the lock ("others remain") and a decrement outside it can
//! interleave, and the checked decrement frees the object inside the lock (its drop then
//! releases the device, which takes the context lock and then this one: an order
//! inversion and a re-entry). Reading `own_count` outside the lock (at bind: `on_bind`,
//! `context_ref`; `bindable_id` for the caches) is safe without that: its AddRef and
//! unhooked Release come from a caller that holds a reference of its own, so that Release
//! is never the last.

use super::*;
use std::sync::atomic::AtomicIsize;

/// Context references per object identity (the identity `IUnknown` pointer).
static INTERNAL: Mutex<Option<crate::fasthash::FastMap<usize, u32>>> = Mutex::new(None);

/// Objects whose last reference is being released after the tally's lock (marked under
/// it, cleared after the release): a weak reference to one must not be upgraded (the
/// count is 1 and about to be 0; an upgrade would make the release not the last, and
/// another thread's checked decrement could then free it under the lock). Read and
/// marked only under `INTERNAL`.
static DYING: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn mark_dying(id: usize) {
    if let Ok(mut v) = DYING.lock() {
        v.push(id);
    }
}

/// Objects whose last reference the context (`release_context_refs`: every unbind, single or
/// batched, and a view's or swap chain slot's `Kept`) gives back after the tally's lock: their tally went under it, so until that release an app Release of
/// them would take `child_release`'s unheld path, and an over-release would free the object
/// before the context's release (a use after free). `child_release` ignores a Release of
/// one at count 1 that is not the context's own (`INTERNAL_RELEASES`). Marked under
/// `INTERNAL`, cleared after the release (an object allocated at the address meanwhile is
/// marked until then, as with `DYING`).
static DEFERRED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// `DEFERRED`'s length, stored under its lock: `deferred` skips the lock while 0 (a mark
/// is made under `INTERNAL`, so a reader under it sees it).
static DEFERRED_LEN: AtomicUsize = AtomicUsize::new(0);

fn mark_deferred(id: usize) {
    let mut v = DEFERRED.lock().unwrap_or_else(|e| e.into_inner());
    v.push(id);
    DEFERRED_LEN.store(v.len(), Ordering::Relaxed);
}

fn clear_deferred(id: usize) {
    let mut v = DEFERRED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = v.iter().position(|&x| x == id) {
        v.swap_remove(i);
    }
    DEFERRED_LEN.store(v.len(), Ordering::Relaxed);
}

/// Under `INTERNAL`: `id`'s last reference is being given back by a batched unbind.
fn deferred(id: usize) -> bool {
    DEFERRED_LEN.load(Ordering::Relaxed) != 0
        && DEFERRED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
}

fn clear_dying(id: usize) {
    if let Ok(mut v) = DYING.lock()
        && let Some(i) = v.iter().position(|&x| x == id)
    {
        v.swap_remove(i);
    }
}

/// Bound objects a nudge keeps alive with a reference of its own (`child_release`, from
/// its AddRef to its give-back), once per such reference. Changed and read only under
/// `INTERNAL`, like the references themselves (taken and, while others remain, given
/// back under it), so `kept_of_device` sees each reference and its entry together. The
/// nudge's reference is not the app's: without the entry an object only the context (and
/// the nudge) keeps looked held by the app, its device reference counted as the app's,
/// and a device Release meanwhile reported one too many (check.sh, 2026-10-26).
/// An entry outlives its reference by nothing: the give-back removes it before giving
/// the reference back (so an object later allocated at the same address is never taken
/// for one a nudge keeps). Poisoning is ignored (the Vec is consistent after any push or
/// remove).
static KEEPS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

fn keeps() -> std::sync::MutexGuard<'static, Vec<usize>> {
    KEEPS.lock().unwrap_or_else(|e| e.into_inner())
}

fn remove_keep(id: usize) {
    let mut v = keeps();
    if let Some(i) = v.iter().position(|&x| x == id) {
        v.swap_remove(i);
    }
}

/// Reads a bindable object's count by its identity (`object_of`'s `Obj::count`, without
/// the interface pointer).
type CountFn = unsafe fn(usize) -> u32;

/// Tallied objects whose app-visible count reached 0 at some point while the context held
/// them (`child_release`): the only candidates for "only the context keeps it", so a
/// release decision (`kept_of_device`, the device's) checks these instead of walking every hold slot
/// (the walk over ~1000 slots was 20 % of a Direct2D raster thread). An object enters
/// when an app Release under the tally's lock leaves it no reference beyond the context's
/// and the nudges' (the only way that count falls: every other decrement of a tallied
/// object, the context's own (`release_context_ref`) and a nudge's give-back, removes its
/// tally or keep entry with it, and `own_count` gives back what it takes), and leaves when
/// the context's last reference goes (its tally entry with it). An entry the app took a
/// reference on again (a Get*) stays and is checked like the others: the set is a
/// superset, the counts decide. Changed and read only under `INTERNAL`.
static ORPHANS: Mutex<Option<Orphans>> = Mutex::new(None);

/// `ORPHANS`: each candidate's count reader and device, and how many candidates each device
/// has (`kept_of_device`'s bound: resources only views keep can be thousands).
#[derive(Default)]
struct Orphans {
    map: crate::fasthash::FastMap<usize, (CountFn, usize)>,
    per_device: crate::fasthash::FastMap<usize, u32>,
}

impl Orphans {
    fn insert(&mut self, id: usize, f: CountFn, device: usize) {
        if let Some((_, old)) = self.map.insert(id, (f, device)) {
            if old == device {
                return;
            }
            self.dec(old);
        }
        *self.per_device.entry(device).or_insert(0) += 1;
    }

    fn remove(&mut self, id: usize) {
        if let Some((_, device)) = self.map.remove(&id) {
            self.dec(device);
        }
    }

    fn dec(&mut self, device: usize) {
        if let Some(n) = self.per_device.get_mut(&device) {
            *n -= 1;
            if *n == 0 {
                self.per_device.remove(&device);
            }
        }
    }
}

fn orphans() -> std::sync::MutexGuard<'static, Option<Orphans>> {
    ORPHANS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The number of `ORPHANS` entries, stored with each change: both happen under `INTERNAL`,
/// so a read under it is exact (`untallied` skips the lock and the lookup when 0).
static ORPHAN_LEN: AtomicUsize = AtomicUsize::new(0);

/// `id` is no longer tallied (the context's last reference on it went): not a candidate.
fn untallied(id: usize) {
    if fastcast::on() && ORPHAN_LEN.load(Ordering::Relaxed) == 0 {
        return;
    }
    if let Some(m) = orphans().as_mut() {
        m.remove(id);
        ORPHAN_LEN.store(m.map.len(), Ordering::Relaxed);
    }
}

/// The count of a `T` by its identity.
///
/// # Safety
/// `id` is a live `T::Outer` (a held slot's reference keeps it).
unsafe fn count_of<T>(id: usize) -> u32
where
    T: ComObjectInner,
    T::Outer: IUnknownImpl,
{
    // SAFETY: per the contract.
    own_count(unsafe { &*(id as *const T::Outer) })
}

/// A weak reference's upgrade through `live`.
pub(super) enum Upgrade<I> {
    Live(I),
    /// Its last reference is being released (or an object since allocated at that
    /// address, until the release clears the mark): not handed out, and not to be
    /// replaced in a cache either (the address may be a new object's).
    Dying,
    Dead,
}

/// Runs `f` under the tally's lock with a liveness check for weak references: `f` gets
/// `upgrade(id, weak)`, the object behind `weak` (`id`: its `bindable_id`, 0 for an object
/// these hooks do not cover) unless its last reference is being released. Keep `f` short
/// (one entry): the lock is every bound object's release path. The strong references `f`
/// returns are dropped by the caller after the lock (a Release may take it).
pub(super) fn live<I: Interface, R>(
    f: impl FnOnce(&dyn Fn(usize, &windows_core::Weak<I>) -> Upgrade<I>) -> R,
) -> R {
    let g = INTERNAL.lock();
    let r = f(&|id, w| {
        if id != 0 && DYING.lock().is_ok_and(|v| v.contains(&id)) {
            return Upgrade::Dying;
        }
        w.upgrade().map_or(Upgrade::Dead, Upgrade::Live)
    });
    drop(g);
    r
}

/// The identity of a bindable object (the tally's key) behind interface pointer `p`, 0
/// for another kind of object. Takes an AddRef and an unhooked Release of it (`object_of`
/// reads the count), outside the tally's lock: the caller holds a reference, so that
/// Release is never the last (the module's invariant).
pub(super) fn bindable_id(p: usize) -> usize {
    if p == 0 { 0 } else { object_id(p).unwrap_or(0) }
}

/// The identity of the object behind interface pointer `p` (0 for null): a bindable
/// object's address without refcount traffic (`object_id`), else its IUnknown pointer.
pub(super) fn identity(p: usize) -> usize {
    if p == 0 {
        return 0;
    }
    if let Some(id) = object_id(p) {
        return id;
    }
    let p = p as *mut c_void;
    // SAFETY: a live interface pointer (the caller holds a reference).
    unsafe { IUnknown::from_raw_borrowed(&p) }
        .and_then(|u| u.cast::<IUnknown>().ok())
        .map_or(0, |u| u.as_raw() as usize)
}

/// The context took (`up`) or gave back a reference on the object behind `p`; returns
/// the object's identity (the tally's key, 0 for null or an object without one).
pub(super) fn context_ref(p: usize, up: bool) -> usize {
    let id = identity(p);
    if id == 0 {
        return 0;
    }
    if let Ok(mut g) = INTERNAL.lock() {
        let m = g.get_or_insert_with(Default::default);
        if up {
            *m.entry(id).or_insert(0) += 1;
        } else if let Some(n) = m.get_mut(&id) {
            *n -= 1;
            if *n == 0 {
                m.remove(&id);
                untallied(id);
            }
        }
    }
    id
}

/// `context_hold` of `i`, returning the context's reference as an owned interface.
pub(super) fn context_hold_of<I: Interface>(i: &I) -> I {
    let p = i.as_raw();
    context_hold(p as usize);
    // SAFETY: `context_hold` took the reference this owns.
    unsafe { I::from_raw(p) }
}

/// An AddRef of the object behind interface pointer `p` (the caller holds a reference).
pub(super) fn add_ref(p: usize) {
    let p = p as *mut c_void;
    // SAFETY: a live interface pointer; the clone (AddRef) is kept.
    std::mem::forget(unsafe { IUnknown::from_raw_borrowed(&p) }.cloned());
}

/// The identity of the object behind `p` (`identity`) and whether it is bindable (its
/// Release hooked: `child_release` reads its tally).
pub(super) fn hold_id(p: usize) -> (usize, bool) {
    match object_id(p) {
        Some(id) => (id, true),
        None => (identity(p), false),
    }
}

/// [`hold_id`] from the cast table's answer for `p` (`hit`, looked up by the caller with
/// the cached casts on; None: as `hold_id`).
pub(super) fn hold_id_hit(p: usize, hit: Option<fastcast::Hit>) -> (usize, bool) {
    match hit {
        Some(h) => match id_of_kind(h.kind, h.outer) {
            Some(id) => (id, true),
            None => (identity(p), false),
        },
        None => hold_id(p),
    }
}

/// The context takes a slot's reference on the object behind `p` (non-null; the caller
/// holds a reference): for a bindable object its AddRef and tally increment in one hold of
/// the tally's lock, so an app Release on another thread (`child_release`, under it) never
/// sees the count up and the tally not yet (it would count the slot's reference as the
/// app's: its last Release reporting 1 and no release decision redone). Other
/// objects (no hooked Release) are AddRef'd outside the lock. Returns the identity.
pub(super) fn context_hold(p: usize) -> usize {
    let (id, bindable) = hold_id(p);
    if !bindable {
        add_ref(p);
        return context_ref(p, true);
    }
    tally_up(std::iter::once((p, id)));
    id
}

/// The original Release of each hooked vtable (`hooked!`'s numbers), then the original AddRef
/// of each `@kept` vtable (its number plus `KEPT_ADD_REF`).
static ORIGS: [AtomicUsize; 80] = [const { AtomicUsize::new(0) }; 80];

/// A `@kept` vtable's AddRef slot in `ORIGS`: its Release slot's number plus this.
const KEPT_ADD_REF: usize = 14;

/// The patched Release of the `K`th vtable (an interface of a `T`).
///
/// For an object the context holds, the check (does the app still have a reference to
/// give back?) and the decrement happen under the tally's lock, so two threads releasing
/// the same object cannot both pass the check (a double free on an over-release) or both
/// fail it (a legitimate release swallowed). Under that lock the original Release never
/// frees: the object keeps at least the context's references. An object the context does
/// not hold is released without the lock (its release may free it, and freeing may
/// release other objects through this hook).
unsafe extern "system" fn child_release<T, const K: usize>(this: *mut c_void) -> u32
where
    T: ComObjectInner + ChildDevice,
    T::Outer: std::any::Any + 'static + IUnknownImpl<Impl = T>,
{
    // SAFETY: the saved original slot.
    let orig = unsafe { std::mem::transmute::<usize, RefFn>(saved_slot(&ORIGS[K])) };
    // SAFETY: called through one of a `T`'s vtables.
    let obj = if fastcast::on() {
        fastcast::object::<T>(this as usize)
    } else {
        // SAFETY: called through one of a `T`'s vtables.
        unsafe { IUnknown::from_raw_borrowed(&this) }.and_then(|u| u.cast_object_ref::<T>().ok())
    };
    let Some(obj) = obj else {
        // SAFETY: the original Release.
        return unsafe { orig(this) };
    };
    if count_word(obj).load(Ordering::Acquire) == 0 {
        // a shell `bury` kept: a Release past the object's last reference
        shell_release::<T>(K, this as usize);
        return 0;
    }
    let id = obj as *const T::Outer as usize;
    let Ok(g) = INTERNAL.lock() else {
        // SAFETY: the original Release.
        return unsafe { orig(this) };
    };
    let held = g.as_ref().and_then(|m| m.get(&id).copied()).unwrap_or(0);
    // keep-alive references of nudges in progress (`KEEPS`): not the app's either, and one
    // an app's over-release took would be given back again by its nudge (a use after free)
    let kept = keeps().iter().filter(|&&k| k == id).count() as u32;
    if held == 0 && kept == 0 {
        if deferred(id) {
            if INTERNAL_RELEASES.with(|c| c.get() > 0) {
                // the batched unbind's own release: the mark goes with its decision, under
                // this lock (a reference a weak upgrade took meanwhile, or an object at the
                // address after the free, is the app's again)
                clear_deferred(id);
            } else if own_count(obj) <= 1 {
                // an over-release: the only reference left is the context's, being given
                // back
                drop(g);
                ignored::<T>(1);
                return 0;
            }
        }
        // Not bound now, but it may be bound, its binder's reference released and unbound
        // on other threads between a check and a decrement made outside the lock: the
        // unbind's "others remain" would count this reference. So the module's rule: the
        // decrement under the lock while others remain, after it only as the last.
        if own_count(obj) > 1 {
            #[cfg(test)]
            super::release_tests::pause_before_untallied_release();
            // SAFETY: the original Release; others remain, nothing is freed under the lock.
            let left = unsafe { orig(this) };
            drop(g);
            return left;
        }
        mark_dying(id);
        drop(g);
        #[cfg(test)]
        super::release_tests::pause_before_last_release();
        // SAFETY: the last reference (count 1 under the lock): its shell kept, else the
        // original Release frees it.
        let left = if unsafe { bury(id as *mut T::Outer) } {
            0
        } else {
            // SAFETY: as above.
            unsafe { orig(this) }
        };
        clear_dying(id);
        return left;
    }
    if own_count(obj) <= held + kept {
        // the app has no reference left to give back
        if held > 0 {
            orphan::<T>(id, obj.get_impl().device_id());
        }
        drop(g);
        ignored::<T>(held + kept);
        return 0;
    }
    // SAFETY: the original Release; the count stays >= `held` + `kept` >= 1, so nothing is
    // freed while the lock is held.
    let left = unsafe { orig(this) };
    let visible = left.saturating_sub(held + kept);
    if visible == 0 && held > 0 {
        // only the context (and nudges) keep it now: a candidate for the release decisions
        orphan::<T>(id, obj.get_impl().device_id());
    }
    // The app's last reference of an object the context still binds: the device may have
    // declined its own last release because this object's device reference was visible;
    // that decision is made again now (`nudge_device`). Not for the context's own releases
    // (unbinding) nor inside a nudge, nor for an object no longer bound (a nudge in
    // progress keeps it; its device reference goes when it is freed). A reference of our
    // own (not through a hooked slot) keeps the object while the lock is let go: another
    // thread's unbind could free it.
    let nudge = visible == 0
        && held > 0
        && INTERNAL_RELEASES.with(|c| c.get() == 0)
        && !NUDGING.with(|c| c.get());
    if nudge {
        obj.AddRef();
        keeps().push(id);
    }
    drop(g);
    if nudge {
        let p = obj as *const T::Outer as *mut T::Outer;
        // the device from the object's field: a cast to ID3D11DeviceChild (QueryInterface)
        // would AddRef the object outside the tally's lock, and a decision on another thread
        // meanwhile would count that reference as the app's, so the object's device
        // reference as visible (a device Release reporting one too many: 3 > 2 in
        // device_and_bound_buffers_released_concurrently)
        nudge_device(obj.get_impl().child_device(), || {
            #[cfg(test)]
            super::release_tests::pause_before_give_back();
            // Gives back the reference taken above, before the device decides (it would
            // count as the app's), under the module's rule: under the tally's lock while
            // others remain (an unbind on another thread checks and decrements under it),
            // after the lock when it is the last one (the context let the object go
            // meanwhile: this frees it).
            // SAFETY: our reference keeps the object until this Release.
            let o = unsafe { &*p };
            let g = INTERNAL.lock();
            // the entry goes with the reference, under the same lock (`KEEPS`)
            remove_keep(p as usize);
            if let Ok(g) = g {
                if own_count(o) > 1 {
                    // SAFETY: our reference; others remain, nothing is freed under the lock.
                    let left = unsafe { T::Outer::Release(p) };
                    debug_assert!(left >= 1, "a bindable object freed under the tally's lock");
                    return;
                }
                mark_dying(p as usize);
                // the last reference goes after the lock, marked deferred until then as the
                // context's give-back is (`release_context_refs`): an app Release past its
                // count on another thread in that window is ignored instead of freeing the
                // object before this release frees it again
                if !old_give_back() {
                    mark_deferred(p as usize);
                }
                drop(g);
            }
            #[cfg(test)]
            super::release_tests::pause_before_nudge_last_give_back();
            // SAFETY: our reference, the last one (count 1 under the lock). Not through a hooked
            // slot (`child_release` would not see it as ours), so the marks go after it here.
            if !unsafe { bury(p) } {
                // SAFETY: as above.
                unsafe { T::Outer::Release(p) };
            }
            clear_deferred(p as usize);
            clear_dying(p as usize);
        });
    }
    visible
}

/// The patched AddRef of the `K`th `ORIGS` slot (an interface of a `@kept` resource kind,
/// hooked only while `view_refs_on`): the count it reports is the app's, as its
/// Release reports it (the views' and swap chain slots' hidden references are not in it, as
/// Windows reports a resource's count without its views' internal references). Read under
/// the tally's lock after the increment, never waiting for it: the context's own AddRef runs
/// under it (`tally_up`), and while another thread holds it the raw count is reported (a
/// reference of ours may show, as may a nudge's passing keep-alive one).
unsafe extern "system" fn child_add_ref<T, const K: usize>(this: *mut c_void) -> u32
where
    T: ComObjectInner,
    T::Outer: std::any::Any + 'static + IUnknownImpl<Impl = T>,
{
    // SAFETY: the saved original slot.
    let orig = unsafe { std::mem::transmute::<usize, RefFn>(saved_slot(&ORIGS[K])) };
    // SAFETY: the original AddRef.
    let n = unsafe { orig(this) };
    let obj = if fastcast::on() {
        fastcast::object::<T>(this as usize)
    } else {
        // SAFETY: called through one of a `T`'s vtables, which holds a reference now.
        unsafe { IUnknown::from_raw_borrowed(&this) }.and_then(|u| u.cast_object_ref::<T>().ok())
    };
    let Some(obj) = obj else { return n };
    let id = obj as *const T::Outer as usize;
    let hidden = INTERNAL
        .try_lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(|m| m.get(&id).copied()))
        .unwrap_or(0);
    n.saturating_sub(hidden).max(1)
}

/// Releases past the app's references that `child_release` ignored (the object kept by
/// references the app does not see, as Windows keeps it). Saturates at `u32::MAX`. It only
/// feeds the log: an ignored Release never reaches the object's own Release, so the app can
/// drive it as far as it likes without moving any count that frees.
static IGNORED: AtomicU32 = AtomicU32::new(0);

/// Counts an ignored Release of a `T` and logs it, so a run shows whether an app releases
/// past its count (FFXV on a texture its views keep). The count is the
/// app's to drive, so the log is bounded: the first 8 with their callers, then one summary
/// line at each power of two from 16 (at most 36 lines a process), none once it saturates.
#[cold]
fn ignored<T>(kept_by: u32) {
    crate::stats::COUNTS.over_releases.bump();
    if !view_refs_on() {
        return;
    }
    let mut n = IGNORED.load(Ordering::Relaxed);
    loop {
        if n == u32::MAX {
            return;
        }
        match IGNORED.compare_exchange_weak(n, n + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(v) => n = v,
        }
    }
    let ty = std::any::type_name::<T>();
    let ty = ty.rsplit("::").next().unwrap_or(ty);
    if n >= 8 {
        if (n + 1).is_power_of_two() {
            super::log_line(&format!(
                "refs: {} Releases past the app's references ignored so far (the latest on {ty}, kept by {kept_by})",
                n + 1
            ));
        }
        return;
    }
    // the callers' raw addresses and the executable's base, so each offset in the main
    // module is `ip - exe`: no module lookup on the app's thread (it takes the loader lock,
    // and the app may hold its own locks here)
    let frames = super::diag::ips_line(&super::diag::capture(1));
    super::log_line(&format!(
        "refs: Release past the app's references ignored on {ty} (kept by {kept_by}; {} so far) on thread {:04x}; frames: {frames}; exe@{:#x}",
        n + 1,
        crate::stall::tid(),
        super::diag::exe_base()
    ));
}

/// The count word of a COM object of ours. windows-implement 0.60's outer struct is
/// `#[repr(C)]` and ends with `this` (the object) and `count` (a `WeakRefCount`: one
/// `AtomicIsize`, the count, or a weak-reference tear-off's encoded address when negative);
/// `count_word_follows_the_object` checks it for the hooked kinds.
pub(super) fn count_word<O: IUnknownImpl>(o: &O) -> &AtomicIsize {
    let end = o.get_impl() as *const O::Impl as usize + std::mem::size_of::<O::Impl>();
    let at = end.next_multiple_of(std::mem::align_of::<AtomicIsize>());
    debug_assert!(
        at + std::mem::size_of::<AtomicIsize>()
            <= o as *const O as usize + std::mem::size_of::<O>()
    );
    // SAFETY: the struct's last field, inside the object (above).
    unsafe { &*(at as *const AtomicIsize) }
}

/// The shells `bury` keeps, oldest first, with their bytes; past `GRAVE_BYTES` the oldest is
/// freed (a Release on it after that reaches freed memory, as every one did before).
struct Graves {
    /// Each shell's address, bytes and the free of its type.
    fifo: std::collections::VecDeque<Grave>,
    ids: crate::fasthash::FastSet<usize>,
    bytes: usize,
}

type Grave = (usize, usize, unsafe fn(usize));

static GRAVES: Mutex<Option<Graves>> = Mutex::new(None);

/// About 10k texture shells.
const GRAVE_BYTES: usize = 8 << 20;

/// The last reference of the object at `p` goes. Windows defers a D3D11 object's destruction
/// past its last Release (ID3D11DeviceContext::Flush, "Deferred Destruction"), and Wine frees
/// its d3d11 object only when wined3d lets go of it (later, on its command stream thread):
/// either way a Release past the count lands on live memory and returns a count. Here the
/// object's contents are dropped now and its COM shell (vtables and count, at 0) is kept, so
/// such a Release finds a count of 0 (`shell_release`) instead of freed memory: windows-core
/// panicked on that ("Object has been over-released.", a fail-fast c0000409 that killed
/// FFXV). False, with nothing done, when the count is not 1, a weak reference's
/// tear-off holds it or `VMMATE_D3D_BURY=0`: the caller frees the object as before. Only
/// Release (and AddRef or an IUnknown QueryInterface, which take the shell again) is safe on a
/// shell: every other method would read dropped contents, as it read freed memory before.
///
/// # Safety
/// `p` is a live object of ours and the caller holds its last reference.
unsafe fn bury<O: IUnknownImpl + 'static>(p: *mut O) -> bool {
    if !bury_on() {
        return false;
    }
    // SAFETY: live per the contract.
    let w = count_word(unsafe { &*p });
    let id = p as usize;
    {
        // the count's last step and the id's mark in one hold: a stale AddRef and Release on
        // another thread while the contents drop below finds the mark (no second drop)
        let mut g = GRAVES.lock().unwrap_or_else(|e| e.into_inner());
        let g = g.get_or_insert_with(|| Graves {
            fifo: Default::default(),
            ids: Default::default(),
            bytes: 0,
        });
        if g.ids.contains(&id) {
            // a shell taken again (an AddRef or QueryInterface on a released object) and
            // given back: its contents went already, and its Release must not free it
            let mut n = w.load(Ordering::Acquire);
            while n > 0 {
                match w.compare_exchange(n, n - 1, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => break,
                    Err(v) => n = v,
                }
            }
            return true;
        }
        if w.compare_exchange(1, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        g.ids.insert(id);
    }
    #[cfg(test)]
    super::overrelease_tests::pause_in_bury();
    // SAFETY: count 0 and marked ours: the contents are dropped once, as the Box's drop would
    // drop them (the outer struct's other fields need no drop). Not under `GRAVES`: the drop
    // releases other objects, which may come here.
    unsafe { std::ptr::drop_in_place((*p).get_impl_mut()) };
    unsafe fn free<O>(p: usize) {
        // SAFETY: a shell `bury` kept: Box's allocation of an `O`, its contents dropped.
        unsafe { std::alloc::dealloc(p as *mut u8, std::alloc::Layout::new::<O>()) }
    }
    // queued only now: eviction never frees a shell whose contents are still dropping
    let mut g = GRAVES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(g) = g.as_mut() else { return true };
    g.fifo.push_back((id, std::mem::size_of::<O>(), free::<O>));
    g.bytes += std::mem::size_of::<O>();
    while g.bytes > GRAVE_BYTES
        && let Some((old, n, free)) = g.fifo.pop_front()
    {
        g.ids.remove(&old);
        g.bytes -= n;
        // SAFETY: a shell kept here, given up once.
        unsafe { free(old) };
    }
    true
}

static BURY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `bury` keeps the shells (on by default; `VMMATE_D3D_BURY=0`, spaces trimmed, frees an object
/// with its last Release as before, and logs one line; read once).
fn bury_on() -> bool {
    match BURY.load(Ordering::Relaxed) {
        0 => {
            let v = !std::env::var("VMMATE_D3D_BURY").is_ok_and(|v| v.trim() == "0");
            BURY.store(if v { 2 } else { 1 }, Ordering::Relaxed);
            if !v {
                super::log_line(
                    "refs: VMMATE_D3D_BURY=0: objects are freed with their last Release (no shells)",
                );
            }
            v
        }
        m => m == 2,
    }
}

/// How many times the shell of `id` is queued (tests: once, never twice).
#[cfg(test)]
pub(super) fn queued(id: usize) -> usize {
    GRAVES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or(0, |g| g.fifo.iter().filter(|e| e.0 == id).count())
}

/// Frees every kept shell (tests: a double free shows in the heap's check after it).
#[cfg(test)]
pub(super) fn free_graves_for_test() {
    let mut g = GRAVES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(g) = g.as_mut() {
        g.ids.clear();
        g.bytes = 0;
        for (p, _, free) in g.fifo.drain(..) {
            // SAFETY: a shell kept here, given up once.
            unsafe { free(p) };
        }
    }
}

/// Whether the object at `id` is a kept shell (tests).
#[cfg(test)]
pub(super) fn buried(id: usize) -> bool {
    GRAVES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|g| g.ids.contains(&id))
}

/// A Release on a shell `bury` kept (through ORIGS slot `k`, interface pointer `this`):
/// ignored, counted on the stats line (`over_releases`), the first one in a process logged
/// with its callers.
#[cold]
fn shell_release<T>(k: usize, this: usize) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    crate::stats::COUNTS.over_releases.bump();
    if LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    let ty = std::any::type_name::<T>();
    let ty = ty.rsplit("::").next().unwrap_or(ty);
    let frames = super::diag::ips_line(&super::diag::capture(1));
    super::log_line(&format!(
        "refs: Release past the last reference of a {ty} through {} {this:#x} ignored (its shell is kept; more count as over_releases on the stats line) on thread {:04x}; frames: {frames}; exe@{:#x}",
        slot_name(k),
        crate::stall::tid(),
        super::diag::exe_base()
    ));
}

/// A bindable object's device, read from the object (`device` field): no reference taken on
/// the object itself.
pub(super) trait ChildDevice {
    fn child_device(&self) -> ID3D11Device;
    /// The device object's address (a `Device_Impl`), no reference taken: a candidate's
    /// device for `kept_of_device`.
    fn device_id(&self) -> usize;
}

/// Records tallied object `id` (a `T` of device `device`) as a candidate of
/// `kept_of_device` (`ORPHANS`). Under the tally's lock.
fn orphan<T>(id: usize, device: usize)
where
    T: ComObjectInner,
    T::Outer: IUnknownImpl,
{
    let mut g = orphans();
    let m = g.get_or_insert_with(Default::default);
    m.insert(id, count_of::<T> as CountFn, device);
    ORPHAN_LEN.store(m.map.len(), Ordering::Relaxed);
}

thread_local! {
    /// Releases the context makes of its own references (unbinding, its own release): an
    /// object's app-visible count is not the app's doing there.
    static INTERNAL_RELEASES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Inside `nudge_device` (its own releases do not nudge again).
    static NUDGING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f`, the context giving back references it held (no device nudges).
pub(super) fn internal_release<R>(f: impl FnOnce() -> R) -> R {
    struct Scope;
    impl Drop for Scope {
        fn drop(&mut self) {
            INTERNAL_RELEASES.with(|c| c.set(c.get() - 1));
        }
    }
    INTERNAL_RELEASES.with(|c| c.set(c.get() + 1));
    let _scope = Scope;
    f()
}

/// The device's release decision made again: `device`, a reference to it read from the
/// bound object's own field (`ChildDevice`), given back through the device's
/// hooked Release, which frees the context (and with it the objects only it kept, and the
/// device) when the app holds nothing any more.
/// `give_back` releases the caller's own reference on the object once the device
/// reference is taken (and before the decision, which would count it as the app's).
///
/// Rules this relies on (and every release decision with it):
/// - Never drop a temporary reference to a bound object while holding the device's context
///   lock or any of the context's locks from its state object's on (the recorder's, the
///   render targets', the predicate's, the parked states'): a Release may decide, and
///   deciding takes the device's context lock, then the state object's (before the
///   recorder's in the lock order) and the others. Never hold one past a decision another
///   thread may make either: each would count as the app's. `hidden_refs` reads counts
///   under the tally's lock with no reference outliving it; this nudge gives its object
///   reference back before its decision.
/// - A device reference held outside the device's context lock (GetDevice here) may make
///   a concurrent decision decline; the holder ends with a decision of its own under the
///   lock (precheck or hooked Release), so the last decision is exact.
/// - An app's over-release (more Releases than references) of a bound object while this
///   nudge keeps it is the app's bug, of the class `child_release` ignores: the keep-alive
///   reference is recorded (`KEEPS`) under the tally's lock with the AddRef, so that check
///   counts it with the context's and the over-release is ignored instead of consuming it
///   (which left the slot holding an object the give-back then freed: a later unbind
///   released freed memory; unguarded before 2026-10-26).
fn nudge_device(device: ID3D11Device, give_back: impl FnOnce()) {
    struct Nudging;
    impl Drop for Nudging {
        fn drop(&mut self) {
            NUDGING.with(|c| c.set(false));
        }
    }
    NUDGING.with(|c| c.set(true));
    let _n = Nudging;
    let device = Some(device);
    // the object is not used past this point
    give_back();
    #[cfg(test)]
    super::release_tests::pause_in_nudge();
    let Some(device) = device else {
        return;
    };
    // Cheap and exact first: the device's references the app does not see are at most the
    // context's and one per object the context keeps; with more than that (the usual case:
    // every live resource holds one) the app still sees some, and the decision cannot
    // change, so our reference goes back without it. Under the device's context lock, like
    // every release decision: outside it, another release deciding meanwhile and this check
    // could each count the other's own reference as the app's and both decline (a leak).
    // Our GetDevice reference, still held, may make a decision made meanwhile decline; this
    // nudge always ends with one of its own under the lock, so the last one is exact.
    if let Some(dp) = device
        .cast_object_ref::<Device>()
        .ok()
        .map(|d| d as *const Device_Impl)
    {
        // SAFETY: our GetDevice reference keeps the device (given back below only while
        // others remain).
        let d = unsafe { &*dp };
        let guard = d.context.lock().unwrap_or_else(|e| e.into_inner());
        let raw = own_count(d).saturating_sub(1);
        let tallied = INTERNAL
            .lock()
            .ok()
            .map_or(usize::MAX, |g| g.as_ref().map_or(0, |m| m.len()));
        if raw as usize > 1 + tallied {
            let p = dp as *mut Device_Impl;
            std::mem::forget(device);
            // SAFETY: gives back the reference GetDevice took (not the last: `raw` > 1).
            unsafe { Device_Impl::Release(p) };
            drop(guard);
            return;
        }
        drop(guard);
    }
    // the hooked Release: the full decision (under the lock)
    drop(device);
}

/// Offset of Release in every COM vtable (QueryInterface, AddRef, Release).
const RELEASE: usize = 2 * std::mem::size_of::<usize>();
/// Offset of AddRef.
const ADD_REF: usize = std::mem::size_of::<usize>();

/// Patches `I`'s vtable of `obj`: each (slot offset, new function, `ORIGS` index).
fn patch<I: Interface>(obj: &IUnknown, slots: &[(usize, usize, usize)]) {
    let slots: Vec<(usize, usize, &AtomicUsize)> = slots
        .iter()
        .map(|&(off, new, k)| (off, new, &ORIGS[k]))
        .collect();
    if let Ok(i) = obj.cast::<I>() {
        patch_slots(i.as_raw(), &slots);
    } else if I::IID == IDXGIKeyedMutex::IID
        && let Ok(t) = obj.cast_object_ref::<Texture2D>()
    {
        // a texture's keyed mutex answers QueryInterface on keyed textures only
        // (`shared::tex_qi`); its vtable is the class's whichever texture comes first
        let km: windows_core::InterfaceRef<'_, IDXGIKeyedMutex> = t.as_interface_ref();
        patch_slots(km.as_raw(), &slots);
    }
}

macro_rules! hooked {
    (
        $($t:ident: $($k:literal $i:ident),+;)*
        @kept $($rt:ident: $($rk:literal $ri:ident),+;)*
    ) => {
        /// The kinds the context binds (`on_bind` patches them).
        const BIND_TYPES: usize = [$(stringify!($t)),*].len();
        const TYPES: usize = BIND_TYPES + [$(stringify!($rt)),*].len();
        static PATCHED: [AtomicBool; TYPES] = [const { AtomicBool::new(false) }; TYPES];
        /// Bindable kinds patched (`on_bind` returns at once once all are).
        static DONE: AtomicU32 = AtomicU32::new(0);

        /// Patches the Release slots of the type of the object behind `p` (once per type),
        /// any hooked kind: before a view or a swap chain first keeps one of its resource
        /// objects with a hidden reference (`Kept`). Not on a bind path.
        fn on_keep(p: usize) {
            let pp = p as *mut c_void;
            // SAFETY: a live interface pointer the caller holds.
            let Some(u) = (unsafe { IUnknown::from_raw_borrowed(&pp) }) else {
                return;
            };
            let mut n = BIND_TYPES;
            $(
                if u.cast_object_ref::<$rt>().is_ok() {
                    if !PATCHED[n].load(Ordering::Acquire) {
                        $( patch::<$ri>(u, &[
                            (RELEASE, child_release::<$rt, $rk> as *const () as usize, $rk),
                            (
                                ADD_REF,
                                child_add_ref::<$rt, { $rk + KEPT_ADD_REF }> as *const () as usize,
                                $rk + KEPT_ADD_REF,
                            ),
                        ]); )+
                        PATCHED[n].store(true, Ordering::Release);
                    }
                    return;
                }
                n += 1;
            )*
            let _ = n;
            // not a texture: a buffer, a bindable kind
            on_bind(p);
        }

        /// Patches the Release slots of the type of the object behind `p` (once per type),
        /// before the context first holds one of its objects.
        pub(super) fn on_bind(p: usize) {
            on_bind_hit(p, None);
        }

        /// [`on_bind`] with the cast table's answer for `p` already looked up (`hit`; None:
        /// looked up here).
        pub(super) fn on_bind_hit(p: usize, hit: Option<fastcast::Hit>) {
            if p == 0 || DONE.load(Ordering::Acquire) as usize == BIND_TYPES {
                return;
            }
            let pp = p as *mut c_void;
            // SAFETY: a live interface pointer the app passed.
            let Some(u) = (unsafe { IUnknown::from_raw_borrowed(&pp) }) else {
                return;
            };
            if fastcast::on() {
                // one cast (from the table after the first) instead of one per kind not
                // patched yet: the kinds an app never binds keep `DONE` below `TYPES`
                let kind = match hit.or_else(|| fastcast::lookup(p)) {
                    Some(h) => h.kind,
                    None => fastcast::any_slow(p).map_or(0, |a| kind_of(a.type_id())),
                };
                if kind == 0 || PATCHED[kind as usize - 1].load(Ordering::Acquire) {
                    return;
                }
            }
            let mut n = 0usize;
            $(
                if !PATCHED[n].load(Ordering::Acquire) && u.cast_object_ref::<$t>().is_ok() {
                    $( patch::<$i>(u, &[(RELEASE, child_release::<$t, $k> as *const () as usize, $k)]); )+
                    // a thread that sees the flag (Acquire) sees the patched slots
                    if !PATCHED[n].swap(true, Ordering::AcqRel) {
                        DONE.fetch_add(1, Ordering::Release);
                    }
                    return;
                }
                n += 1;
            )*
            let _ = n;
        }

        hooked!(@kinds $($t,)* $($rt,)*);

        /// The interface of `ORIGS` Release slot `k` (`shell_release`'s line).
        fn slot_name(k: usize) -> &'static str {
            match k {
                $($($k => stringify!($i),)+)*
                $($($rk => stringify!($ri),)+)*
                _ => "?",
            }
        }

        /// A kind the tally counts: every bindable kind, and a `@kept` (resource) kind once
        /// `on_keep` hooked its Release, which only `view_refs_on` does. Off, a
        /// texture is not ours to count, as on main (no identity, no dying-list check).
        #[inline]
        fn kind_counted(kind: u8) -> bool {
            kind as usize <= BIND_TYPES
                || PATCHED
                    .get(kind as usize - 1)
                    .is_some_and(|p| p.load(Ordering::Acquire))
        }

        /// Some `@kept` kind is hooked in this process (tests: the switch-off test runs where
        /// none is).
        #[cfg(test)]
        pub(super) fn kept_kinds_hooked() -> bool {
            PATCHED[BIND_TYPES..].iter().any(|p| p.load(Ordering::Acquire))
        }

        /// The identity of a bindable object of a kind `fastcast` knows (no count read).
        fn id_of_kind(kind: u8, outer: usize) -> Option<usize> {
            (kind != 0 && kind as usize <= TYPES && kind_counted(kind)).then_some(outer)
        }
    };
    (@kinds $($a:ident,)*) => {
        /// The bindable object behind interface pointer `p`: its identity (the object's
        /// address, as the tally keys it), its count and an unhooked Release of it, from one
        /// dynamic cast (`cast_to_any`: no reference taken) and a type-id match; no
        /// refcount traffic through a hooked slot. None for another kind of object.
        fn object_of(p: usize) -> Option<Obj> {
            if fastcast::on() {
                let (kind, outer) = match fastcast::lookup(p) {
                    Some(h) => (h.kind, h.outer),
                    None => {
                        let a = fastcast::any_slow(p)?;
                        (kind_of(a.type_id()), a as *const dyn std::any::Any as *const c_void as usize)
                    }
                };
                return of_kind(kind, outer);
            }
            let pp = p as *mut c_void;
            // SAFETY: a live interface pointer (the caller holds it, or a locked slot does).
            let u = unsafe { IUnknown::from_raw_borrowed(&pp) }?;
            // any `#[implement]` type parameter: the object answers with its own `&dyn Any`
            let any = u.cast_to_any::<Buffer>().ok()?;
            let mut kind = 0u8;
            $(
                kind += 1;
                if let Some(o) = any.downcast_ref::<<$a as ComObjectInner>::Outer>() {
                    if !kind_counted(kind) {
                        return None;
                    }
                    unsafe fn release(o: usize) -> u32 {
                        // SAFETY: the caller's reference on this object (of this type).
                        unsafe {
                            <<$a as ComObjectInner>::Outer as IUnknownImpl>::Release(
                                o as *mut <$a as ComObjectInner>::Outer,
                            )
                        }
                    }
                    return Some(Obj {
                        id: o as *const _ as usize,
                        count: own_count(o),
                        release,
                    });
                }
            )*
            None
        }

        /// The bindable kind of an object type: its 1-based place in this list, 0 for
        /// another type (`fastcast` records it with each vtable).
        pub(super) fn kind_of(tid: std::any::TypeId) -> u8 {
            let mut n = 0u8;
            $(
                n += 1;
                if tid == std::any::TypeId::of::<<$a as ComObjectInner>::Outer>() {
                    return n;
                }
            )*
            0
        }

        /// `object_of` for an object whose kind and address `fastcast` knows.
        fn of_kind(kind: u8, outer: usize) -> Option<Obj> {
            if !kind_counted(kind) {
                return None;
            }
            let mut n = 0u8;
            $(
                n += 1;
                if kind == n {
                    unsafe fn release(o: usize) -> u32 {
                        // SAFETY: the caller's reference on this object (of this type).
                        unsafe {
                            <<$a as ComObjectInner>::Outer as IUnknownImpl>::Release(
                                o as *mut <$a as ComObjectInner>::Outer,
                            )
                        }
                    }
                    // SAFETY: `outer` is a live object of this kind (the caller's pointer).
                    let o = unsafe { &*(outer as *const <$a as ComObjectInner>::Outer) };
                    return Some(Obj {
                        id: outer,
                        count: own_count(o),
                        release,
                    });
                }
            )*
            None
        }

    };
}

/// A bindable object resolved without refcount traffic (`object_of`).
struct Obj {
    id: usize,
    count: u32,
    /// The object's own (unhooked) Release of a reference on object `id`.
    release: unsafe fn(usize) -> u32,
}

/// The identity of a bindable object without refcount traffic (`object_of`).
fn object_id(p: usize) -> Option<usize> {
    if fastcast::on()
        && let Some(h) = fastcast::lookup(p)
    {
        return id_of_kind(h.kind, h.outer);
    }
    object_of(p).map(|o| o.id)
}

/// The context gives back its reference on the object behind `p` (a slot's), as
/// `release_context_refs` gives back a batch's: the tally's decrement and the count's in one
/// hold of the tally's lock while the object keeps other references, so an app Release on
/// another thread never sees one done without the other (it would report 1 for its last
/// reference: the decrement done, the count not yet). The context's last reference of an
/// object (its last reference of all) goes after the lock, marked deferred until then, so an
/// app Release past its count in that window is ignored instead of freeing the object
/// before this release frees it again (one give-back path for single and batched releases;
/// before 2026-11-13 this one had no mark: a double free).
pub(super) fn release_context_ref(p: usize) {
    release_context_refs(std::iter::once(p));
}

/// Tests: the last-reference give-back without its deferred mark (this module before
/// 2026-11-13 for a single reference, and earlier for a batch), for the red runs that
/// show the double free it lets through (`VMMATE_REFS_TEST_OLD_GIVE_BACK=1`, set only in a
/// child test process).
#[cfg(test)]
pub(super) fn old_give_back() -> bool {
    static OLD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OLD.get_or_init(|| std::env::var_os("VMMATE_REFS_TEST_OLD_GIVE_BACK").is_some())
}

#[cfg(not(test))]
#[inline(always)]
fn old_give_back() -> bool {
    false
}

/// 0: not read yet; 1: off; 2: on.
static BATCH: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// A bind call's tally changes in one hold of the tally's lock each way
/// (`VMMATE_D3D_TALLY_BATCH=1`, read once; docs/designs/i686-glue.md, block 2).
#[inline]
pub(super) fn batch_on() -> bool {
    #[cfg(test)]
    if BATCH_OVERRIDDEN.load(Ordering::Relaxed)
        && let Some(v) = BATCH_OVERRIDE.with(|c| c.get())
    {
        return v;
    }
    match BATCH.load(Ordering::Relaxed) {
        0 => {
            let v = crate::allon::on("VMMATE_D3D_TALLY_BATCH");
            BATCH.store(if v { 2 } else { 1 }, Ordering::Relaxed);
            v
        }
        m => m == 2,
    }
}

#[cfg(test)]
thread_local! {
    /// This test thread's setting (None: the process's).
    static BATCH_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Tests run both ways in one process: the calling thread's setting only (None: the
/// process's again).
#[cfg(test)]
pub(super) fn set_batch_for_test(on: Option<bool>) {
    BATCH_OVERRIDDEN.store(true, Ordering::Relaxed);
    BATCH_OVERRIDE.with(|c| c.set(on));
}

/// Some test set a thread's override (until then `batch_on` reads no thread-local).
#[cfg(test)]
static BATCH_OVERRIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 0: not read yet; 1: off; 2: on.
static VIEW_REFS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Views and D3D11 swap chains keep their resource object with a reference the app does not
/// see, as Windows does (on by default; `VMMATE_D3D11_VIEW_REFS=0`, spaces
/// trimmed, turns it off and logs one line; read once; docs/designs/d3d11-view-refs.md). Off: views keep the data and a weak
/// object, and a swap chain's buffers a reference the app sees.
#[inline]
pub(super) fn view_refs_on() -> bool {
    #[cfg(test)]
    if VIEW_REFS_OVERRIDDEN.load(Ordering::Relaxed)
        && let Some(v) = VIEW_REFS_OVERRIDE.with(|c| c.get())
    {
        return v;
    }
    match VIEW_REFS.load(Ordering::Relaxed) {
        0 => {
            let v = !std::env::var("VMMATE_D3D11_VIEW_REFS").is_ok_and(|v| v.trim() == "0");
            VIEW_REFS.store(if v { 2 } else { 1 }, Ordering::Relaxed);
            if !v {
                // an A/B arm's log proves its mode
                super::log_line(
                    "refs: VMMATE_D3D11_VIEW_REFS=0: views keep their resource object only weakly",
                );
            }
            v
        }
        m => m == 2,
    }
}

#[cfg(test)]
thread_local! {
    /// This test thread's setting (None: the process's).
    static VIEW_REFS_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Tests run both ways in one process: the calling thread's setting only (None: the
/// process's again).
#[cfg(test)]
pub(super) fn set_view_refs_for_test(on: Option<bool>) {
    VIEW_REFS_OVERRIDDEN.store(true, Ordering::Relaxed);
    VIEW_REFS_OVERRIDE.with(|c| c.set(on));
}

/// Some test set a thread's override (until then `view_refs_on` reads no thread-local).
#[cfg(test)]
static VIEW_REFS_OVERRIDDEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 0: not read yet; 1: off; 2: on.
static LIST_REFS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Deferred contexts and their command lists keep each object their operations capture with
/// a reference the app does not see (`ListHolds`; `VMMATE_D3D11_LIST_REFS=1`, read once;
/// docs/designs/d3d11-view-refs.md, "Command lists"). Off: only the operations' own
/// references, which the app's count includes, as on main.
#[inline]
pub(super) fn list_refs_on() -> bool {
    #[cfg(test)]
    if LIST_REFS_OVERRIDDEN.load(Ordering::Relaxed)
        && let Some(v) = LIST_REFS_OVERRIDE.with(|c| c.get())
    {
        return v;
    }
    match LIST_REFS.load(Ordering::Relaxed) {
        0 => {
            let v = crate::allon::on("VMMATE_D3D11_LIST_REFS");
            LIST_REFS.store(if v { 2 } else { 1 }, Ordering::Relaxed);
            v
        }
        m => m == 2,
    }
}

#[cfg(test)]
thread_local! {
    /// This test thread's setting (None: the process's).
    static LIST_REFS_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Tests run both ways in one process: the calling thread's setting only (None: the
/// process's again).
#[cfg(test)]
pub(super) fn set_list_refs_for_test(on: Option<bool>) {
    LIST_REFS_OVERRIDDEN.store(true, Ordering::Relaxed);
    LIST_REFS_OVERRIDE.with(|c| c.set(on));
}

/// Some test set a thread's override (until then `list_refs_on` reads no thread-local).
#[cfg(test)]
static LIST_REFS_OVERRIDDEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// A deferred context's, then its command list's, references the app does not see
/// (`list_refs_on`): one tallied reference per interface pointer its operations capture,
/// taken when the first operation capturing it is recorded and given back with the list
/// (`release_context_refs`: one hold of the tally's lock, a last reference marked deferred).
/// An app Release past its count while only the list keeps an object is then ignored, as for
/// a bound one, where it freed the object under the list (replay or the list's release then
/// reached freed memory). The operations keep their own references (the app's count includes
/// them, as on main); those go first (the field order of `Ops` and `DeferredState`).
#[derive(Default)]
pub(super) struct ListHolds(crate::fasthash::FastMap<usize, bool>);

impl ListHolds {
    /// Holds each pointer of `ps` this list does not hold yet (one hold of the tally's lock for
    /// the new ones). An object whose Release is not ours to count (a query, a command list)
    /// gets none: a plain extra reference would only move an over-release's double free to the
    /// list's release; it is remembered, so its casts run once per list.
    pub(super) fn add(&mut self, ps: impl Iterator<Item = usize>) {
        let mut new: Few<(usize, usize)> = Few::default();
        for p in ps {
            if p == 0 || self.0.contains_key(&p) {
                continue;
            }
            // the type's Release slots before its first tallied reference
            on_keep(p);
            let id = object_id(p);
            self.0.insert(p, id.is_some());
            if let Some(id) = id {
                new.push((p, id));
            }
        }
        if !new.is_empty() {
            tally_up(new.iter());
        }
    }
}

impl Drop for ListHolds {
    fn drop(&mut self) {
        let held: Vec<usize> = self.0.iter().filter(|e| *e.1).map(|e| *e.0).collect();
        if !held.is_empty() {
            release_context_refs(held);
        }
    }
}

/// A temporary reference of ours on an object that may be hooked: its Release is not the
/// app's, so it never redoes the device's release decision (`internal_release`; a Present's
/// back buffer once the app let go of it would otherwise nudge the device every frame).
pub(super) struct Ours<I: Interface>(Option<I>);

impl<I: Interface> Ours<I> {
    pub(super) fn new(i: I) -> Self {
        Ours(Some(i))
    }
}

impl<I: Interface> std::ops::Deref for Ours<I> {
    type Target = I;
    fn deref(&self) -> &I {
        self.0.as_ref().expect("taken only by drop")
    }
}

impl<I: Interface> Drop for Ours<I> {
    fn drop(&mut self) {
        if let Some(i) = self.0.take() {
            internal_release(|| drop(i));
        }
    }
}

/// A reference of ours on one of our resource objects (a view's, a swap chain buffer slot's).
/// Hidden (`VMMATE_D3D11_VIEW_REFS`): tallied like the context's references, so the object's
/// Release reports the app's count and ignores a Release past it, and the device's decision
/// counts the object's device reference as not the app's while only such references keep
/// it. Otherwise a plain reference.
pub(super) struct Kept<I: Interface> {
    i: std::mem::ManuallyDrop<I>,
    hidden: bool,
}

impl<I: Interface> Kept<I> {
    /// A reference on `i` (the caller holds one).
    pub(super) fn new(i: &I, hidden: bool) -> Self {
        let i = if hidden {
            // the type's Release slots before its first tallied reference
            on_keep(i.as_raw() as usize);
            context_hold_of(i)
        } else {
            i.clone()
        };
        Kept {
            i: std::mem::ManuallyDrop::new(i),
            hidden,
        }
    }

    pub(super) fn get(&self) -> &I {
        &self.i
    }

    pub(super) fn hidden(&self) -> bool {
        self.hidden
    }
}

impl<I: Interface> Drop for Kept<I> {
    fn drop(&mut self) {
        // SAFETY: taken once, here.
        let i = unsafe { std::mem::ManuallyDrop::take(&mut self.i) };
        if self.hidden {
            // the tally's decrement and the count's together; the last reference is given
            // back after the tally's lock (it frees the object), marked deferred there, so an
            // app Release past its count on another thread in that window is ignored instead
            // of freeing the object first
            release_context_ref(i.into_raw() as usize);
        }
    }
}

/// A few pointers or identities, inline up to 8 (a bind call changes a few slots; 128
/// views at most).
#[derive(Default)]
pub(super) struct Few<T = usize> {
    a: [T; 8],
    n: usize,
    more: Vec<T>,
}

impl<T: Copy> Few<T> {
    pub(super) fn push(&mut self, v: T) {
        if self.n < self.a.len() {
            self.a[self.n] = v;
            self.n += 1;
        } else {
            self.more.push(v);
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub(super) fn iter(&self) -> impl Iterator<Item = T> + Clone + '_ {
        self.a[..self.n].iter().chain(&self.more).copied()
    }
}

/// One tally decrement of `id` (under the tally's lock), as `context_ref(_, false)`.
fn tally_down(m: &mut crate::fasthash::FastMap<usize, u32>, id: usize) {
    if let Some(n) = m.get_mut(&id) {
        *n -= 1;
        if *n == 0 {
            m.remove(&id);
            untallied(id);
        }
    }
}

/// The context takes slot references `ups`, (pointer, identity) pairs, in one hold of the
/// tally's lock: the pointer's AddRef (0: already taken, an object without a hooked
/// Release) and the identity's tally increment (0: none), together (`context_hold`). Called
/// under the recorder lock, as `context_ref` is from `bind`. A poisoned lock still takes
/// the references (the tally is skipped, as `context_ref` skips it).
pub(super) fn tally_up(ups: impl Iterator<Item = (usize, usize)>) {
    let mut g = INTERNAL.lock();
    for (p, id) in ups {
        if p != 0 {
            add_ref(p);
            #[cfg(test)]
            super::release_tests::pause_after_hold_add_ref();
        }
        if id != 0
            && let Ok(g) = g.as_mut()
        {
            *g.get_or_insert_with(Default::default)
                .entry(id)
                .or_insert(0) += 1;
        }
    }
}

/// `release_context_ref` for each of a bind call's old slot references, in one hold of the
/// tally's lock: each bindable object's tally decrement, and its reference given back there
/// when others remain (its count read there, above 1); the last references (count 1) and
/// the references of other objects go after the lock, as `release_context_ref` gives them,
/// under the context's release mark (`internal_release`).
pub(super) fn release_context_refs(ps: impl IntoIterator<Item = usize>) {
    let mut after: Few<(usize, usize)> = Few::default();
    let mut other = Few::default();
    match INTERNAL.lock() {
        Ok(mut g) => {
            for p in ps.into_iter().filter(|&p| p != 0) {
                let Some(o) = object_of(p) else {
                    other.push(p);
                    continue;
                };
                tally_down(g.get_or_insert_with(Default::default), o.id);
                #[cfg(test)]
                super::release_tests::pause_in_context_ref_release();
                if o.count > 1 {
                    // SAFETY: the slot's reference; others remain, so nothing is freed under
                    // the lock.
                    let left = unsafe { (o.release)(o.id) };
                    debug_assert!(left >= 1, "a bindable object freed under the tally's lock");
                } else {
                    if !old_give_back() {
                        mark_deferred(o.id);
                    }
                    after.push((p, o.id));
                }
            }
        }
        Err(e) => {
            drop(e);
            // no tally (`context_ref` skips it too): each reference given back
            internal_release(|| {
                for p in ps.into_iter().filter(|&p| p != 0) {
                    context_ref(p, false);
                    // SAFETY: the slot's reference, given back.
                    drop(unsafe { IUnknown::from_raw(p as *mut c_void) });
                }
            });
            return;
        }
    }
    if after.n == 0 && other.n == 0 {
        return;
    }
    internal_release(|| {
        for p in other.iter() {
            context_ref(p, false);
        }
        #[cfg(test)]
        if after.n != 0 {
            super::release_tests::pause_before_deferred_release();
        }
        for (p, id) in after.iter() {
            // SAFETY: the slot's reference, given back.
            drop(unsafe { IUnknown::from_raw(p as *mut c_void) });
            #[cfg(test)]
            super::release_tests::pause_after_deferred_release();
            // a fallback: `child_release` clears it with the release's decision (not when
            // the tally's lock is poisoned)
            clear_deferred(id);
        }
        for p in other.iter() {
            // SAFETY: the slot's reference, given back.
            drop(unsafe { IUnknown::from_raw(p as *mut c_void) });
        }
    });
}

/// How many objects of device `device` only its context keeps: among the objects behind
/// `ptrs` (a few pointers the caller holds locked: render targets, predicate, active state
/// object) and the device's candidates (`ORPHANS`), those whose counts are no more than
/// the context's references on them (the tally) and the keep-alive references of nudges in
/// progress (`KEEPS`). O(candidates), usually few, with no hold slot read: the decision
/// takes no recorder lock, the lock every context call takes (a thread churning device
/// AddRef/Release starved the rendering thread through it).
///
/// A candidate is live while it is tallied (the tally's entry, and with it the candidate's,
/// goes under this lock before the context gives back its last reference), so its count is
/// read here without a slot holding it. A tallied object kept only by the context's
/// references counts wherever those are (its slots, a state ExecuteCommandList(restore)
/// parked, or a state SwapDeviceContextState swapped out, whose objects keep their tally):
/// as in Wine, where such an object's app count is 0 and it holds no device reference.
/// Under the tally's lock, which an app Release of a bound object (`child_release`) holds
/// for its check and decrement: the two never see each other half done, and nothing here
/// takes a reference through a hooked slot (another thread's release would count it as the
/// app's and report a count that never reaches 0).
///
/// Tests pass `walk` (the slot sets and every slot's pointer, read under the recorder lock
/// they took): in the same hold of the tally's lock, the candidates the sets hold and the
/// walk over every slot must agree (the previous decision), and find no object only
/// the context keeps that this answer misses (it also counts those only a swapped-out
/// state keeps). One count read per object, shared by all three: a count may move under
/// the tally's lock (an `own_count` at bind AddRefs and releases outside it), and two
/// reads would compare different moments, not the sets.
///
/// `raw`: the device's references the decision compares the answer with (`Err(bound)`: the
/// walk skipped). With `view_refs_on` and more than `SKIP_ABOVE` candidates (resources only their views keep,
/// `VMMATE_D3D11_VIEW_REFS`: thousands in a streaming game, and every device Release decides)
/// and `raw` above every reference the answer could hide (the context's, the few's, one per
/// candidate), the app holds the device whatever the walk says: the decision is the same
/// without it, and the caller reports a lower bound of the app's count (`raw` less the
/// bound), exact again once the device has `SKIP_ABOVE` candidates or fewer.
pub(super) fn kept_of_device(
    ptrs: impl Iterator<Item = usize> + Clone,
    device: usize,
    raw: u32,
    #[cfg(test)] walk: Option<(
        &[&crate::fasthash::FastMap<usize, u32>],
        &mut dyn Iterator<Item = usize>,
    )>,
) -> std::result::Result<u32, u32> {
    let Ok(g) = INTERNAL.lock() else { return Ok(0) };
    let Some(m) = g.as_ref() else { return Ok(0) };
    if view_refs_on() {
        let cands = orphans()
            .as_ref()
            .and_then(|o| o.per_device.get(&device).copied())
            .unwrap_or(0);
        if cands > SKIP_ABOVE {
            let bound = cands.saturating_add(ptrs.clone().filter(|&p| p != 0).count() as u32);
            if raw > bound.saturating_add(1) {
                return Err(bound);
            }
        }
    }
    let objs = |it: &mut dyn Iterator<Item = usize>| -> Vec<(usize, u32)> {
        it.filter(|&p| p != 0)
            .filter_map(object_of)
            .map(|o| (o.id, o.count))
            .collect()
    };
    #[cfg(test)]
    if let Some((sets, slots)) = walk {
        let all = objs(&mut slots.chain(ptrs.clone()));
        let count: crate::fasthash::FastMap<usize, u32> = all.iter().copied().collect();
        let mut few = objs(&mut ptrs.clone());
        for e in &mut few {
            e.1 = count.get(&e.0).copied().unwrap_or(e.1);
        }
        // SAFETY: as in `device_kept` (a candidate the walk missed is read there).
        let kept = device_kept(m, few.clone(), device, |id, f| {
            count.get(&id).copied().unwrap_or_else(|| unsafe { f(id) })
        });
        let mut in_sets = few;
        held_candidates(sets, |id, f| {
            // SAFETY: a slot of a locked set holds a reference on it.
            let c = count.get(&id).copied().unwrap_or_else(|| unsafe { f(id) });
            in_sets.push((id, c));
        });
        let (in_sets, walked) = (only_the_context(m, in_sets), only_the_context(m, all));
        assert_eq!(
            in_sets, walked,
            "kept_of_device: candidates in slots vs walk"
        );
        assert!(
            walked <= kept,
            "kept_of_device: walk {walked} > device's candidates {kept}"
        );
        return Ok(kept);
    }
    // SAFETY: as in `device_kept`.
    Ok(device_kept(
        m,
        objs(&mut ptrs.clone()),
        device,
        |id, f| unsafe { f(id) },
    ))
}

/// `kept_of_device` walks its candidates up to this many (exact answers below it, where the
/// tests compare counts).
const SKIP_ABOVE: u32 = 64;

/// `kept_of_device`'s count over `seen` (the few objects, with their counts) and the
/// device's candidates, each read through `read` (its `CountFn`: a candidate is tallied,
/// so live, and the `CountFn`'s type is the one `child_release` recorded for this
/// identity). Under the tally's lock (`m`).
fn device_kept(
    m: &crate::fasthash::FastMap<usize, u32>,
    mut seen: Vec<(usize, u32)>,
    device: usize,
    read: impl Fn(usize, CountFn) -> u32,
) -> u32 {
    if let Some(cands) = orphans().as_ref() {
        for (&id, &(f, dev)) in &cands.map {
            if dev == device {
                seen.push((id, read(id, f)));
            }
        }
    }
    only_the_context(m, seen)
}

/// Calls `f` for each candidate (`ORPHANS`, every device's) that a slot of `sets` holds,
/// walking the smaller side: the candidates, or the sets' identities (a duplicate across
/// sets is dropped by `only_the_context`). Under the tally's lock.
#[cfg(test)]
fn held_candidates(
    sets: &[&crate::fasthash::FastMap<usize, u32>],
    mut f: impl FnMut(usize, CountFn),
) {
    let g = orphans();
    let Some(cands) = g.as_ref().map(|o| &o.map) else {
        return;
    };
    if cands.is_empty() {
        return;
    }
    let in_sets: usize = sets.iter().map(|s| s.len()).sum();
    if cands.len() <= in_sets {
        for (&id, &(count, _)) in cands {
            if sets.iter().any(|s| s.contains_key(&id)) {
                f(id, count);
            }
        }
    } else {
        for &id in sets.iter().flat_map(|s| s.keys()) {
            if let Some(&(count, _)) = cands.get(&id) {
                f(id, count);
            }
        }
    }
}

/// How many of `seen` (identity, count) only the context and nudges keep. Under the
/// tally's lock (`m`).
fn only_the_context(m: &crate::fasthash::FastMap<usize, u32>, mut seen: Vec<(usize, u32)>) -> u32 {
    seen.sort_unstable_by_key(|e| e.0);
    seen.dedup_by_key(|e| e.0);
    let keeps = keeps();
    // a nudge's keep-alive reference is not the app's either (`KEEPS`)
    let kept = |id: &usize| keeps.iter().filter(|&k| k == id).count() as u32;
    seen.iter()
        .filter(|(id, count)| *count <= m.get(id).copied().unwrap_or(0) + kept(id))
        .count() as u32
}

hooked! {
    Buffer: 0 ID3D11Buffer, 1 IDXGIResource, 2 ID3D10Buffer, 3 IUnknown;
    Rtv: 4 ID3D11RenderTargetView, 5 ID3D10RenderTargetView, 6 IUnknown;
    Srv: 7 ID3D11ShaderResourceView, 8 ID3D10ShaderResourceView1, 9 IUnknown;
    Dsv: 10 ID3D11DepthStencilView, 11 ID3D10DepthStencilView, 12 IUnknown;
    Uav: 13 ID3D11UnorderedAccessView, 14 IUnknown;
    VertexShader: 15 ID3D11VertexShader, 16 ID3D10VertexShader, 17 IUnknown;
    PixelShader: 18 ID3D11PixelShader, 19 ID3D10PixelShader, 20 IUnknown;
    GeometryShader: 21 ID3D11GeometryShader, 22 ID3D10GeometryShader, 23 IUnknown;
    HullShader: 24 ID3D11HullShader, 25 IUnknown;
    DomainShader: 26 ID3D11DomainShader, 27 IUnknown;
    ComputeShader: 28 ID3D11ComputeShader, 29 IUnknown;
    InputLayout: 30 ID3D11InputLayout, 31 ID3D10InputLayout, 32 IUnknown;
    BlendState: 33 ID3D11BlendState1, 34 ID3D10BlendState1, 35 IUnknown;
    RasterizerState: 36 ID3D11RasterizerState1, 37 ID3D10RasterizerState, 38 IUnknown;
    DepthStencilState: 39 ID3D11DepthStencilState, 40 ID3D10DepthStencilState, 41 IUnknown;
    SamplerState: 42 ID3D11SamplerState, 43 ID3D10SamplerState, 44 IUnknown;
    Predicate: 45 ID3D11Predicate, 46 ID3D10Predicate, 47 IUnknown;
    // the active state object (SwapDeviceContextState): the context's reference on it
    ContextState: 48 ID3DDeviceContextState, 49 IUnknown;
    @kept
    // resources only views and swap chains keep (`Kept`, `VMMATE_D3D11_VIEW_REFS`); Buffer,
    // above, is both
    Texture1D: 50 ID3D11Texture1D, 51 IDXGIResource, 52 ID3D10Texture1D, 53 IUnknown;
    Texture2D: 54 ID3D11Texture2D, 55 IDXGIResource, 56 IDXGISurface1, 57 ID3D10Texture2D,
        58 IDXGIKeyedMutex, 59 IUnknown;
    Texture3D: 60 ID3D11Texture3D, 61 IDXGIResource, 62 ID3D10Texture3D, 63 IUnknown;
}
