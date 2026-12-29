//! G1 GPU-UNTRACKED (docs/designs/gpu-untracked.md): D3D buffers, textures and visibility
//! buffers created without Metal's hazard tracking, ordered instead by one dependency engine
//! per queue. Every encoder method of this crate that binds such a resource records the
//! access here; the engine answers with stage-scoped fence waits emitted before the next
//! command, and the encoder updates its own fence once before it ends.
//!
//! - Fence slots: a ring of [RING] MTLFences. An encoder reserves one when it opens and keeps
//!   it only if it touched an ordered resource. A slot is reused only after its command buffer
//!   completed (its status is polled when a slot is needed); a dependency on a slot whose
//!   generation moved on is dead and never waited on.
//! - Per key (a buffer, or a texture's storage): the writers since the last read phase and the
//!   readers since the last write. A read waits on the writers; a write waits on the readers
//!   and (unless the key takes disjoint writes, as visibility buffers do) on the writers.
//! - Queue order: a wait is emitted only on a slot of the same command buffer, of a committed
//!   one, or of one stated to commit earlier ([crate::CommandBuffer::precedes]). Any other
//!   dependency has its producer later in queue order and is counted as misordered, never
//!   waited on (a fence wait before its update could hang the queue).
//! - Ring exhaustion: a command-buffer-level event barrier frees the buffer's own ended slots
//!   (the first encoder after it takes over their dependencies). If that frees nothing, a CPU
//!   wait of at most EXHAUSTED_WAIT (or [`crate::hold::handed_limit`] while committed work is on
//!   the GPU) for running committed buffers (counted as a stall; bounded because one may wait on
//!   an event this thread signals later), then every key starts over.
//!
//! Kill switch: VMMATE_GPU_UNTRACKED=0 (default on).

use crate::{Id, Sel, release, retain};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};

/// Fence slots per queue.
pub const RING: usize = 1024;

/// How long an encoder waits for committed buffers to free a slot when the ring is full, after the
/// last of them ended.
const EXHAUSTED_WAIT: std::time::Duration =
    crate::hold::SETTLE.saturating_add(std::time::Duration::from_secs(2));

/// Render stages of an access or a wait: pre-raster (vertex, object, mesh) and fragment.
pub(crate) const PRE: u8 = 1;
pub(crate) const FRAG: u8 = 2;
/// A compute or blit encoder's accesses (the whole encoder).
pub(crate) const WHOLE: u8 = PRE | FRAG;

/// [crate::RenderPipeline::set_stage_stores] bits: the stages whose shaders store to device
/// memory (UAVs, stream output). Render binds of a stage without the bit are reads.
pub mod stores {
    pub const VERTEX: u8 = 1;
    pub const FRAGMENT: u8 = 2;
    pub const OBJECT: u8 = 4;
    pub const MESH: u8 = 8;
    pub const ALL: u8 = 15;
    pub const NONE: u8 = 0;
}

/// How the engine orders writes to one resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hazards {
    /// Every write waits on earlier writes and reads.
    Ordered,
    /// Writes go to disjoint parts (a visibility buffer's per-encoder slots): writes do not
    /// wait on each other, only on the reads before them.
    Disjoint,
}

/// `VMMATE_GPU_UNTRACKED` (default on; `0` off): whether the executor creates its D3D
/// resources untracked and enables the engine on its queue.
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        vmmate_brand::var("VMMATE_GPU_UNTRACKED")
            .map(|v| v.trim() != "0")
            .unwrap_or(true)
    })
}

static WAITS: AtomicU64 = AtomicU64::new(0);
static UPDATES: AtomicU64 = AtomicU64::new(0);
static BARRIERS: AtomicU64 = AtomicU64::new(0);
static MISORDER: AtomicU64 = AtomicU64::new(0);
static STALLS: AtomicU64 = AtomicU64::new(0);

/// Engine counters (process-wide).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Fence waits encoded.
    pub waits: u64,
    /// Fence updates encoded (one per encoder that touched an ordered resource).
    pub updates: u64,
    /// Event barriers (opaque encoders, ring exhaustion).
    pub barriers: u64,
    /// Dependencies on work later in queue order: not waited on.
    pub misorder: u64,
    /// Ring exhaustions that waited on the CPU for running command buffers.
    pub stalls: u64,
}

/// The counters since the last call.
pub fn take_stats() -> Stats {
    Stats {
        waits: WAITS.swap(0, Ordering::Relaxed),
        updates: UPDATES.swap(0, Ordering::Relaxed),
        barriers: BARRIERS.swap(0, Ordering::Relaxed),
        misorder: MISORDER.swap(0, Ordering::Relaxed),
        stalls: STALLS.swap(0, Ordering::Relaxed),
    }
}

// ---- registry: which Metal objects the engine orders

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reg {
    pub key: usize,
    pub mode: Hazards,
}

static ANY: AtomicBool = AtomicBool::new(false);

fn registry() -> &'static RwLock<HashMap<usize, Reg>> {
    static R: OnceLock<RwLock<HashMap<usize, Reg>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// `id` (a buffer, texture or view) is ordered by the engine under `key` (its storage).
/// Overwrites what a recycled address held.
pub(crate) fn register(id: Id, key: usize, mode: Hazards) {
    ANY.store(true, Ordering::Relaxed);
    if let Ok(mut r) = registry().write() {
        r.insert(id as usize, Reg { key, mode });
    }
}

/// `id` is gone (a texture dropped); a tracked object may take its address next.
pub(crate) fn unregister(id: Id) {
    if !ANY.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut r) = registry().write() {
        r.remove(&(id as usize));
    }
}

pub(crate) fn lookup(id: Id) -> Option<Reg> {
    if !ANY.load(Ordering::Relaxed) || id.is_null() {
        return None;
    }
    registry().read().ok()?.get(&(id as usize)).copied()
}

/// Whether the engine orders `id` (tests, the executor's audits).
pub fn is_ordered(id: Id) -> bool {
    lookup(id).is_some()
}

// ---- the state machine (no Metal calls; unit-tested on every host)

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Dep {
    pub slot: u16,
    pub epoch: u32,
}

#[derive(Default)]
struct KeyState {
    writers: Vec<Dep>,
    readers: Vec<Dep>,
    /// The last access was a read (the next write starts a new writer set).
    reading: bool,
}

#[derive(Clone, Copy, Default)]
struct Slot {
    epoch: u32,
    /// Command buffer serial (0: free).
    owner: u64,
    /// Held by an open encoder.
    open: bool,
}

#[derive(Default)]
struct Cb {
    /// The retained MTLCommandBuffer once committed (0 before).
    raw: usize,
    committed: bool,
    /// Replaced by a fence-updating substitute buffer (a late part dropped uncommitted).
    substituted: bool,
    slots: Vec<u16>,
    /// Serials stated to commit before this one.
    after: Vec<u64>,
}

/// An open encoder's place in the engine.
pub(crate) struct Me {
    pub cb: u64,
    pub slot: u16,
    pub epoch: u32,
    /// It touched an ordered resource (its fence is updated at its end).
    pub used: bool,
    /// It carries dependencies rebased after a barrier; aborting before finish must restore
    /// its killed dependency into `Core::rebasing` for its own command buffer so a replacement
    /// marker in that same command buffer inherits it instead of severing ordering.
    pub rebased: bool,
    /// Waits to emit before the next command: (slot, generation, stages).
    pub pending: Vec<(u16, u32, u8)>,
    /// Waits already emitted: (slot, generation, stages).
    pub waited: Vec<(u16, u32, u8)>,
}

pub(crate) struct Core {
    slots: Vec<Slot>,
    next: usize,
    keys: HashMap<usize, KeyState>,
    prune_at: usize,
    /// The smallest key count that triggers a prune of dead key states.
    prune_min: usize,
    cbs: HashMap<u64, Cb>,
    /// Retained command buffers seen complete, to release outside the lock.
    released: Vec<usize>,
    /// Per-command-buffer dead dependencies killed by `[Core::reset](cb)` or `[Core::abort](me)`
    /// that `[Core::rebase]` has not yet handed onto a marker encoder in that same command buffer:
    /// no prune while non-empty, and each command buffer only rebases its own killed dependencies.
    rebasing: Vec<(u64, Vec<Dep>)>,
    pub misorder: u64,
}

impl Core {
    pub fn new(ring: usize) -> Core {
        Core {
            slots: vec![Slot::default(); ring],
            next: 0,
            keys: HashMap::new(),
            prune_at: 4096,
            prune_min: 4096,
            cbs: HashMap::new(),
            released: Vec::new(),
            rebasing: Vec::new(),
            misorder: 0,
        }
    }

    pub fn needs_rebase(&self, cb: u64) -> bool {
        self.rebasing.iter().any(|(c, _)| *c == cb)
    }

    fn push_rebasing(&mut self, cb: u64, dep: Dep) {
        match self.rebasing.iter_mut().find(|(c, _)| *c == cb) {
            Some((_, deps)) => {
                if !deps.contains(&dep) {
                    deps.push(dep);
                }
            }
            None => self.rebasing.push((cb, vec![dep])),
        }
    }

    fn take_rebasing(&mut self, cb: u64) -> Option<Vec<Dep>> {
        let pos = self.rebasing.iter().position(|(c, _)| *c == cb)?;
        Some(self.rebasing.swap_remove(pos).1)
    }

    pub fn cb_new(&mut self, serial: u64) {
        self.cbs.insert(serial, Cb::default());
    }

    /// A new command buffer that commits right after the uncommitted `cb`, and after everything
    /// stated to commit before that one.
    pub fn cb_after(&mut self, serial: u64, cb: u64) {
        let mut after = self.cbs.get(&cb).map_or(vec![], |c| c.after.clone());
        after.push(cb);
        let new = Cb {
            after,
            ..Cb::default()
        };
        self.cbs.insert(serial, new);
    }

    /// `first` commits before `then`.
    pub fn precedes(&mut self, first: u64, then: u64) {
        if let Some(c) = self.cbs.get_mut(&then)
            && !c.after.contains(&first)
        {
            c.after.push(first);
        }
    }

    /// `serial` was committed; Some: the engine keeps it (the caller retains `raw` for it).
    pub fn commit(&mut self, serial: u64, raw: usize) -> bool {
        if self.take_rebasing(serial).is_some() {
            // The caller must seal any aborted rebased marker before commit; if it did not, drop
            // `serial`'s pending rebase entry so it cannot linger and count the lost ordering.
            self.misorder += 1;
            MISORDER.fetch_add(1, Ordering::Relaxed);
        }
        let Some(c) = self.cbs.get_mut(&serial) else {
            return false;
        };
        if c.substituted {
            return false;
        }
        if c.slots.is_empty() {
            self.cbs.remove(&serial);
            return false;
        }
        c.committed = true;
        c.raw = raw;
        true
    }

    /// Replaces `serial`'s buffer with `raw` (a substitute buffer that updates `serial`'s fences
    /// when a late part is dropped uncommitted). Returns the live slots whose fences must be
    /// updated; empty when `serial` owns none (nothing kept). Works before or after [`Core::commit`].
    pub fn substitute(&mut self, serial: u64, raw: usize) -> Vec<u16> {
        if self.take_rebasing(serial).is_some() {
            self.misorder += 1;
            MISORDER.fetch_add(1, Ordering::Relaxed);
        }
        let Some(c) = self.cbs.get_mut(&serial) else {
            return Vec::new();
        };
        let slots = &self.slots;
        let live: Vec<u16> = c
            .slots
            .iter()
            .copied()
            .filter(|&s| slots[s as usize].owner == serial)
            .collect();
        if live.is_empty() {
            let old = c.raw;
            self.cbs.remove(&serial);
            if old != 0 {
                self.released.push(old);
            }
            return Vec::new();
        }
        let old = std::mem::replace(&mut c.raw, raw);
        if old != 0 {
            self.released.push(old);
        }
        c.committed = true;
        c.substituted = true;
        live
    }

    /// `serial` was dropped without a commit: its work never runs.
    pub fn drop_uncommitted(&mut self, serial: u64) {
        self.take_rebasing(serial);
        if let Some(c) = self.cbs.get(&serial)
            && !c.committed
        {
            self.complete(serial);
        }
    }

    fn free(&mut self, slot: u16) {
        let s = &mut self.slots[slot as usize];
        s.epoch = s.epoch.wrapping_add(1);
        s.owner = 0;
        s.open = false;
    }

    /// Frees every slot of `serial` (completed, or never to run).
    fn complete(&mut self, serial: u64) {
        let Some(c) = self.cbs.remove(&serial) else {
            return;
        };
        for &s in &c.slots {
            self.free(s);
        }
        if c.raw != 0 {
            self.released.push(c.raw);
        }
    }

    pub fn take_released(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.released)
    }

    /// A slot for an encoder opening in `cb`; None: every slot is in flight (the caller
    /// encodes a barrier and calls [Core::reset]). `done` polls a committed buffer.
    pub fn reserve(&mut self, cb: u64, done: &mut dyn FnMut(usize) -> bool) -> Option<Me> {
        if self.rebasing.is_empty() && self.keys.len() > self.prune_at {
            let slots = &self.slots;
            let live = |d: &Dep| slots[d.slot as usize].epoch == d.epoch;
            self.keys
                .retain(|_, k| k.writers.iter().any(live) || k.readers.iter().any(live));
            self.prune_at = (self.keys.len() * 2).max(self.prune_min);
        }
        let n = self.slots.len();
        let mut polled: Vec<(u64, bool)> = Vec::new();
        for _ in 0..n {
            let i = self.next;
            self.next = (i + 1) % n;
            let s = self.slots[i];
            if s.open {
                continue;
            }
            if s.owner != 0 {
                let finished = match polled.iter().find(|p| p.0 == s.owner) {
                    Some(p) => p.1,
                    None => {
                        // an owner without an entry is gone: its slot is free
                        let f = self
                            .cbs
                            .get(&s.owner)
                            .is_none_or(|c| c.committed && done(c.raw));
                        polled.push((s.owner, f));
                        f
                    }
                };
                if !finished {
                    continue;
                }
                self.complete(s.owner);
            }
            let slot = &mut self.slots[i];
            slot.owner = cb;
            slot.open = true;
            let epoch = slot.epoch;
            if let Some(c) = self.cbs.get_mut(&cb) {
                c.slots.push(i as u16);
            }
            return Some(Me {
                cb,
                slot: i as u16,
                epoch,
                used: false,
                rebased: false,
                pending: Vec::new(),
                waited: Vec::new(),
            });
        }
        None
    }

    /// After an event barrier in `cb` (no encoder open there): `cb`'s own ended encoders are
    /// ordered before what follows the barrier (Metal orders a signal only after the earlier
    /// commands of its own command buffer), so their slots are free. Their dependencies die;
    /// [Core::rebase] hands them to the first encoder after the barrier, so later buffers
    /// still wait for it. Slots of other buffers (and open encoders) stay as they are.
    pub fn reset(&mut self, cb: u64) {
        for i in 0..self.slots.len() {
            let s = self.slots[i];
            if !s.open && s.owner == cb {
                let killed = Dep {
                    slot: i as u16,
                    epoch: s.epoch,
                };
                self.free(i as u16);
                self.push_rebasing(cb, killed);
            }
        }
        self.drop_empty();
    }

    /// Every key with a dependency [Core::reset] (or an aborted marker) killed for `marker.cb`
    /// depends on `marker` instead (as its writer and its reader: later reads, writes and
    /// disjoint writes all wait on it). Other command buffers' pending rebases are untouched.
    pub fn rebase(&mut self, marker: &Me) {
        let Some(killed) = self.take_rebasing(marker.cb) else {
            return;
        };
        let m = Dep {
            slot: marker.slot,
            epoch: marker.epoch,
        };
        let slots = &self.slots;
        let live = |d: &Dep| slots[d.slot as usize].epoch == d.epoch;
        let prune_other_dead = self.rebasing.is_empty();
        for k in self.keys.values_mut() {
            let before = k.writers.len() + k.readers.len();
            k.writers.retain(|d| !killed.contains(d));
            k.readers.retain(|d| !killed.contains(d));
            if k.writers.len() + k.readers.len() < before {
                if prune_other_dead {
                    k.writers.retain(live);
                    k.readers.retain(live);
                }
                k.writers.push(m);
                k.readers.push(m);
                k.reading = false;
            }
        }
    }

    /// The last resort when [Core::reset] freed nothing: every slot not held by an open encoder
    /// is free and every key starts over (what other uncommitted buffers did is no longer
    /// waited on).
    pub fn reset_all(&mut self) {
        self.rebasing.clear();
        self.misorder += 1;
        MISORDER.fetch_add(1, Ordering::Relaxed);
        for i in 0..self.slots.len() {
            if !self.slots[i].open && self.slots[i].owner != 0 {
                self.free(i as u16);
            }
        }
        self.drop_empty();
        self.keys.clear();
    }

    fn drop_empty(&mut self) {
        let slots = &self.slots;
        for c in self.cbs.values_mut() {
            c.slots.retain(|&s| slots[s as usize].owner != 0);
        }
        let empty: Vec<u64> = self
            .cbs
            .iter()
            .filter(|(_, c)| c.committed && c.slots.is_empty())
            .map(|(s, _)| *s)
            .collect();
        for s in empty {
            self.complete(s);
        }
    }

    fn live(&self, d: Dep) -> bool {
        self.slots[d.slot as usize].epoch == d.epoch
    }

    /// Whether `me` may wait on `d`: not its own slot, and its producer is earlier in queue order.
    fn orderable(&mut self, me: &Me, d: Dep) -> bool {
        if d.slot == me.slot || !self.live(d) {
            return false;
        }
        let owner = self.slots[d.slot as usize].owner;
        if owner == me.cb
            || self.cbs.get(&owner).is_some_and(|c| c.committed)
            || self
                .cbs
                .get(&me.cb)
                .is_some_and(|c| c.after.contains(&owner))
        {
            return true;
        }
        self.misorder += 1;
        MISORDER.fetch_add(1, Ordering::Relaxed);
        false
    }

    /// `me` reads (`write`: writes) `key` at `stage`: queues its waits and records it.
    pub fn access(&mut self, me: &mut Me, key: usize, mode: Hazards, write: bool, stage: u8) {
        self.access_with(me, key, mode, write, stage, false);
    }

    /// A render pass's write of its own slots of a [Hazards::Disjoint] key (its visibility
    /// buffer): waits on the reads before it and on no other write. Every other write of such a
    /// key (a sum, a reset) is ordered against all of them.
    pub fn access_slots(&mut self, me: &mut Me, key: usize, mode: Hazards, stage: u8) {
        self.access_with(me, key, mode, true, stage, true);
    }

    fn access_with(
        &mut self,
        me: &mut Me,
        key: usize,
        mode: Hazards,
        write: bool,
        stage: u8,
        slots: bool,
    ) {
        me.used = true;
        let mine = Dep {
            slot: me.slot,
            epoch: me.epoch,
        };
        let mut ks = self.keys.remove(&key).unwrap_or_default();
        ks.writers.retain(|d| self.live(*d));
        ks.readers.retain(|d| self.live(*d));
        let disjoint = write && slots && mode == Hazards::Disjoint;
        let mut waits: Vec<Dep> = Vec::new();
        if !disjoint {
            waits.extend_from_slice(&ks.writers);
        }
        if write {
            waits.extend_from_slice(&ks.readers);
        }
        // a dependency this encoder cannot wait on (its producer is later in queue order)
        // stays in the key's state as a writer, so the encoders after it in its own command
        // buffer still wait on it
        let mut held: Vec<Dep> = Vec::new();
        for d in waits {
            if !self.orderable(me, d) {
                if d.slot != me.slot && self.live(d) && !held.contains(&d) {
                    held.push(d);
                }
                continue;
            }
            match me
                .pending
                .iter_mut()
                .find(|p| p.0 == d.slot && p.1 == d.epoch)
            {
                Some(p) => p.2 |= stage,
                None => me.pending.push((d.slot, d.epoch, stage)),
            }
        }
        if disjoint {
            if ks.reading {
                ks.writers.clear();
            }
            if !ks.writers.contains(&mine) {
                ks.writers.push(mine);
            }
            ks.reading = false;
        } else if write {
            held.push(mine);
            ks.writers = held;
            ks.readers.clear();
            if mode == Hazards::Disjoint {
                // the slot writes after it wait on it (they skip writers)
                ks.readers.push(mine);
            }
            ks.reading = false;
        } else {
            if !ks.reading {
                ks.readers.clear();
                ks.reading = true;
            }
            if !ks.readers.contains(&mine) {
                ks.readers.push(mine);
            }
        }
        self.keys.insert(key, ks);
    }

    /// The waits to emit now: (slot, stages not yet waited); records them as emitted.
    pub fn flush(&mut self, me: &mut Me) -> Vec<(u16, u8)> {
        let mut out = Vec::new();
        for (slot, epoch, stage) in std::mem::take(&mut me.pending) {
            if self.slots[slot as usize].epoch != epoch {
                continue;
            }
            let done = me
                .waited
                .iter()
                .find(|w| w.0 == slot && w.1 == epoch)
                .map_or(0, |w| w.2);
            let need = stage & !done;
            if need == 0 {
                continue;
            }
            match me.waited.iter_mut().find(|w| w.0 == slot && w.1 == epoch) {
                Some(w) => w.2 |= need,
                None => me.waited.push((slot, epoch, need)),
            }
            out.push((slot, need));
        }
        out
    }

    /// The encoder ended (its fence update, if `me.used`, is encoded): an unused slot is free.
    pub fn end(&mut self, me: &Me) {
        if self.slots[me.slot as usize].epoch != me.epoch {
            return;
        }
        if me.used {
            self.slots[me.slot as usize].open = false;
            return;
        }
        self.free(me.slot);
        if let Some(c) = self.cbs.get_mut(&me.cb) {
            c.slots.retain(|&s| s != me.slot);
        }
    }

    /// An encoder never reached finish (e.g. `renderCommandEncoderWithDescriptor:` returned `nil`):
    /// frees its slot and, if it carried rebased dependencies, records its dead `(slot, epoch)`
    /// under `me.cb` in `rebasing` so a replacement marker in that same command buffer inherits
    /// them without affecting any other command buffer.
    pub fn abort(&mut self, me: &Me) {
        if self.slots[me.slot as usize].epoch != me.epoch {
            return;
        }
        if me.rebased {
            self.push_rebasing(
                me.cb,
                Dep {
                    slot: me.slot,
                    epoch: me.epoch,
                },
            );
        }
        let unused = Me {
            cb: me.cb,
            slot: me.slot,
            epoch: me.epoch,
            used: false,
            rebased: false,
            pending: Vec::new(),
            waited: Vec::new(),
        };
        self.end(&unused);
    }

    #[cfg(test)]
    fn live_keys(&self) -> usize {
        self.keys.len()
    }
}

// ---- the Metal side

/// What kind of encoder an [Enc] belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Render,
    Compute,
    Blit,
}

struct Inner {
    core: Core,
    fences: Vec<Id>,
}

/// One queue's engine ([crate::Queue::enable_untracked]), shared by its command buffers.
pub(crate) struct Engine {
    inner: Mutex<Inner>,
    device: Id,
    event: Id,
    value: AtomicU64,
    serials: AtomicU64,
    /// Fast-path mirror of `!core.rebasing.is_empty()` so happy-path `commit()` takes no lock.
    rebasing_pending: std::sync::atomic::AtomicBool,
}

// SAFETY: the device, event and fences are thread-safe Metal objects; the state is behind a
// mutex.
unsafe impl Send for Engine {}
// SAFETY: as above.
unsafe impl Sync for Engine {}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Ok(i) = self.inner.get_mut() {
            for f in i.fences.drain(..) {
                if !f.is_null() {
                    release(f);
                }
            }
            for raw in i.core.take_released() {
                release(raw as Id);
            }
            for c in i.core.cbs.values() {
                if c.raw != 0 {
                    release(c.raw as Id);
                }
            }
        }
        release(self.event);
        release(self.device);
    }
}

/// MTLRenderStages of a wait or update: pre-raster is vertex | object | mesh.
fn render_stages(s: u8) -> usize {
    let mut m = 0;
    if s & PRE != 0 {
        m |= 1 | 8 | 16;
    }
    if s & FRAG != 0 {
        m |= 2;
    }
    m
}

impl Engine {
    /// An engine for `queue`'s command buffers (None if Metal made no shared event).
    pub fn new(queue: Id) -> Option<Engine> {
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: -[MTLCommandQueue device] on a live queue (not owned: retained here);
        // newSharedEvent returns +1 or nil.
        let (device, event) = unsafe {
            let d = get(queue, sel!("device"));
            if d.is_null() {
                return None;
            }
            (retain(d), get(d, sel!("newSharedEvent")))
        };
        if event.is_null() {
            release(device);
            return None;
        }
        Some(Engine {
            inner: Mutex::new(Inner {
                core: Core::new(RING),
                fences: vec![std::ptr::null_mut(); RING],
            }),
            device,
            event,
            value: AtomicU64::new(0),
            serials: AtomicU64::new(1),
            rebasing_pending: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new command buffer's serial.
    pub fn cb_new(&self) -> u64 {
        let s = self.serials.fetch_add(1, Ordering::Relaxed);
        self.lock().core.cb_new(s);
        s
    }

    /// [Core::cb_after]: the serial of the command buffer that goes on where `cb` was cut.
    pub fn cb_after(&self, cb: u64) -> u64 {
        let s = self.serials.fetch_add(1, Ordering::Relaxed);
        self.lock().core.cb_after(s, cb);
        s
    }

    pub fn precedes(&self, first: u64, then: u64) {
        self.lock().core.precedes(first, then);
    }

    pub fn needs_rebase(&self, serial: u64) -> bool {
        if !self.rebasing_pending.load(Ordering::Acquire) {
            return false;
        }
        self.lock().core.needs_rebase(serial)
    }

    pub fn commit(&self, serial: u64, raw: Id) {
        let keep = {
            let mut g = self.lock();
            let keep = g.core.commit(serial, raw as usize);
            self.rebasing_pending
                .store(!g.core.rebasing.is_empty(), Ordering::Release);
            keep
        };
        if keep {
            retain(raw);
        }
    }

    /// Creates an uncommitted substitute command buffer on `queue` with one blit encoder updating
    /// every fence `serial` owns, and registers it for `serial` in place of the dropped buffer.
    /// Returns the retained (+1) substitute buffer, or `None` when `serial` owns no fences.
    pub fn substitute(&self, serial: u64, queue: Id) -> Option<Id> {
        let (sub_cb, released) = {
            let mut g = self.lock();
            let has_slots = g.core.cbs.get(&serial).is_some_and(|c| {
                c.slots
                    .iter()
                    .any(|&s| g.core.slots[s as usize].owner == serial)
            });
            if !has_slots {
                let _ = g.core.substitute(serial, 0);
                self.rebasing_pending
                    .store(!g.core.rebasing.is_empty(), Ordering::Release);
                (std::ptr::null_mut(), g.core.take_released())
            } else {
                let sub_cb = {
                    let _pool = crate::Pool::new();
                    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
                    // SAFETY: -[MTLCommandQueue commandBuffer] on a live queue; retained before
                    // `_pool` drains.
                    unsafe { retain(get(queue, sel!("commandBuffer"))) }
                };
                assert!(!sub_cb.is_null(), "commandBuffer returned nil");
                let slots = g.core.substitute(serial, sub_cb as usize);
                self.rebasing_pending
                    .store(!g.core.rebasing.is_empty(), Ordering::Release);
                if slots.is_empty() {
                    release(sub_cb);
                    (std::ptr::null_mut(), g.core.take_released())
                } else {
                    // Engine retains its own reference; the returned reference belongs to the caller.
                    retain(sub_cb);
                    let fences: Vec<Id> = slots.iter().map(|&s| self.fence(&mut g, s)).collect();
                    let _pool = crate::Pool::new();
                    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
                    let update = msg!(unsafe extern "C" fn(Id, Sel, Id));
                    let end = msg!(unsafe extern "C" fn(Id, Sel));
                    // SAFETY: `sub_cb` is a live, uncommitted MTLCommandBuffer; every fence in
                    // `fences` is owned by `self` (protected by `g` and kept alive by `&self`).
                    unsafe {
                        let enc = get(sub_cb, sel!("blitCommandEncoder"));
                        assert!(!enc.is_null(), "blitCommandEncoder returned nil");
                        for fence in fences {
                            update(enc, sel!("updateFence:"), fence);
                        }
                        end(enc, sel!("endEncoding"));
                    }
                    (sub_cb, g.core.take_released())
                }
            }
        };
        for r in released {
            release(r as Id);
        }
        (!sub_cb.is_null()).then_some(sub_cb)
    }

    pub fn drop_uncommitted(&self, serial: u64) {
        let released = {
            let mut g = self.lock();
            g.core.drop_uncommitted(serial);
            self.rebasing_pending
                .store(!g.core.rebasing.is_empty(), Ordering::Release);
            g.core.take_released()
        };
        for r in released {
            release(r as Id);
        }
    }

    /// A command-buffer-level barrier (event signal, then a wait for it) in `cb`, which has
    /// no encoder open.
    pub fn barrier(&self, cb: Id) {
        let v = self.value.fetch_add(1, Ordering::Relaxed) + 1;
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, u64));
        // SAFETY: live command buffer with no open encoder; our live shared event.
        unsafe {
            f(cb, sel!("encodeSignalEvent:value:"), self.event, v);
            f(cb, sel!("encodeWaitForEvent:value:"), self.event, v);
        }
        BARRIERS.fetch_add(1, Ordering::Relaxed);
    }

    /// The engine state of an encoder about to open in `cb` (serial `serial`, no encoder
    /// open), encoding a barrier first if every slot is in flight.
    pub fn open(self: &Arc<Self>, serial: u64, cb: Id, kind: Kind) -> Box<Enc> {
        let mut done = |raw: usize| {
            let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
            // SAFETY: a committed command buffer we retained. Completed 4, Error 5.
            matches!(unsafe { f(raw as Id, sel!("status")) }, 4 | 5)
        };
        let mut rebased = false;
        let mut reset = false;
        let mut waited: Option<Arc<vmmate_gpuwait::Mark>> = None;
        loop {
            let (me, released) = {
                let mut g = self.lock();
                if std::mem::take(&mut reset) {
                    g.core.reset(serial);
                }
                let mut me = g.core.reserve(serial, &mut done);
                let was_rebasing = g.core.needs_rebase(serial);
                if let Some(m) = me.as_mut().filter(|_| was_rebasing) {
                    // the first encoder after the barrier carries this command buffer's freed
                    // dependencies to later command buffers (its fence update follows the barrier)
                    g.core.rebase(m);
                    m.used = true;
                    m.rebased = true;
                }
                self.rebasing_pending
                    .store(!g.core.rebasing.is_empty(), Ordering::Release);
                (me, g.core.take_released())
            };
            for r in released {
                release(r as Id);
            }
            if let Some(me) = me {
                return Box::new(Enc {
                    eng: self.clone(),
                    me: Some(me),
                    serial,
                    next_use: 0,
                    kind,
                    cb,
                    bound: Vec::new(),
                    wrote: Vec::new(),
                    prior: HashSet::new(),
                    current: Vec::new(),
                    reads: Vec::new(),
                    writes: Vec::new(),
                    meshes: false,
                    stores: stores::ALL,
                    visibility: false,
                });
            }
            if rebased {
                // nothing of this buffer to free and the committed buffers still run: wait for
                // them (bounded); the last resort drops every dependency (counted as misorder)
                let mark = waited.get_or_insert_with(|| {
                    STALLS.fetch_add(1, Ordering::Relaxed);
                    crate::hold::progress().mark()
                });
                let bound = if mark.busy() {
                    crate::hold::blocking_limit(EXHAUSTED_WAIT)
                } else {
                    EXHAUSTED_WAIT
                };
                if mark.idle() < bound {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                } else {
                    let mut g = self.lock();
                    g.core.reset_all();
                    self.rebasing_pending.store(false, Ordering::Release);
                }
                continue;
            }
            // every slot is in flight: a barrier orders this buffer's ended encoders before
            // what follows, so their slots are free
            self.barrier(cb);
            reset = true;
            rebased = true;
        }
    }

    fn fence(&self, g: &mut Inner, slot: u16) -> Id {
        let f = &mut g.fences[slot as usize];
        if f.is_null() {
            let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
            // SAFETY: -[MTLDevice newFence] returns +1 (owned by the ring until the engine drops).
            *f = unsafe { new(self.device, sel!("newFence")) };
            assert!(!f.is_null(), "newFence returned nil");
        }
        *f
    }
}

/// A render bind the current pipeline may turn into a write: (store bit, slot id, key, mode).
type Bound = (u8, u32, usize, Hazards);

/// An open encoder's view of the engine. Owned by the encoder; [Enc::finish] runs right before
/// its endEncoding.
pub(crate) struct Enc {
    eng: Arc<Engine>,
    me: Option<Me>,
    /// Its command buffer's serial.
    serial: u64,
    /// Compute: slot ids for `useResources` entries.
    next_use: u32,
    kind: Kind,
    /// The command buffer (not owned): blit splits open the next encoder from it.
    pub cb: Id,
    /// Render: ordered resources bound per stage, for [Enc::set_stores].
    bound: Vec<Bound>,
    /// Render: keys this encoder declared written.
    wrote: Vec<usize>,
    /// Compute: keys the dispatches so far could reach; `current`: bound now.
    prior: HashSet<usize>,
    current: Vec<(u32, usize)>,
    /// Blit: keys read and written by the commands so far.
    reads: Vec<usize>,
    writes: Vec<usize>,
    /// Render: it drew meshes (its update covers object and mesh stages).
    meshes: bool,
    /// Render: the current pipeline's [stores] mask.
    stores: u8,
    /// Render: its pass counts into an ordered visibility buffer.
    visibility: bool,
}

/// The render store bit of a pre-raster or fragment bind, its wait stage.
fn store_stage(bit: u8) -> u8 {
    if bit == stores::FRAGMENT { FRAG } else { PRE }
}

impl Enc {
    fn access_key(&mut self, reg: Reg, write: bool, stage: u8) {
        let Some(me) = self.me.as_mut() else { return };
        let mut g = self.eng.lock();
        g.core.access(me, reg.key, reg.mode, write, stage);
    }

    /// Records an access of `id` if the engine orders it; returns its key.
    pub fn access(&mut self, id: Id, write: bool, stage: u8) -> Option<usize> {
        let reg = lookup(id)?;
        self.access_key(reg, write, stage);
        Some(reg.key)
    }

    /// Render: the pass's visibility buffer, written in its own slots ([Core::access_slots]).
    /// Metal resets those slots when the encoder begins, so the waits precede its first stage.
    pub fn access_slots(&mut self, id: Id) {
        let Some(reg) = lookup(id) else { return };
        let Some(me) = self.me.as_mut() else { return };
        self.visibility = true;
        let mut g = self.eng.lock();
        g.core.access_slots(me, reg.key, reg.mode, WHOLE);
    }

    /// Render: a bind of `id` at `slot_id` in the stage of store bit `bit`: a write when
    /// the current pipeline stores from that stage.
    pub fn bind(&mut self, id: Id, bit: u8, slot_id: u32) {
        let Some(reg) = lookup(id) else {
            self.bound.retain(|b| !(b.0 == bit && b.1 == slot_id));
            return;
        };
        let write = self.stores & bit != 0;
        self.access_key(reg, write, store_stage(bit));
        if write && !self.wrote.contains(&reg.key) {
            self.wrote.push(reg.key);
        }
        match self.bound.iter_mut().find(|b| b.0 == bit && b.1 == slot_id) {
            Some(b) => *b = (bit, slot_id, reg.key, reg.mode),
            None => self.bound.push((bit, slot_id, reg.key, reg.mode)),
        }
    }

    /// Render: a new pipeline with store mask `mask`: resources bound in a stage that now
    /// stores become writes.
    pub fn set_stores(&mut self, mask: u8) {
        self.stores = mask;
        let turned: Vec<Bound> = self
            .bound
            .iter()
            .filter(|b| mask & b.0 != 0 && !self.wrote.contains(&b.2))
            .copied()
            .collect();
        for (bit, _, key, mode) in turned {
            self.access_key(Reg { key, mode }, true, store_stage(bit));
            if !self.wrote.contains(&key) {
                self.wrote.push(key);
            }
        }
    }

    /// Render: a mesh draw (the fence update covers object and mesh stages).
    pub fn drew_meshes(&mut self) {
        self.meshes = true;
    }

    /// Compute: a bind at `slot_id` (every compute bind is a write); None unbinds.
    pub fn compute_bind(&mut self, id: Option<Id>, slot_id: u32) {
        self.current.retain(|c| c.0 != slot_id);
        if let Some(key) = id.and_then(|id| self.access(id, true, WHOLE)) {
            self.current.push((slot_id, key));
        }
    }

    /// Compute: a `useResources` entry (in effect until the encoder ends; a write).
    pub fn compute_use(&mut self, id: Id) {
        if let Some(key) = self.access(id, true, WHOLE) {
            self.next_use = self.next_use.wrapping_add(1);
            self.current.push((u32::MAX - self.next_use, key));
        }
    }

    /// The engine, command buffer serial and command buffer, to open the next encoder.
    pub fn parts(&self) -> (Arc<Engine>, u64, Id) {
        (self.eng.clone(), self.serial, self.cb)
    }

    /// Compute: before a dispatch: true when it may touch a key an earlier dispatch of this
    /// encoder touched (the caller encodes a memory barrier first).
    pub fn dispatch(&mut self, extra: Option<usize>) -> bool {
        let mut hit = false;
        for k in self.current.iter().map(|c| c.1).chain(extra) {
            hit |= !self.prior.insert(k);
        }
        hit
    }

    /// Blit: a command reading `src` and writing `dst`; true when it conflicts with an
    /// earlier command of this encoder (the caller splits the encoder first).
    pub fn blit_conflict(&self, src: &[Id], dst: &[Id]) -> bool {
        let key = |id: &Id| lookup(*id).map(|r| r.key);
        src.iter().filter_map(key).any(|k| self.writes.contains(&k))
            || dst
                .iter()
                .filter_map(key)
                .any(|k| self.writes.contains(&k) || self.reads.contains(&k))
    }

    /// Blit: records the command's accesses.
    pub fn blit_access(&mut self, src: &[Id], dst: &[Id]) {
        for &s in src {
            if let Some(k) = self.access(s, false, WHOLE)
                && !self.reads.contains(&k)
            {
                self.reads.push(k);
            }
        }
        for &d in dst {
            if let Some(k) = self.access(d, true, WHOLE)
                && !self.writes.contains(&k)
            {
                self.writes.push(k);
            }
        }
    }

    /// Emits the queued waits into encoder `raw` (before its next command).
    pub fn flush(&mut self, raw: Id) {
        let Some(me) = self.me.as_mut() else { return };
        if me.pending.is_empty() {
            return;
        }
        let mut g = self.eng.lock();
        let waits = g.core.flush(me);
        for (slot, stage) in waits {
            let fence = self.eng.fence(&mut g, slot);
            if self.kind == Kind::Render {
                let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
                // SAFETY: live render encoder and fence.
                unsafe {
                    f(
                        raw,
                        sel!("waitForFence:beforeStages:"),
                        fence,
                        render_stages(stage),
                    )
                };
            } else {
                let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
                // SAFETY: live compute or blit encoder and fence.
                unsafe { f(raw, sel!("waitForFence:"), fence) };
            }
            WAITS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Whether this encoder carries dependencies rebased after a barrier in its command buffer.
    pub fn is_rebased(&self) -> bool {
        self.me.as_ref().is_some_and(|m| m.rebased)
    }

    /// Right before `raw`'s endEncoding: updates the encoder's fence if it touched an ordered
    /// resource and gives its slot back otherwise.
    pub fn finish(&mut self, raw: Id) {
        let Some(me) = self.me.take() else { return };
        let mut g = self.eng.lock();
        if me.used
            && g.core.live(Dep {
                slot: me.slot,
                epoch: me.epoch,
            })
        {
            let fence = self.eng.fence(&mut g, me.slot);
            if self.kind == Kind::Render {
                let mut m = render_stages(WHOLE);
                if !self.meshes {
                    m &= !(8 | 16);
                }
                if self.visibility {
                    // MTLRenderStageTile: visibility results land at the end of each tile
                    m |= 4;
                }
                let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
                // SAFETY: live render encoder and fence, before its endEncoding.
                unsafe { f(raw, sel!("updateFence:afterStages:"), fence, m) };
            } else {
                let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
                // SAFETY: live compute or blit encoder and fence, before its endEncoding.
                unsafe { f(raw, sel!("updateFence:"), fence) };
            }
            UPDATES.fetch_add(1, Ordering::Relaxed);
        }
        g.core.end(&me);
    }
}

impl Drop for Enc {
    fn drop(&mut self) {
        // an encoder that never reached finish: its slot dies with it (no update was encoded)
        if let Some(me) = self.me.take() {
            let mut g = self.eng.lock();
            g.core.abort(&me);
            self.eng
                .rebasing_pending
                .store(!g.core.rebasing.is_empty(), Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: usize) -> bool {
        false
    }

    fn core() -> Core {
        Core::new(8)
    }

    fn open(c: &mut Core, cb: u64) -> Me {
        c.reserve(cb, &mut none).expect("slot")
    }

    fn waits(c: &mut Core, me: &mut Me) -> Vec<u16> {
        c.flush(me).into_iter().map(|w| w.0).collect()
    }

    #[test]
    fn raw_waits_on_the_writer_at_the_readers_stage() {
        let mut c = core();
        c.cb_new(1);
        let mut a = open(&mut c, 1);
        c.access(&mut a, 7, Hazards::Ordered, true, FRAG);
        c.end(&a);
        let mut b = open(&mut c, 1);
        c.access(&mut b, 7, Hazards::Ordered, false, PRE);
        assert_eq!(c.flush(&mut b), vec![(a.slot, PRE)]);
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        assert_eq!(
            c.flush(&mut b),
            vec![(a.slot, FRAG)],
            "only the stage not yet waited"
        );
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        assert!(c.flush(&mut b).is_empty(), "deduplicated");
    }

    #[test]
    fn reads_never_wait_on_reads() {
        let mut c = core();
        c.cb_new(1);
        let mut a = open(&mut c, 1);
        c.access(&mut a, 7, Hazards::Ordered, false, FRAG);
        c.end(&a);
        let mut b = open(&mut c, 1);
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        assert!(waits(&mut c, &mut b).is_empty());
        c.end(&b);
        let mut w = open(&mut c, 1);
        c.access(&mut w, 7, Hazards::Ordered, true, FRAG);
        let mut got = waits(&mut c, &mut w);
        got.sort();
        assert_eq!(got, vec![a.slot, b.slot], "WAR waits on every reader");
        c.end(&w);
        let mut w2 = open(&mut c, 1);
        c.access(&mut w2, 7, Hazards::Ordered, true, FRAG);
        assert_eq!(
            waits(&mut c, &mut w2),
            vec![w.slot],
            "WAW waits on the writer only"
        );
    }

    #[test]
    fn disjoint_writes_skip_each_other_but_not_reads() {
        let mut c = core();
        c.cb_new(1);
        let mut w1 = open(&mut c, 1);
        c.access_slots(&mut w1, 9, Hazards::Disjoint, FRAG);
        c.end(&w1);
        let mut w2 = open(&mut c, 1);
        c.access_slots(&mut w2, 9, Hazards::Disjoint, FRAG);
        assert!(waits(&mut c, &mut w2).is_empty());
        c.end(&w2);
        let mut sum = open(&mut c, 1);
        c.access(&mut sum, 9, Hazards::Disjoint, false, WHOLE);
        let mut got = waits(&mut c, &mut sum);
        got.sort();
        assert_eq!(got, vec![w1.slot, w2.slot], "the sum waits on every writer");
        c.end(&sum);
        let mut w3 = open(&mut c, 1);
        c.access_slots(&mut w3, 9, Hazards::Disjoint, FRAG);
        assert_eq!(
            waits(&mut c, &mut w3),
            vec![sum.slot],
            "a reused slot waits on the sum"
        );
        c.end(&w3);
        let mut w4 = open(&mut c, 1);
        c.access_slots(&mut w4, 9, Hazards::Disjoint, FRAG);
        assert_eq!(
            waits(&mut c, &mut w4),
            vec![sum.slot],
            "every writer of the phase does"
        );
        c.end(&w4);
        // a sum bound as a compute write (every compute bind is one) still waits on all writers
        let mut sum2 = open(&mut c, 1);
        c.access(&mut sum2, 9, Hazards::Disjoint, true, WHOLE);
        let mut got = waits(&mut c, &mut sum2);
        got.sort();
        let mut want = vec![sum.slot, w3.slot, w4.slot];
        want.sort();
        assert_eq!(got, want);
        c.end(&sum2);
        let mut w5 = open(&mut c, 1);
        c.access_slots(&mut w5, 9, Hazards::Disjoint, FRAG);
        assert_eq!(
            waits(&mut c, &mut w5),
            vec![sum2.slot],
            "a slot write after it waits on it"
        );
    }

    #[test]
    fn own_slot_is_never_waited_on() {
        let mut c = core();
        c.cb_new(1);
        let mut a = open(&mut c, 1);
        c.access(&mut a, 7, Hazards::Ordered, true, FRAG);
        c.access(&mut a, 7, Hazards::Ordered, false, PRE);
        c.access(&mut a, 7, Hazards::Ordered, true, PRE);
        assert!(waits(&mut c, &mut a).is_empty());
    }

    #[test]
    fn unused_slots_are_given_back() {
        let mut c = Core::new(2);
        c.cb_new(1);
        for _ in 0..10 {
            let a = open(&mut c, 1);
            c.end(&a);
        }
        assert!(!c.commit(1, 0x10), "a buffer with no used slot is not kept");
    }

    #[test]
    fn queue_order_gates_waits() {
        let mut c = core();
        c.cb_new(1);
        c.cb_new(2);
        let mut p = open(&mut c, 2);
        c.access(&mut p, 7, Hazards::Ordered, true, FRAG);
        c.end(&p);
        let mut m = open(&mut c, 1);
        c.access(&mut m, 7, Hazards::Ordered, false, FRAG);
        assert!(
            waits(&mut c, &mut m).is_empty(),
            "2 is uncommitted and not earlier"
        );
        assert_eq!(c.misorder, 1);
        c.end(&m);
        c.precedes(2, 1);
        let mut m2 = open(&mut c, 1);
        c.access(&mut m2, 7, Hazards::Ordered, false, FRAG);
        assert_eq!(
            waits(&mut c, &mut m2),
            vec![p.slot],
            "stated to commit earlier"
        );
        c.end(&m2);
        // the reverse: the prologue writes what the main buffer read: misorder, no wait
        let mut p2 = open(&mut c, 2);
        c.access(&mut p2, 7, Hazards::Ordered, true, FRAG);
        let got = waits(&mut c, &mut p2);
        assert_eq!(got, vec![p.slot], "only its own earlier encoder");
        assert_eq!(c.misorder, 3, "the main buffer's two readers");
        c.end(&p2);
        // the readers the prologue could not wait on stay: the main buffer's next write waits
        let mut m3 = open(&mut c, 1);
        c.access(&mut m3, 7, Hazards::Ordered, true, FRAG);
        let mut got = waits(&mut c, &mut m3);
        got.sort();
        let mut want = vec![m.slot, m2.slot, p2.slot];
        want.sort();
        assert_eq!(got, want, "its own readers and the prologue's write");
    }

    #[test]
    fn committed_buffers_are_waited_on_and_freed_when_done() {
        let mut c = Core::new(2);
        c.cb_new(1);
        let mut a = open(&mut c, 1);
        c.access(&mut a, 7, Hazards::Ordered, true, FRAG);
        c.end(&a);
        assert!(c.commit(1, 0x10));
        c.cb_new(2);
        let mut b = open(&mut c, 2);
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        assert_eq!(waits(&mut c, &mut b), vec![a.slot]);
        c.end(&b);
        // ring of 2: a's slot is in flight, b's too; the third reservation polls
        let mut polls = 0;
        let mut not_yet = |_: usize| {
            polls += 1;
            false
        };
        assert!(c.reserve(2, &mut not_yet).is_none(), "every slot in flight");
        assert_eq!(polls, 1);
        let mut yes = |raw: usize| raw == 0x10;
        let d = c.reserve(2, &mut yes).expect("a's buffer completed");
        assert_eq!(d.slot, a.slot);
        assert_eq!(c.take_released(), vec![0x10]);
        let mut e = d;
        c.access(&mut e, 7, Hazards::Ordered, true, FRAG);
        assert_eq!(
            waits(&mut c, &mut e),
            vec![b.slot],
            "a's dependency is dead"
        );
    }

    #[test]
    fn reset_frees_own_ended_encoders_only() {
        let mut c = Core::new(4);
        c.cb_new(1);
        let mut a = open(&mut c, 1);
        c.access(&mut a, 7, Hazards::Ordered, true, FRAG);
        c.end(&a);
        assert!(c.commit(1, 0x20));
        c.cb_new(2);
        let mut open_b = open(&mut c, 2);
        c.access(&mut open_b, 8, Hazards::Ordered, true, FRAG);
        for _ in 0..2 {
            let mut x = open(&mut c, 2);
            c.access(&mut x, 7, Hazards::Ordered, false, FRAG);
            c.end(&x);
        }
        assert!(c.reserve(2, &mut none).is_none());
        c.reset(2);
        assert!(
            c.take_released().is_empty(),
            "a running committed buffer keeps its slots"
        );
        let mut marker = c.reserve(2, &mut none).expect("free after the barrier");
        assert_ne!(marker.slot, a.slot);
        c.rebase(&marker);
        marker.used = true;
        c.end(&marker);
        let mut y = c.reserve(2, &mut none).expect("free after the barrier");
        assert_ne!(y.slot, open_b.slot);
        assert_ne!(y.slot, a.slot);
        c.access(&mut y, 7, Hazards::Ordered, true, FRAG);
        let mut got = waits(&mut c, &mut y);
        got.sort();
        let mut want = vec![a.slot, marker.slot];
        want.sort();
        assert_eq!(
            got, want,
            "the running buffer's writer and, through the marker, the reads"
        );
        c.end(&y);
        c.end(&open_b);
        c.reset_all();
        assert_eq!(c.live_keys(), 0);
    }

    #[test]
    fn dropped_buffers_kill_their_dependencies() {
        let mut c = core();
        c.cb_new(1);
        let mut a = open(&mut c, 1);
        c.access(&mut a, 7, Hazards::Ordered, true, FRAG);
        c.end(&a);
        c.drop_uncommitted(1);
        c.cb_new(2);
        let mut b = open(&mut c, 2);
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        assert!(waits(&mut c, &mut b).is_empty());
        assert_eq!(c.misorder, 0, "dead, not misordered");
    }

    #[test]
    fn ring_wraps_through_completion() {
        let mut c = Core::new(4);
        let mut done: HashSet<usize> = HashSet::new();
        let mut prev: Option<Me> = None;
        for cb in 1..=40u64 {
            c.cb_new(cb);
            for _ in 0..3 {
                let mut poll = |raw: usize| done.contains(&raw);
                let mut me = c.reserve(cb, &mut poll).unwrap_or_else(|| {
                    // all in flight: complete everything older (as the GPU would)
                    for o in 1..cb {
                        done.insert(o as usize * 16);
                    }
                    let mut poll = |raw: usize| done.contains(&raw);
                    c.reserve(cb, &mut poll).expect("freed")
                });
                c.access(&mut me, 7, Hazards::Ordered, true, FRAG);
                let w = c.flush(&mut me);
                if let Some(p) = &prev
                    && c.live(Dep {
                        slot: p.slot,
                        epoch: p.epoch,
                    })
                {
                    assert_eq!(w, vec![(p.slot, FRAG)]);
                }
                c.end(&me);
                prev = Some(Me {
                    pending: vec![],
                    waited: vec![],
                    ..me
                });
            }
            c.commit(cb, cb as usize * 16);
        }
        assert_eq!(c.misorder, 0);
    }

    /// Every encoder command of this crate that names a resource sits in a function that tells
    /// the engine (design 6: a missed entry point is a silent race). A new one fails here.
    #[test]
    fn every_resource_command_reaches_the_engine() {
        const COMMANDS: &[&str] = &[
            "Buffer:offset:",
            "Texture:atIndex:",
            "setTexture:\"",
            "ResolveTexture:",
            "VisibilityResultBuffer:",
            "attributeStride:",
            "TessellationFactorBuffer:",
            "copyFrom",
            "fillBuffer:",
            "generateMipmaps",
            "useResources:",
            "useHeaps:",
            "dispatchThreadgroups",
            "drawPrimitives:",
            "drawIndexedPrimitives:",
            "drawPatches:",
            "drawIndexedPatches:",
            "drawMeshThreadgroups",
            "resolveCounters:",
            "encodeToCommandBuffer:",
        ];
        const MARKERS: &[&str] = &[
            "self.ut",
            "ut.as_mut()",
            "self.2",
            "self.order(",
            "self.ordered",
            "self.buffer(",
            "self.texture(",
        ];
        let is_fn = |l: &str| {
            let t = l.trim_start();
            [
                "fn ",
                "pub fn ",
                "pub(crate) fn ",
                "unsafe fn ",
                "pub unsafe fn ",
            ]
            .iter()
            .any(|p| t.starts_with(p))
        };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut missed = Vec::new();
        for entry in std::fs::read_dir(&dir).expect("src") {
            let path = entry.expect("entry").path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            if !name.ends_with(".rs") || name.ends_with("_tests.rs") || name == "untracked.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("read");
            let code = text.split("#[cfg(test)]\nmod tests").next().unwrap_or("");
            match name.as_str() {
                // Metal 4 encoders (D3D12 native lists): Metal 4 tracks no hazards, their
                // commands are ordered by the barriers d12n encodes from the D3D12 barriers and
                // by the gate events between the MTL4 and classic queues, not by this engine.
                // Guard the exemption: neither file may reach a classic tracked encoder or the
                // untracked engine, and every BlitEncoder construction passes `None` as its engine.
                "mtl4cmd.rs" | "mtl4enc.rs" => {
                    let has_ident = |id: &str| {
                        code.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                            .any(|w| w == id)
                    };
                    for id in [
                        "CommandBuffer",
                        "Queue",
                        "RenderEncoder",
                        "ComputeEncoder",
                        "RenderPass",
                        "MTLRenderPassDescriptor",
                        "ut_open",
                        "opaque_begin",
                        "opaque_end",
                        "render_pass_deferred",
                        "render_pass_deferred_resolving",
                        "new_queue",
                        "command_buffer",
                    ] {
                        assert!(
                            !has_ident(id),
                            "{name}: exempted Metal 4 file names classic/engine identifier `{id}`"
                        );
                    }
                    for needle in [
                        "untracked::",
                        ".blit(",
                        "blitCommandEncoder",
                        "computeCommandEncoderWithDescriptor:",
                        "\"renderCommandEncoderWithDescriptor:\"",
                        "impl BlitEncoder",
                    ] {
                        assert!(
                            !code.contains(needle),
                            "{name}: exempted Metal 4 file contains classic/engine path `{needle}`"
                        );
                    }
                    for tail in code.split("BlitEncoder(").skip(1) {
                        let line = tail.lines().next().unwrap_or("");
                        assert!(
                            line.contains(", None)"),
                            "{name}: BlitEncoder must pass None as engine slot: BlitEncoder({line}"
                        );
                    }
                    continue;
                }
                // raw blits on its own tracked buffers, after a barrier at commit
                "counters.rs" => {
                    let flush = code
                        .split("pub(crate) fn flush_stamps")
                        .nth(1)
                        .unwrap_or("");
                    assert!(
                        flush.contains("cb.barrier()"),
                        "flush_stamps lost its barrier"
                    );
                    continue;
                }
                // opaque MetalFX encodes: carried by opaque_begin / opaque_end
                "metalfx.rs" => {
                    let n = code
                        .matches("sel!(\"encodeToCommandBuffer:\"), cb.raw)")
                        .count();
                    assert!(n >= 3, "metalfx.rs encodes");
                    assert_eq!(code.matches("cb.opaque_begin(").count(), n, "metalfx.rs");
                    assert_eq!(code.matches("cb.opaque_end(").count(), n, "metalfx.rs");
                    continue;
                }
                _ => {}
            }
            let lines: Vec<&str> = code.lines().collect();
            for (i, l) in lines.iter().enumerate() {
                if !l.contains("sel!(") {
                    continue;
                }
                let site = format!("{l}{}", lines.get(i + 1).unwrap_or(&""));
                if !COMMANDS.iter().any(|c| site.contains(c)) {
                    continue;
                }
                let start = (0..=i).rev().find(|&j| is_fn(lines[j])).unwrap_or(0);
                let end = (i + 1..lines.len())
                    .find(|&j| is_fn(lines[j]))
                    .unwrap_or(lines.len());
                let body = lines[start..end].join("\n");
                if !MARKERS.iter().any(|m| body.contains(m)) {
                    missed.push(format!("{name}:{}: {}", i + 1, lines[start].trim()));
                }
            }
            for helper in [
                "    fn buffer(&mut self, s: Sel",
                "    fn texture(&mut self, s: Sel",
            ] {
                if let Some(rest) = code.split(helper).nth(1) {
                    let body = rest.split("\n    fn ").next().unwrap_or("");
                    assert!(
                        body.contains("u.bind("),
                        "{name}: {helper} skips the engine"
                    );
                }
            }
        }
        assert!(
            missed.is_empty(),
            "commands outside the engine: {missed:#?}"
        );
    }

    #[test]
    fn key_states_are_pruned() {
        let mut c = Core::new(2);
        c.prune_at = 16;
        c.prune_min = 16;
        c.cb_new(1);
        for k in 0..100usize {
            let mut a = open(&mut c, 1);
            c.access(&mut a, k, Hazards::Ordered, true, FRAG);
            c.end(&a);
            c.drop_uncommitted(1);
            c.cb_new(1);
        }
        let _ = open(&mut c, 1);
        assert!(c.live_keys() < 20, "{} keys kept", c.live_keys());
    }

    #[test]
    fn reset_keys_survive_the_prune_until_rebased() {
        let mut c = Core::new(2);
        c.prune_at = 1;
        c.prune_min = 1;
        c.cb_new(1);
        for k in [7, 8] {
            let mut a = open(&mut c, 1);
            c.access(&mut a, k, Hazards::Ordered, true, FRAG);
            c.end(&a);
        }
        assert!(c.reserve(1, &mut none).is_none());
        c.reset(1);
        let mut marker = c.reserve(1, &mut none).expect("free after the barrier");
        assert_eq!(c.live_keys(), 2, "not pruned before the rebase");
        c.rebase(&marker);
        marker.used = true;
        c.end(&marker);
        assert!(c.commit(1, 0x10));
        c.cb_new(2);
        let mut b = open(&mut c, 2);
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        assert_eq!(
            waits(&mut c, &mut b),
            vec![marker.slot],
            "through the marker"
        );
    }

    #[test]
    fn aborted_rebased_marker_transfers_deps_to_next_encoder() {
        let mut c = Core::new(2);
        c.prune_at = 1;
        c.prune_min = 1;
        c.cb_new(1);
        for k in [7, 8] {
            let mut a = open(&mut c, 1);
            c.access(&mut a, k, Hazards::Ordered, true, FRAG);
            c.end(&a);
        }
        assert!(c.reserve(1, &mut none).is_none());
        c.reset(1);
        let mut failed = c.reserve(1, &mut none).expect("free after the barrier");
        c.rebase(&failed);
        failed.used = true;
        failed.rebased = true;
        // Metal returned nil for `failed`: abort frees its slot and keeps `rebasing_cb` scoped to CB1.
        c.abort(&failed);
        assert!(
            c.needs_rebase(1),
            "aborted rebased marker must keep rebasing_cb == Some(1)"
        );
        assert!(
            !c.needs_rebase(2),
            "another command buffer must not see CB1's pending rebase"
        );
        // Next encoder opens in the same command buffer (even past prune_at=1): keys survive
        // and rebase onto the replacement marker.
        let mut next = c.reserve(1, &mut none).expect("replacement marker");
        assert_eq!(c.live_keys(), 2, "keys not pruned while rebasing");
        c.rebase(&next);
        next.used = true;
        next.rebased = true;
        c.end(&next);
        assert!(!c.needs_rebase(1));
        assert!(c.commit(1, 0x10));
        c.cb_new(2);
        let mut b = open(&mut c, 2);
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        assert_eq!(
            waits(&mut c, &mut b),
            vec![next.slot],
            "later buffer must wait on replacement marker"
        );
        assert_eq!(c.misorder, 0);
    }

    #[test]
    fn aborted_rebased_marker_as_last_encoder_sealed_before_cb2() {
        // Scenario: aborted marker was CB1's last user encoder; CB1 seals with a replacement
        // marker encoder before commit so CB1 stays retained and CB2 waits on CB1's marker.
        let mut c = Core::new(2);
        c.prune_at = 1;
        c.prune_min = 1;
        c.cb_new(1);
        for k in [7, 8] {
            let mut a = open(&mut c, 1);
            c.access(&mut a, k, Hazards::Ordered, true, FRAG);
            c.end(&a);
        }
        assert!(c.reserve(1, &mut none).is_none());
        c.reset(1);
        let mut failed = c.reserve(1, &mut none).expect("slot after reset");
        c.rebase(&failed);
        failed.used = true;
        failed.rebased = true;
        c.abort(&failed);
        assert!(c.needs_rebase(1));

        // Seal before CB1 commits (mirrors CommandBuffer::seal_rebase_marker).
        let mut seal = c.reserve(1, &mut none).expect("seal marker slot");
        assert!(c.needs_rebase(1));
        c.rebase(&seal);
        seal.used = true;
        seal.rebased = true;
        c.end(&seal);
        assert!(!c.needs_rebase(1));
        assert!(
            c.commit(1, 0x10),
            "CB1 must stay retained for its seal marker"
        );

        c.cb_new(2);
        let mut b = open(&mut c, 2);
        assert!(!c.needs_rebase(2));
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        assert_eq!(
            waits(&mut c, &mut b),
            vec![seal.slot],
            "CB2 must wait on CB1's seal marker"
        );
        assert_eq!(c.misorder, 0);

        // Also verify defensive commit without seal: clears rebasing_cb and increments misorder
        // rather than letting CB3 steal CB2's aborted rebase.
        let mut c2 = Core::new(2);
        c2.cb_new(1);
        for k in [7, 8] {
            let mut a = open(&mut c2, 1);
            c2.access(&mut a, k, Hazards::Ordered, true, FRAG);
            c2.end(&a);
        }
        c2.reset(1);
        let mut f = c2.reserve(1, &mut none).expect("slot");
        c2.rebase(&f);
        f.used = true;
        f.rebased = true;
        c2.abort(&f);
        assert!(c2.needs_rebase(1));
        assert!(!c2.commit(1, 0x10));
        assert!(c2.rebasing.is_empty());
        assert_eq!(c2.misorder, 1);
    }

    #[test]
    fn a_cut_command_buffer_goes_on_after_its_first_part() {
        let mut c = Core::new(8);
        c.cb_new(1);
        c.cb_new(2);
        c.precedes(2, 1); // a prologue
        let mut p = open(&mut c, 2);
        c.access(&mut p, 7, Hazards::Ordered, true, FRAG);
        c.end(&p);
        let mut a = open(&mut c, 1);
        c.access(&mut a, 8, Hazards::Ordered, true, FRAG);
        c.end(&a);
        c.cb_after(3, 1);
        let mut b = open(&mut c, 3);
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        c.access(&mut b, 8, Hazards::Ordered, false, FRAG);
        let mut got = waits(&mut c, &mut b);
        got.sort();
        let mut want = vec![p.slot, a.slot];
        want.sort();
        assert_eq!(got, want, "the prologue and the part before the cut");
        assert_eq!(c.misorder, 0);
        c.end(&b);
    }

    #[test]
    fn concurrent_uncommitted_cb_cannot_steal_aborted_rebase() {
        // Scenario: CB1 has an aborted rebased marker (rebasing_cb == Some(1)). Another
        // uncommitted CB (e.g. prologue CB2 ordered before CB1) opens an encoder before CB1
        // seals: CB2 must NOT steal CB1's pending rebase, and CB1's replacement marker must still
        // inherit CB1's killed dependencies.
        let mut c = Core::new(3);
        c.prune_at = 1;
        c.prune_min = 1;
        c.cb_new(1);
        c.cb_new(2);
        c.precedes(2, 1);
        // Fill the ring with CB1's ended encoders.
        for k in [10, 11, 12] {
            let mut a = open(&mut c, 1);
            c.access(&mut a, k, Hazards::Ordered, true, FRAG);
            c.end(&a);
        }
        assert!(c.reserve(1, &mut none).is_none());
        c.reset(1);
        let mut failed = c.reserve(1, &mut none).expect("slot after reset");
        c.rebase(&failed);
        failed.used = true;
        failed.rebased = true;
        c.abort(&failed);
        assert!(c.needs_rebase(1));

        // Uncommitted CB2 opens an encoder: must NOT steal CB1's rebase.
        let p = c.reserve(2, &mut none).expect("cb2 slot");
        assert!(!c.needs_rebase(2));
        c.end(&p);
        assert!(
            c.needs_rebase(1),
            "CB2 must not have cleared CB1's rebasing_cb"
        );

        // CB1 opens its replacement marker and inherits all 3 pre-barrier keys.
        let mut marker = c.reserve(1, &mut none).expect("cb1 marker");
        assert!(c.needs_rebase(1));
        c.rebase(&marker);
        marker.used = true;
        marker.rebased = true;
        c.end(&marker);
        assert!(!c.needs_rebase(1));
        assert!(c.commit(1, 0x10));

        // Later CB3 reading key 10 waits on CB1's marker (never on CB2).
        c.cb_new(3);
        let mut b = open(&mut c, 3);
        c.access(&mut b, 10, Hazards::Ordered, false, FRAG);
        assert_eq!(waits(&mut c, &mut b), vec![marker.slot]);
        assert_eq!(c.misorder, 0);
    }

    #[test]
    fn cb2_ring_exhaustion_without_slots_does_not_steal_cb1_rebase() {
        // Scenario (RP8b #3): CB1 has a pending aborted rebase; CB2 has NO ended slots, hits ring
        // exhaustion (`reset(2)` frees nothing), then opens `m2` after a committed CB finishes.
        // CB2 must NOT steal CB1's pending rebase.
        let mut c = Core::new(2);
        c.prune_at = 1;
        c.prune_min = 1;
        c.cb_new(1);
        c.cb_new(2);
        c.cb_new(9); // committed CB holding slot 1
        let mut a1 = open(&mut c, 1);
        c.access(&mut a1, 10, Hazards::Ordered, true, FRAG);
        c.end(&a1);
        let mut a9 = open(&mut c, 9);
        c.access(&mut a9, 99, Hazards::Ordered, true, FRAG);
        c.end(&a9);
        assert!(c.commit(9, 0x99));

        // CB1 resets its own slot 0, opens m1, aborts m1 -> rebasing holds CB1's Dep(m1).
        c.reset(1);
        let mut m1 = c.reserve(1, &mut none).expect("slot 0");
        c.rebase(&m1);
        m1.used = true;
        m1.rebased = true;
        c.abort(&m1);
        assert!(c.needs_rebase(1));

        // CB2 has no ended slots: reset(2) frees nothing and must not set needs_rebase(2).
        c.reset(2);
        assert!(!c.needs_rebase(2));
        assert!(c.needs_rebase(1));

        // CB9 finishes so CB2 reserves slot 1; calling rebase(&m2) is a no-op (and Engine::open
        // gates on needs_rebase(2) == false anyway), leaving CB1's rebase intact.
        let mut done9 = |raw: usize| raw == 0x99;
        let m2 = c.reserve(2, &mut done9).expect("cb2 gets slot 1");
        assert!(!c.needs_rebase(2));
        c.rebase(&m2);
        c.end(&m2);
        assert!(c.needs_rebase(1), "CB1 rebase must survive CB2 exhaustion");

        // CB1 seals its replacement marker and commits; CB3 waits on CB1's marker.
        let mut seal1 = c.reserve(1, &mut none).expect("cb1 seal");
        c.rebase(&seal1);
        seal1.used = true;
        seal1.rebased = true;
        c.end(&seal1);
        assert!(c.commit(1, 0x10));

        c.cb_new(3);
        let mut b = open(&mut c, 3);
        c.access(&mut b, 10, Hazards::Ordered, false, FRAG);
        assert_eq!(waits(&mut c, &mut b), vec![seal1.slot]);
        assert_eq!(c.misorder, 0);
    }

    #[test]
    fn reset_of_cb2_while_cb1_rebasing_keeps_both_isolated() {
        // Scenario (RP8b #3): CB1 has an aborted rebased marker (keys 10, 11); CB2 also has an
        // ended encoder (key 20) and hits ring exhaustion (`reset(2)`). Neither CB clobbers or
        // steals the other's killed dependencies.
        let mut c = Core::new(3);
        c.prune_at = 1;
        c.prune_min = 1;
        c.cb_new(1);
        c.cb_new(2);

        for k in [10, 11] {
            let mut a1 = open(&mut c, 1);
            c.access(&mut a1, k, Hazards::Ordered, true, FRAG);
            c.end(&a1);
        }
        let mut a2 = open(&mut c, 2);
        c.access(&mut a2, 20, Hazards::Ordered, true, FRAG);
        c.end(&a2);
        assert!(c.reserve(1, &mut none).is_none());

        // CB1 resets slots 0..1 -> m1 -> aborts m1.
        c.reset(1);
        let mut m1 = c.reserve(1, &mut none).expect("cb1 slot");
        c.rebase(&m1);
        m1.used = true;
        m1.rebased = true;
        c.abort(&m1);
        assert!(c.needs_rebase(1));

        // Now CB2 resets slot 2 while CB1 still has pending rebase.
        c.reset(2);
        assert!(c.needs_rebase(1), "reset(2) must not clobber CB1");
        assert!(c.needs_rebase(2), "reset(2) must record CB2");

        // CB2 rebases ONLY key 20 onto m2, leaving CB1's keys 10..11 untouched.
        let mut m2 = c.reserve(2, &mut none).expect("cb2 marker");
        c.rebase(&m2);
        m2.used = true;
        m2.rebased = true;
        c.end(&m2);
        assert!(!c.needs_rebase(2));
        assert!(c.needs_rebase(1), "CB2 rebase must not clear CB1");
        assert!(c.commit(2, 0x20));

        // CB1 now seals its replacement marker for keys 10..11 and commits.
        let mut seal1 = c.reserve(1, &mut none).expect("cb1 seal");
        c.rebase(&seal1);
        seal1.used = true;
        seal1.rebased = true;
        c.end(&seal1);
        assert!(!c.needs_rebase(1));
        assert!(c.commit(1, 0x10));

        // CB3 reading key 10 waits ONLY on CB1's seal1; reading key 20 waits ONLY on CB2's m2.
        c.cb_new(3);
        let mut r10 = open(&mut c, 3);
        c.access(&mut r10, 10, Hazards::Ordered, false, FRAG);
        assert_eq!(waits(&mut c, &mut r10), vec![seal1.slot]);
        c.end(&r10);

        // CB4 reading key 20 (slot 2 was used by r10 so give r10's CB3 uncommitted drop first).
        c.drop_uncommitted(3);
        c.cb_new(4);
        let mut r20 = open(&mut c, 4);
        c.access(&mut r20, 20, Hazards::Ordered, false, FRAG);
        assert_eq!(waits(&mut c, &mut r20), vec![m2.slot]);
        assert_eq!(c.misorder, 0);
    }

    #[test]
    fn substitute_replaces_buffer_in_both_orders_with_commit() {
        // Order 1: commit(orig) then substitute(sub).
        let mut c = Core::new(2);
        c.cb_new(1);
        let mut a = open(&mut c, 1);
        c.access(&mut a, 7, Hazards::Ordered, true, FRAG);
        c.end(&a);
        assert!(c.commit(1, 0x10));
        assert_eq!(c.substitute(1, 0x20), vec![a.slot]);
        assert_eq!(c.take_released(), vec![0x10], "original released");
        c.cb_new(2);
        let mut b = open(&mut c, 2);
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        assert_eq!(waits(&mut c, &mut b), vec![a.slot]);
        c.end(&b);
        // Polling orig never frees the slot; polling sub frees it and releases sub.
        let mut poll_orig = |raw: usize| raw == 0x10;
        assert!(c.reserve(2, &mut poll_orig).is_none());
        let mut poll_sub = |raw: usize| raw == 0x20;
        let reused = c.reserve(2, &mut poll_sub).expect("sub completed");
        assert_eq!(reused.slot, a.slot);
        assert_eq!(c.take_released(), vec![0x20]);

        // Order 2: substitute(sub) then commit(orig).
        let mut c = Core::new(2);
        c.cb_new(1);
        let mut a = open(&mut c, 1);
        c.access(&mut a, 7, Hazards::Ordered, true, FRAG);
        c.end(&a);
        assert_eq!(c.substitute(1, 0x30), vec![a.slot]);
        assert!(c.take_released().is_empty());
        assert!(!c.commit(1, 0x10), "late commit does not overwrite sub");
        c.cb_new(2);
        let mut b = open(&mut c, 2);
        c.access(&mut b, 7, Hazards::Ordered, false, FRAG);
        assert_eq!(waits(&mut c, &mut b), vec![a.slot]);
        c.end(&b);
        let mut poll_orig = |raw: usize| raw == 0x10;
        assert!(c.reserve(2, &mut poll_orig).is_none());
        let mut poll_sub = |raw: usize| raw == 0x30;
        let reused = c.reserve(2, &mut poll_sub).expect("sub completed");
        assert_eq!(reused.slot, a.slot);
        assert_eq!(c.take_released(), vec![0x30]);

        // Empty serial (no used slots): substitute drops entry and later commit is a no-op.
        let mut c = Core::new(2);
        c.cb_new(1);
        let a = open(&mut c, 1);
        c.end(&a);
        assert!(c.substitute(1, 0x40).is_empty());
        assert!(!c.commit(1, 0x10));
    }
}
