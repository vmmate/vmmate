//! Frame copy queue (FQ1, `VMMATE_FRAME_COPY_QUEUE`, docs/designs/present-desktop.md §"Frame
//! copy queue"): the ordering rules of vmmate-gpu's zero-copy Present when its CPU-gated copy runs
//! on a queue of its own, and a model that checks them.
//!
//! Today (the frame route, `present_zero_copy`) the gated copy into the reader's memory sits on the
//! executor's queue: the command buffer signals `reached`, waits for the presenter thread's `go`
//! and copies. The render queue idles for one CPU wake-up per Present. With the copy queue on:
//!
//! 1. The render queue blits the presented rectangle into a *snapshot*, one of [`SLOTS`]
//!    executor-owned textures, at the end of the frame's own command buffer. No wait (see 3).
//! 2. The frame's batch signals the copy's number on the `ready` event after the snapshot blit. A
//!    command buffer on the copy queue waits on the GPU for `ready`, signals `reached`, waits for
//!    `go` and copies the snapshot into the reader's memory, then signals the copy's number on the
//!    `done` event. The presenter thread's wake-up now stalls only the copy queue.
//! 3. Copy `k` uses slot `k % SLOTS`. Its snapshot write waits on the GPU for the slot's previous
//!    copy only when the CPU has not seen its `done` yet ([`Slots::acquire`]); with `SLOTS` =
//!    the deepest Present queue + 1 (LQ1's [`crate::latency::MAX_DEPTH`], 3, when
//!    `VMMATE_FRAME_LATENCY` deepens it) the Present throttle has already waited for it, so the
//!    wait is never encoded in practice and the render queue never waits on the CPU.
//! 4. A copy whose command buffer failed or was dropped still gets its `done`: the copy queue
//!    signals on the CPU, in queue order, once a buffer ended in any way, so later slot waits
//!    cannot time out.
//! 5. Presents that stay on the old route ([`Route::Fallback`]) share the presenter's gate event
//!    with the copy queue, whose `reached`/`go` values are one counter. Such a gated buffer on the
//!    render queue first waits for the last committed copy's `done`, so its `reached` never
//!    passes an earlier copy's `go`.
//! 6. A frame whose batch failed still gets its `ready`, in the same way, so the copy queue goes
//!    on. The presenter thread watches the frame's batch: once it failed, it fails the publication,
//!    since the snapshot does not hold the frame. Once the GPU is known hung, Presents keep the old route
//!    ([`Fallback::Hung`]), which fails fast.
//! 7. Snapshots are keyed by the image's size and format ([`SnapCache`]): one ring per key, freed
//!    with the images that presented into it, so swap chains of different sizes never remake each
//!    other's snapshots.
//! 8. The copy is encoded before the snapshot: an encode error before its gate uses no copy number
//!    and puts nothing on the render queue, and a Present whose copy was not encoded skips the
//!    snapshot blit.
//!
//! Why a snapshot instead of a write-hazard wait on the presented texture: a Direct3D 11 swap
//! chain has one back buffer (vmmate-d3d `get_buffer`: buffer 0 is always the same texture), so
//! the next frame writes the copied texture every frame and a hazard wait would bring the CPU
//! round trip back at its first write. The snapshot costs one GPU blit of the presented
//! rectangle (1080p BGRA: 8.3 MB read + write) and needs no tracking of what the executor
//! writes.
//!
//! [`sim`] is a timed model of both routes (render queue, copy queue, presenter thread, app
//! throttle, reader lock) that the tests and the `copyq` fuzz target drive.

use alloc::vec::Vec;

/// Snapshot textures: one per Present that may be outstanding at the deepest queue (LQ1's
/// [`crate::latency::MAX_DEPTH`]) plus the one being encoded (vmmate-gpu asserts it).
pub const SLOTS: usize = crate::latency::MAX_DEPTH as usize + 1;
/// vmmate-gpu's `present::MAX_QUEUED` (the queue depth without LQ1), mirrored for the model.
pub const MAX_QUEUED: u64 = crate::latency::BASE_DEPTH;

const _: () = assert!(SLOTS as u64 == crate::latency::MAX_DEPTH + 1 && MAX_QUEUED < SLOTS as u64);

/// The switch: `VMMATE_FRAME_COPY_QUEUE=1` turns the copy queue on and `=0` off; unset, the
/// `copyq` member of a `VMMATE_GPU_PASSES` list turns it on. Off by default.
pub fn switch(frame_copy_queue: Option<&str>, gpu_passes: Option<&str>) -> bool {
    match frame_copy_queue.map(str::trim) {
        Some("1") | None => true,
        Some("0") => false,
        _ => gpu_passes.is_some_and(|l| l.split(',').any(|w| w.trim() == "copyq")),
    }
}

/// Why a Present stays on the old route although the switch is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// The copy queue or its shared events could not be created (waits are always bounded on the
    /// CPU; this variant is retained for public API compatibility).
    NoBoundedWait,
    /// A staged Present (32-bit process without NX_COMPAT): phase 1 keeps it as it is.
    Staged,
    /// The GPU is known hung, or the executor stopped: the old route fails fast (rule 6).
    Hung,
}

/// Where a zero-copy Present's gated copy runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// The switch is off: today's route.
    Off,
    CopyQueue,
    Fallback(Fallback),
}

pub fn route(on: bool, available: bool, staged: bool, hung: bool) -> Route {
    if !on {
        Route::Off
    } else if hung {
        Route::Fallback(Fallback::Hung)
    } else if !available {
        Route::Fallback(Fallback::NoBoundedWait)
    } else if staged {
        Route::Fallback(Fallback::Staged)
    } else {
        Route::CopyQueue
    }
}

/// The snapshot ring: which copy last used each slot.
#[derive(Clone, Debug)]
pub struct Slots {
    n: usize,
    last: [u64; SLOTS],
}

impl Default for Slots {
    fn default() -> Slots {
        Slots::new(SLOTS)
    }
}

impl Slots {
    /// `n` slots (1..=[`SLOTS`]; fewer only for the model's negative tests).
    pub fn new(n: usize) -> Slots {
        Slots {
            n: n.clamp(1, SLOTS),
            last: [0; SLOTS],
        }
    }

    /// The slot of copy number `k` in a ring of [`SLOTS`] (what [`Slots::default`] uses).
    pub fn slot(k: u64) -> usize {
        (k % SLOTS as u64) as usize
    }

    fn slot_of(&self, k: u64) -> usize {
        (k % self.n as u64) as usize
    }

    /// Copy number `k` (1, 2, 3, ... in commit order) takes its slot; returns the slot and the
    /// copy number its snapshot write must wait for on the GPU: the slot's previous copy, when
    /// `done` (the CPU's latest read of the done event) has not reached it yet.
    pub fn acquire(&mut self, k: u64, done: u64) -> (usize, Option<u64>) {
        let s = self.slot_of(k);
        let prev = core::mem::replace(&mut self.last[s], k);
        (s, (prev > done).then_some(prev))
    }
}

/// The part of a `size` texture the snapshot copies: the whole texture when the Present scales
/// or converts it (`whole`), else the bounding box of the copied rectangles (x, y, w, h),
/// clipped to the texture. None: nothing to copy.
pub fn snapshot_box(
    size: (u32, u32),
    whole: bool,
    rects: &[(u32, u32, u32, u32)],
) -> Option<(u32, u32, u32, u32)> {
    if size.0 == 0 || size.1 == 0 {
        return None;
    }
    if whole {
        return Some((0, 0, size.0, size.1));
    }
    let mut b: Option<(u32, u32, u32, u32)> = None;
    for &(x, y, w, h) in rects {
        let x1 = (u64::from(x) + u64::from(w)).min(u64::from(size.0)) as u32;
        let y1 = (u64::from(y) + u64::from(h)).min(u64::from(size.1)) as u32;
        if x >= x1 || y >= y1 {
            continue;
        }
        b = Some(match b {
            None => (x, y, x1, y1),
            Some((a, c, d, e)) => (a.min(x), c.min(y), d.max(x1), e.max(y1)),
        });
    }
    b.map(|(x0, y0, x1, y1)| (x0, y0, x1 - x0, y1 - y0))
}

/// Snapshot rings by image size and format: one ring of [`SLOTS`] textures per key,
/// so swap chains of different sizes or formats never remake each other's snapshots on every
/// Present. A ring belongs to the presented images (`owner`: their object ids) that used it and
/// is freed once they are all destroyed (a swap chain destroyed, or its buffers remade by a
/// resize), or once it went [`SnapCache::IDLE`] copies without use; at most
/// [`SnapCache::MAX_RINGS`] live, the least recently used goes first. A freed texture stays
/// alive in the command buffers and Presents that still use it. Copy `k` uses slot
/// `Slots::slot(k)` of its key's ring: [`Slots::acquire`] stays global, so its wait covers the
/// ring's previous user too (an earlier or the same copy number; `done` signals in order).
#[derive(Clone, Debug)]
pub struct SnapCache<K, T> {
    rings: Vec<Ring<K, T>>,
}

#[derive(Clone, Debug)]
struct Ring<K, T> {
    key: K,
    owners: Vec<u32>,
    slots: [Option<T>; SLOTS],
    used: u64,
}

impl<K, T> Default for SnapCache<K, T> {
    fn default() -> SnapCache<K, T> {
        SnapCache { rings: Vec::new() }
    }
}

impl<K: Copy + PartialEq, T: Clone> SnapCache<K, T> {
    /// Rings kept at most.
    pub const MAX_RINGS: usize = 4;
    /// Copies (about 10 s at 60 Presents a second) after which an unused ring is freed.
    pub const IDLE: u64 = 600;
    /// Owners remembered per ring; more (images of one size made and destroyed over and over)
    /// leave the ring to the idle rule.
    const MAX_OWNERS: usize = 8;

    /// The snapshot texture in `slot` (`Slots::slot(number)`) for copy `number` of an image
    /// `owner` keyed `key`; `make` makes it when the ring has none in that slot yet.
    pub fn get<E>(
        &mut self,
        (key, owner): (K, u32),
        slot: usize,
        number: u64,
        make: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        self.rings
            .retain(|r| r.key == key || number.saturating_sub(r.used) < Self::IDLE);
        let i = match self.rings.iter().position(|r| r.key == key) {
            Some(i) => i,
            None => {
                if self.rings.len() >= Self::MAX_RINGS
                    && let Some(lru) = (0..self.rings.len()).min_by_key(|&i| self.rings[i].used)
                {
                    self.rings.swap_remove(lru);
                }
                self.rings.push(Ring {
                    key,
                    owners: Vec::new(),
                    slots: core::array::from_fn(|_| None),
                    used: number,
                });
                self.rings.len() - 1
            }
        };
        let r = &mut self.rings[i];
        r.used = number;
        if !r.owners.contains(&owner) && r.owners.len() < Self::MAX_OWNERS {
            r.owners.push(owner);
        }
        let slot = &mut r.slots[slot % SLOTS];
        if let Some(t) = slot {
            return Ok(t.clone());
        }
        let t = make()?;
        *slot = Some(t.clone());
        Ok(t)
    }

    /// Image `owner` was destroyed: rings left without an owner are freed. Returns how many.
    pub fn forget(&mut self, owner: u32) -> usize {
        let before = self.rings.len();
        for r in &mut self.rings {
            r.owners.retain(|&o| o != owner);
        }
        self.rings.retain(|r| !r.owners.is_empty());
        before - self.rings.len()
    }

    /// Rings alive.
    pub fn rings(&self) -> usize {
        self.rings.len()
    }
}

/// A timed model of the frame route, both ways. Every time is in microseconds. One Present per
/// frame; frames are simulated in order and every queue runs its work in commit order, so each
/// time follows from earlier ones.
pub mod sim {
    use super::{MAX_QUEUED, Slots, SnapCache};
    pub use crate::latency::MAX_DEPTH;
    use alloc::vec;
    use alloc::vec::Vec;

    /// The model's switches. [`Knobs::product`] is what vmmate-gpu does; the others exist so
    /// the negative tests can show each rule is needed.
    #[derive(Clone, Copy, Debug)]
    pub struct Knobs {
        /// The copy queue (false: today's route).
        pub on: bool,
        /// Snapshot slots (1..=SLOTS).
        pub slots: usize,
        /// Rule 3: the snapshot write waits for the slot's previous copy.
        pub slot_wait: bool,
        /// The app waits while more than `depth` Presents are outstanding.
        pub throttle: bool,
        /// The Present queue depth: [`MAX_QUEUED`], or LQ1's up to [`MAX_DEPTH`].
        pub depth: u64,
        /// Rule 5: a fallback gated buffer waits for the last copy.
        pub fallback_wait: bool,
        /// Rule 4: the presenter signals a failed copy's `done` on the CPU.
        pub cpu_done: bool,
        /// Rule 6: the presenter signals a failed frame's `ready` on the CPU.
        pub cpu_ready: bool,
        /// Rule 6: a copy whose frame batch failed is not published.
        pub fail_stale: bool,
        /// Snapshots by chain ([`super::SnapCache`]); false: one texture per slot, made again
        /// whenever another chain uses it.
        pub keyed: bool,
        /// A Present with an encode error still uses a copy number (false in the product: the
        /// copy buffer is dropped and the number stays free).
        pub number_on_error: bool,
    }

    impl Knobs {
        pub fn product(on: bool) -> Knobs {
            Knobs {
                on,
                slots: super::SLOTS,
                slot_wait: true,
                throttle: true,
                depth: MAX_QUEUED,
                fallback_wait: true,
                cpu_done: true,
                cpu_ready: true,
                fail_stale: true,
                keyed: true,
                number_on_error: false,
            }
        }
    }

    /// One frame and its Present. The swap chain's buffer count does not enter the model: every
    /// write to a back buffer (one for a blit-model or Direct3D 11 chain, 2-3 for a flip chain)
    /// is render-queue work, in queue order with the snapshot blit, so the snapshot of frame n
    /// holds frame n whichever buffer it rendered into.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Frame {
        /// App thread time to encode the frame.
        pub encode: u64,
        /// The frame's GPU work.
        pub gpu: u64,
        /// The presenter thread's wake-up after `reached` (0 to 20 ms).
        pub wake: u64,
        /// One blit of the presented rectangle (the snapshot and the copy each take this).
        pub copy: u64,
        /// A staged Present (stays on the old route).
        pub staged: bool,
        /// The Present's copy fails (its command buffer errors; nothing is published).
        pub fail: bool,
        /// The frame's own batch fails (device loss, an error once the GPU is hung): it never
        /// signals `ready` and its snapshot does not hold the frame. The old route copies the
        /// texture as it is and publishes it, as it always did.
        pub frame_fail: bool,
        /// An encode error before the gate (the sink's memory cannot be mapped, no presenter):
        /// no Present.
        pub encode_error: bool,
        /// The swap chain presenting (its own size and format).
        pub chain: u8,
        /// The chain's images are destroyed after this frame (the chain destroyed, or its
        /// buffers remade by a resize).
        pub release: bool,
    }

    /// GPU-side bound of the slot wait (`GATE_TIMEOUT_S`): a wait that is never signalled
    /// fails its buffer after this.
    pub const TIMEOUT: u64 = 5_000_000;
    /// The presenter's poll of a job's command buffers while it waits for `reached`
    /// (`REACHED_POLL`).
    pub const POLL: u64 = 50_000;

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Report {
        /// Render-queue time spent waiting for something the presenter thread (the CPU)
        /// releases, on copy-queue Presents.
        pub render_cpu_stall: u64,
        /// The same on old-route Presents (today's bubble).
        pub render_gate_idle: u64,
        /// Copies that read a snapshot slot while it was written.
        pub torn: u32,
        /// Copies whose slot held another frame when they read it (overwritten too early).
        pub wrong_frame: u32,
        /// Writes to the reader's memory outside its lock.
        pub unlocked_writes: u32,
        /// A Present's `reached` signalled before the previous Present's `go`.
        pub gate_order: u32,
        /// Slot waits or copy-queue waits for a frame that hit the GPU timeout.
        pub timeouts: u32,
        /// Copy-queue Presents published although their frame's batch failed (the snapshot
        /// held another frame).
        pub stale: u32,
        /// Most Presents outstanding when the app went on.
        pub max_outstanding: u64,
        /// Frames published, in order.
        pub published: Vec<u32>,
        /// Snapshot textures made.
        pub snapshots_made: u32,
        /// Most snapshot rings alive at once, and those alive at the end.
        pub max_rings: usize,
        pub rings: usize,
        /// Time the last Present completed.
        pub end: u64,
    }

    impl Report {
        /// The invariants every product configuration keeps.
        pub fn check(&self, k: &Knobs) -> Result<(), &'static str> {
            if self.torn != 0 {
                return Err("a copy read a snapshot while it was written");
            }
            if self.wrong_frame != 0 {
                return Err("a copy read another frame than its own");
            }
            if self.unlocked_writes != 0 {
                return Err("the reader's memory was written outside its lock");
            }
            if self.gate_order != 0 {
                return Err("a gate's reached passed an earlier go");
            }
            if self.timeouts != 0 {
                return Err("a GPU wait timed out");
            }
            if self.stale != 0 {
                return Err("a copy of a failed frame was published");
            }
            if k.throttle && self.max_outstanding > k.depth {
                return Err("more than depth Presents outstanding");
            }
            if k.on && k.throttle && self.render_cpu_stall != 0 {
                return Err("the render queue waited on the CPU");
            }
            if self.published.windows(2).any(|w| w[0] >= w[1]) {
                return Err("published frames out of order");
            }
            Ok(())
        }
    }

    struct Access {
        /// The snapshot texture.
        tex: u32,
        start: u64,
        end: u64,
        frame: u32,
    }

    /// Runs `frames` through the model.
    pub fn run(k: &Knobs, frames: &[Frame]) -> Report {
        let mut r = Report::default();
        let mut slots = Slots::new(k.slots);
        // the snapshot textures (ids from 1): by chain (keyed), or one per slot made again
        // whenever another chain uses it (the previous code)
        let mut cache: SnapCache<u8, u32> = SnapCache::default();
        let mut flat: [Option<(u8, u32)>; super::SLOTS] = [None; super::SLOTS];
        let (mut app, mut render_free, mut copy_free, mut pres_free) = (0u64, 0u64, 0u64, 0u64);
        // per Present (index n): when the presenter counted it complete
        let mut completion: Vec<u64> = Vec::with_capacity(frames.len());
        // per copy number (index 0 unused): when `done` reached it (u64::MAX: never)
        let mut done_t: Vec<u64> = vec![0];
        let mut done_seen = 0usize;
        let mut last_go = 0u64;
        let (mut writes, mut reads) = (Vec::new(), Vec::new());
        let slack = |w: u64| w / 2 + 1;
        for (n, f) in frames.iter().enumerate() {
            let frame = n as u32;
            let commit = app.saturating_add(f.encode);
            app = commit;
            let work_end = render_free.max(commit).saturating_add(f.gpu);
            let on = k.on && !f.staged;
            let numbered = on && (!f.encode_error || k.number_on_error);
            let (tex, wait, number) = if numbered {
                // the done value the CPU sees at encode time (done is monotonic in the number)
                let copies = done_t.len() - 1;
                while done_seen < copies && done_t[done_seen + 1] <= commit {
                    done_seen += 1;
                }
                let number = copies as u64 + 1;
                let (slot, wait) = slots.acquire(number, done_seen as u64);
                let made = &mut r.snapshots_made;
                let tex = if k.keyed {
                    cache
                        .get((f.chain, u32::from(f.chain)), slot, number, || {
                            *made += 1;
                            Ok::<u32, ()>(*made)
                        })
                        .unwrap_or(0)
                } else {
                    let s = &mut flat[slot];
                    match *s {
                        Some((c, t)) if c == f.chain => t,
                        _ => {
                            *made += 1;
                            *s = Some((f.chain, *made));
                            *made
                        }
                    }
                };
                (tex, wait, number)
            } else {
                (0, None, 0)
            };
            if f.encode_error {
                // no Present (an encode error before the gate): the copy buffer is dropped
                // uncommitted and nothing reaches the render queue (no snapshot blit).
                // `number_on_error`: the copy's number is used anyway, its buffer only
                // signalling done (the previous code)
                render_free = work_end;
                if numbered {
                    copy_free = copy_free.max(commit);
                    done_t.push(copy_free);
                    r.end = r.end.max(copy_free);
                }
                if f.release {
                    cache.forget(u32::from(f.chain));
                }
                continue;
            }
            let (reached, go, copy_end, copied, publish);
            if on {
                let mut snap_start = work_end;
                if let (true, Some(v)) = (k.slot_wait, wait) {
                    let t = done_t.get(v as usize).copied().unwrap_or(u64::MAX);
                    snap_start = if t > work_end.saturating_add(TIMEOUT) {
                        r.timeouts += 1;
                        work_end.saturating_add(TIMEOUT)
                    } else {
                        work_end.max(t)
                    };
                    r.render_cpu_stall += snap_start - work_end;
                }
                let snap_end = snap_start.saturating_add(f.copy);
                // a failed batch may still have run the blit
                writes.push(Access {
                    tex,
                    start: snap_start,
                    end: snap_end,
                    frame,
                });
                render_free = snap_end;
                // `ready`: the batch signals it after the snapshot; a failed batch never does,
                // and the presenter signals it once its poll saw the failure (rule 6)
                let ready = match (f.frame_fail, k.cpu_ready) {
                    (false, _) => Some(snap_end),
                    (true, true) => Some(pres_free.max(snap_end).saturating_add(f.wake.min(POLL))),
                    (true, false) => None,
                };
                // the copy queue: waits for ready, signals reached, waits for go
                reached = match ready {
                    Some(t) => copy_free.max(t),
                    None => {
                        // the bounded wait fails the copy's buffer after the GPU timeout
                        r.timeouts += 1;
                        copy_free.max(snap_end).saturating_add(TIMEOUT)
                    }
                };
                go = pres_free.max(commit).max(reached).saturating_add(f.wake);
                copied = !f.fail && ready.is_some();
                copy_end = if copied {
                    go.saturating_add(f.copy)
                } else {
                    go
                };
                publish = copied && !(f.frame_fail && k.fail_stale);
                if publish {
                    r.stale += u32::from(f.frame_fail);
                    reads.push(Access {
                        tex,
                        start: go,
                        end: copy_end,
                        frame,
                    });
                }
                copy_free = copy_end;
            } else {
                // the gated copy on the render queue, after the last copy (rule 5)
                let mut g = work_end;
                if k.on && k.fallback_wait {
                    let t = done_t.last().copied().unwrap_or(0);
                    if t != u64::MAX {
                        g = g.max(t);
                    }
                }
                reached = g;
                go = pres_free.max(commit).max(reached).saturating_add(f.wake);
                r.render_gate_idle += go - reached;
                // today's route copies the texture as it is, also after a failed frame batch
                copied = !f.fail;
                publish = copied;
                copy_end = if copied {
                    go.saturating_add(f.copy)
                } else {
                    go
                };
                render_free = copy_end;
            }
            // the presenter took the lock when it signalled go and releases it once it saw
            // the buffer complete
            let (lock, unlock) = (go, copy_end.saturating_add(slack(f.wake)));
            if on {
                // a failed copy is signalled on the CPU once it ended (rule 4), or by nobody
                done_t.push(match (!copied, k.cpu_done) {
                    (false, _) => copy_end,
                    (true, true) => unlock,
                    (true, false) => u64::MAX,
                });
                debug_assert_eq!(done_t.len() as u64, number + 1);
            }
            if reached < last_go {
                r.gate_order += 1;
            }
            last_go = go;
            if copied && (go < lock || copy_end > unlock) {
                r.unlocked_writes += 1;
            }
            if publish {
                r.published.push(frame);
            }
            pres_free = unlock;
            completion.push(unlock);
            r.end = r.end.max(unlock);
            // the throttle: Present `present` was submitted; wait for `present - depth`
            let present = completion.len() as u64;
            if k.throttle && present > k.depth {
                app = app.max(completion[(present - k.depth - 1) as usize]);
            }
            let outstanding = completion.iter().filter(|&&c| c > app).count() as u64;
            r.max_outstanding = r.max_outstanding.max(outstanding);
            if f.release {
                cache.forget(u32::from(f.chain));
            }
            r.max_rings = r.max_rings.max(cache.rings());
        }
        for rd in &reads {
            let mut latest: Option<(u64, u32)> = None;
            for w in writes.iter().filter(|w| w.tex == rd.tex) {
                if w.start < rd.end && rd.start < w.end {
                    r.torn += 1;
                }
                if w.end <= rd.start && latest.is_none_or(|(e, _)| w.end >= e) {
                    latest = Some((w.end, w.frame));
                }
            }
            if latest.map(|(_, f)| f) != Some(rd.frame) {
                r.wrong_frame += 1;
            }
        }
        r.rings = cache.rings();
        r
    }

    /// A deterministic frame stream from `seed` (xorshift): `gpu_bound` makes the GPU, not the
    /// app, the slower side; the presenter wakes up within `max_wake`; about 1 in 50 copies and
    /// 1 in 80 frame batches fail.
    pub fn frames(seed: u64, count: usize, gpu_bound: bool, max_wake: u64) -> Vec<Frame> {
        let mut s = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut next = move |m: u64| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s % m.max(1)
        };
        (0..count)
            .map(|_| {
                let gpu = 4_000 + next(12_000);
                Frame {
                    encode: if gpu_bound {
                        500 + next(2_000)
                    } else {
                        gpu + next(8_000)
                    },
                    gpu,
                    wake: next(max_wake + 1),
                    copy: 100 + next(400),
                    staged: false,
                    fail: next(50) == 0,
                    frame_fail: next(80) == 0,
                    ..Frame::default()
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::sim::{self, Frame, Knobs};
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn the_switch_is_on_by_default_since_the_all_on_build() {
        assert!(switch(None, None));
        assert!(switch(None, Some("1")));
        assert!(switch(None, Some("0")));
        assert!(!switch(Some("2"), Some("hoist,merge")));
        assert!(switch(Some("1"), None));
        assert!(switch(Some("2"), Some("hoist, copyq")));
        assert!(!switch(Some("0"), Some("copyq")));
        assert!(!switch(Some("0"), None), "the kill switch");
    }

    #[test]
    fn routes() {
        assert_eq!(route(false, true, false, false), Route::Off);
        assert_eq!(route(false, false, true, true), Route::Off);
        assert_eq!(route(true, true, false, false), Route::CopyQueue);
        assert_eq!(
            route(true, false, false, false),
            Route::Fallback(Fallback::NoBoundedWait)
        );
        assert_eq!(
            route(true, true, true, false),
            Route::Fallback(Fallback::Staged)
        );
        assert_eq!(
            route(true, true, false, true),
            Route::Fallback(Fallback::Hung)
        );
        assert_eq!(
            route(true, false, true, true),
            Route::Fallback(Fallback::Hung)
        );
    }

    #[test]
    fn slots_wait_only_for_an_unsignalled_previous_copy() {
        let mut s = Slots::default();
        assert_eq!(SLOTS, 4);
        assert_eq!((Slots::slot(1), Slots::slot(4), Slots::slot(5)), (1, 0, 1));
        assert_eq!(s.acquire(1, 0), (1, None));
        assert_eq!(s.acquire(2, 0), (2, None));
        assert_eq!(s.acquire(3, 0), (3, None));
        assert_eq!(s.acquire(4, 0), (0, None));
        assert_eq!(s.acquire(5, 0), (1, Some(1)));
        assert_eq!(s.acquire(6, 2), (2, None));
        assert_eq!(s.acquire(7, 2), (3, Some(3)));
        let mut one = Slots::new(0);
        assert_eq!(one.acquire(1, 0), (0, None));
        assert_eq!(one.acquire(2, 0), (0, Some(1)));
    }

    #[test]
    fn snapshot_boxes() {
        assert_eq!(snapshot_box((0, 10), true, &[]), None);
        assert_eq!(snapshot_box((64, 32), true, &[]), Some((0, 0, 64, 32)));
        assert_eq!(snapshot_box((64, 32), false, &[]), None);
        assert_eq!(
            snapshot_box((64, 32), false, &[(4, 4, 8, 8)]),
            Some((4, 4, 8, 8))
        );
        assert_eq!(
            snapshot_box(
                (64, 32),
                false,
                &[(4, 4, 8, 8), (40, 1, 100, 2), (0, 0, 0, 5)]
            ),
            Some((4, 1, 60, 11))
        );
        assert_eq!(
            snapshot_box(
                (64, 32),
                false,
                &[(u32::MAX, 0, u32::MAX, 1), (70, 0, 1, 1)]
            ),
            None
        );
    }

    #[test]
    fn the_product_rules_hold_on_random_streams() {
        for seed in 1..=60u64 {
            for gpu_bound in [true, false] {
                for max_wake in [0, 300, 1_700, 20_000] {
                    let mut frames = sim::frames(seed, 200, gpu_bound, max_wake);
                    for (i, f) in frames.iter_mut().enumerate() {
                        let i = i as u64;
                        if seed.is_multiple_of(4) {
                            f.staged = (i * seed).is_multiple_of(7);
                        }
                        if seed.is_multiple_of(3) {
                            // two or three swap chains, one resized now and then
                            f.chain = ((i * seed / 5) % (2 + seed % 2)) as u8;
                            f.release = (i * seed).is_multiple_of(37);
                        }
                        if seed.is_multiple_of(5) {
                            f.encode_error = (i + seed).is_multiple_of(23);
                        }
                    }
                    for on in [false, true] {
                        // the copy queue does not publish a frame whose batch failed (rule 6)
                        let want: Vec<u32> = (0..frames.len() as u32)
                            .filter(|&i| {
                                let f = &frames[i as usize];
                                !f.fail && !f.encode_error && !(on && !f.staged && f.frame_fail)
                            })
                            .collect();
                        let k = Knobs::product(on);
                        let r = sim::run(&k, &frames);
                        if let Err(e) = r.check(&k) {
                            panic!(
                                "seed {seed} gpu_bound {gpu_bound} wake {max_wake} on {on}: {e}"
                            );
                        }
                        assert_eq!(r.published, want, "seed {seed}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_copy_queue_removes_the_render_queue_bubble() {
        for seed in 1..=20 {
            let frames = sim::frames(seed, 300, true, 1_700);
            let off = sim::run(&Knobs::product(false), &frames);
            let on = sim::run(&Knobs::product(true), &frames);
            assert!(off.render_gate_idle > 0, "seed {seed}");
            assert_eq!(on.render_gate_idle, 0, "seed {seed}");
            assert_eq!(on.render_cpu_stall, 0, "seed {seed}");
            assert!(on.end < off.end, "seed {seed}: {} vs {}", on.end, off.end);
        }
    }

    #[test]
    fn the_deepest_queue_keeps_the_render_queue_off_the_cpu() {
        for seed in 1..=30 {
            for max_wake in [300, 1_700, 20_000] {
                let frames = sim::frames(seed, 300, true, max_wake);
                let k = Knobs {
                    depth: sim::MAX_DEPTH,
                    ..Knobs::product(true)
                };
                let r = sim::run(&k, &frames);
                if let Err(e) = r.check(&k) {
                    panic!("seed {seed} wake {max_wake}: {e}");
                }
                assert_eq!(r.render_cpu_stall, 0, "seed {seed} wake {max_wake}");
            }
        }
    }

    #[test]
    fn slots_sized_for_depth_two_stall_the_render_queue_at_depth_three() {
        let stalled = (1..=30).any(|seed| {
            let k = Knobs {
                depth: sim::MAX_DEPTH,
                slots: MAX_QUEUED as usize + 1,
                ..Knobs::product(true)
            };
            sim::run(&k, &sim::frames(seed, 300, true, 20_000)).render_cpu_stall > 0
        });
        assert!(
            stalled,
            "a ring of MAX_QUEUED + 1 slots must make some depth-3 copy wait"
        );
    }

    #[test]
    fn a_single_slot_without_the_wait_tears_frames() {
        let k = Knobs {
            slots: 1,
            slot_wait: false,
            ..Knobs::product(true)
        };
        let frames = sim::frames(7, 200, true, 20_000);
        assert!(sim::run(&k, &frames).check(&k).is_err());
        // the same single slot with the wait is whole, at the price of render-queue stalls
        let waits = Knobs {
            slots: 1,
            ..Knobs::product(true)
        };
        let r = sim::run(&waits, &frames);
        assert_eq!((r.torn, r.wrong_frame), (0, 0));
        assert!(r.render_cpu_stall > 0);
    }

    #[test]
    fn without_the_throttle_the_slot_wait_keeps_frames_whole() {
        let frames = sim::frames(11, 300, true, 20_000);
        let no_wait = Knobs {
            slot_wait: false,
            throttle: false,
            ..Knobs::product(true)
        };
        assert!(sim::run(&no_wait, &frames).check(&no_wait).is_err());
        let waits = Knobs {
            throttle: false,
            ..Knobs::product(true)
        };
        let r = sim::run(&waits, &frames);
        assert_eq!((r.torn, r.wrong_frame, r.timeouts), (0, 0, 0));
        assert!(r.render_cpu_stall > 0, "the waits did the work");
    }

    #[test]
    fn a_fallback_present_must_wait_for_the_last_copy() {
        let mut frames = sim::frames(5, 200, true, 20_000);
        for (i, f) in frames.iter_mut().enumerate() {
            f.staged = i % 2 == 1;
            f.fail = false;
        }
        let k = Knobs {
            fallback_wait: false,
            ..Knobs::product(true)
        };
        assert_eq!(
            sim::run(&k, &frames).check(&k),
            Err("a gate's reached passed an earlier go")
        );
        let p = Knobs::product(true);
        assert_eq!(sim::run(&p, &frames).check(&p), Ok(()));
    }

    #[test]
    fn a_failed_copy_is_signalled_by_the_presenter() {
        let mut frames = sim::frames(9, 60, true, 20_000);
        for f in frames.iter_mut() {
            f.fail = false;
        }
        frames[10].fail = true;
        // without the throttle the slot wait matters, and must find the failed copy signalled
        let base = Knobs {
            throttle: false,
            ..Knobs::product(true)
        };
        assert_eq!(sim::run(&base, &frames).timeouts, 0);
        let k = Knobs {
            cpu_done: false,
            ..base
        };
        assert!(sim::run(&k, &frames).timeouts > 0);
    }

    #[test]
    fn a_failed_frame_batch_releases_the_copy_queue_and_is_not_published() {
        let mut frames = sim::frames(13, 120, true, 1_700);
        for f in frames.iter_mut() {
            (f.fail, f.frame_fail) = (false, false);
        }
        for i in [5, 6, 40, 77] {
            frames[i].frame_fail = true;
        }
        let p = Knobs::product(true);
        let r = sim::run(&p, &frames);
        assert_eq!(r.check(&p), Ok(()));
        assert!(!r.published.iter().any(|&i| [5, 6, 40, 77].contains(&i)));
        assert_eq!(r.published.len(), 116);
        // within a few frames of the healthy stream, not seconds
        let mut healthy = frames.clone();
        for f in healthy.iter_mut() {
            f.frame_fail = false;
        }
        let h = sim::run(&p, &healthy);
        assert!(r.end < h.end + 4 * sim::POLL, "{} vs {}", r.end, h.end);
        // without the presenter's CPU signal the copy queue waits out the GPU timeout per
        // failed frame (a 5 s stall)
        let no_ready = Knobs {
            cpu_ready: false,
            ..p
        };
        let s = sim::run(&no_ready, &frames);
        assert_eq!(s.check(&no_ready), Err("a GPU wait timed out"));
        assert_eq!(s.timeouts, 4);
        assert!(s.end > h.end + 3 * sim::TIMEOUT, "{} vs {}", s.end, h.end);
        // publishing it anyway shows a frame the snapshot does not hold
        let stale = Knobs {
            fail_stale: false,
            ..p
        };
        assert_eq!(
            sim::run(&stale, &frames).check(&stale),
            Err("a copy of a failed frame was published")
        );
        // today's route publishes those frames as it always did
        let off = sim::run(&Knobs::product(false), &frames);
        assert_eq!(off.published.len(), 120);
    }

    #[test]
    fn the_snapshot_cache_keeps_a_ring_per_key_and_frees_it_with_its_images() {
        type C = SnapCache<(u32, u32), u32>;
        let mut c = C::default();
        let made = core::cell::Cell::new(0u32);
        let get = |c: &mut C, key, owner, number: u64| {
            c.get((key, owner), Slots::slot(number), number, || {
                made.set(made.get() + 1);
                Ok::<u32, ()>(made.get())
            })
            .unwrap()
        };
        // two chains of different sizes, alternating: a texture per slot each uses, then reused
        let mut seen = Vec::new();
        for n in 1..=60u64 {
            let (key, owner) = if n % 2 == 0 {
                ((64, 32), 7)
            } else {
                ((1920, 1080), 9)
            };
            seen.push((key, Slots::slot(n), get(&mut c, key, owner, n)));
        }
        let mut pairs: Vec<_> = seen.iter().map(|&(k, s, _)| (k, s)).collect();
        pairs.sort_unstable();
        pairs.dedup();
        assert_eq!((made.get() as usize, c.rings()), (pairs.len(), 2));
        // a copy SLOTS later has the same key and slot (keys alternate, SLOTS is even) and
        // reuses the same texture
        for w in seen.windows(SLOTS + 1) {
            assert_eq!(w[SLOTS], w[0]);
        }
        // a flip chain: three images share their size's ring
        get(&mut c, (64, 32), 8, 61);
        get(&mut c, (64, 32), 10, 62);
        assert_eq!(c.forget(7), 0);
        assert_eq!(c.forget(8), 0);
        assert_eq!(c.forget(10), 1);
        assert_eq!(c.rings(), 1);
        // resized: a new key, the old ring goes with the old images
        get(&mut c, (2560, 1440), 11, 63);
        assert_eq!(c.forget(9), 1);
        assert_eq!(c.rings(), 1);
        // idle rings go, and at most MAX_RINGS live
        let n = 64 + C::IDLE;
        get(&mut c, (1, 1), 12, n);
        assert_eq!(c.rings(), 1);
        for i in 0..6u32 {
            get(&mut c, (2, i), 20 + i, n + 1 + u64::from(i));
        }
        assert_eq!(c.rings(), C::MAX_RINGS);
        assert_eq!(c.forget(99), 0);
    }

    #[test]
    fn several_swap_chains_keep_their_snapshots() {
        for seed in 1..=20u64 {
            let mut frames = sim::frames(seed, 300, seed % 2 == 0, 1_700);
            for (i, f) in frames.iter_mut().enumerate() {
                // a game and a launcher of another size (a period prime to SLOTS, so every slot
                // sees both), and a third window now and then
                f.chain = if i % 9 == 4 { 2 } else { u8::from(i % 3 == 2) };
            }
            let p = Knobs::product(true);
            let r = sim::run(&p, &frames);
            assert_eq!(r.check(&p), Ok(()), "seed {seed}");
            assert!(
                r.snapshots_made as usize <= 3 * SLOTS,
                "seed {seed}: {}",
                r.snapshots_made
            );
            assert_eq!(r.max_rings, 3);
            // one texture per slot (the previous code) remakes one on almost every Present
            let flat = Knobs { keyed: false, ..p };
            let f = sim::run(&flat, &frames);
            assert_eq!(f.check(&flat), Ok(()));
            assert!(f.snapshots_made > 200, "seed {seed}: {}", f.snapshots_made);
            // destroyed chains free their rings; a resized chain gets a new one
            let last = frames.len() - 1;
            for c in 0..3u8 {
                let i = (0..=last).rev().find(|&i| frames[i].chain == c).unwrap();
                frames[i].release = true;
            }
            frames[100].release = true;
            let r = sim::run(&p, &frames);
            assert_eq!(r.check(&p), Ok(()), "seed {seed}");
            assert_eq!(r.rings, 0);
        }
    }

    #[test]
    fn an_encode_error_uses_no_copy_number() {
        for seed in 1..=20u64 {
            let mut frames = sim::frames(seed, 200, true, 20_000);
            for (i, f) in frames.iter_mut().enumerate() {
                f.encode_error = i % 4 == 1 || i % 11 == 0;
            }
            let want: Vec<u32> = (0..frames.len() as u32)
                .filter(|&i| {
                    let f = &frames[i as usize];
                    !f.fail && !f.frame_fail && !f.encode_error
                })
                .collect();
            for throttle in [true, false] {
                let k = Knobs {
                    throttle,
                    ..Knobs::product(true)
                };
                let r = sim::run(&k, &frames);
                assert_eq!(r.check(&k), Ok(()), "seed {seed} throttle {throttle}");
                assert_eq!(r.published, want, "seed {seed}");
            }
        }
        // copy numbers used without a Present outrun the throttle: snapshot writes then wait
        // on the GPU for copies the presenter has not released yet (still whole, but the render
        // queue waits on the CPU)
        let mut frames = sim::frames(1, 200, true, 20_000);
        for (i, f) in frames.iter_mut().enumerate() {
            f.encode_error = i % 4 == 1;
        }
        let k = Knobs {
            number_on_error: true,
            depth: sim::MAX_DEPTH,
            ..Knobs::product(true)
        };
        let r = sim::run(&k, &frames);
        assert_eq!(r.check(&k), Err("the render queue waited on the CPU"));
        assert_eq!((r.torn, r.wrong_frame, r.timeouts), (0, 0, 0));
    }

    #[test]
    fn a_hand_built_stream() {
        // GPU 4 ms per frame, presenter wake-up 5 ms, copy 0.2 ms
        let f = Frame {
            encode: 1_000,
            gpu: 4_000,
            wake: 5_000,
            copy: 200,
            ..Frame::default()
        };
        let off = sim::run(&Knobs::product(false), &[f; 3]);
        let on = sim::run(&Knobs::product(true), &[f; 3]);
        // the old route holds the render queue for every wake-up
        assert_eq!(off.render_gate_idle, 15_000);
        assert_eq!(on.render_gate_idle, 0);
        assert_eq!(on.published, [0, 1, 2]);
        assert!(on.end < off.end);
    }
}
