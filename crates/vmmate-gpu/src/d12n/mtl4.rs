//! [`Enc12`] and [`Backend12`] on vmmate-metal's Metal 4 wrappers
//! (docs/designs/d3d12-mtl4.md §5.4-§5.5, §13 H3, S1 probe facts).
//!
//! - [`Mtl`]: the Metal types behind Reg12's objects.
//! - [`Residency12`]: the one device residency set (every D3D12 resource, heap and data page),
//!   counted per object, committed when dirty before a commit, attached to the queue and, after
//!   begin, to every command buffer (probe c: before begin it is invalid).
//! - [`Pages12`]: an allocator's data pages, 64 KiB write-combined shared buffers in the
//!   residency set, bump-allocated and recycled with the allocator.
//! - [`Job12`]: (MTL4 allocator, command buffers, data pages): an Alloc12's encoding state, or a
//!   transient set for a re-encode. A committed buffer is never committed again (probe b: the
//!   driver aborts); a job is re-recorded only after its serial completed.
//! - [`Pool12`]: a worker's transient jobs, recycled by serial (H3).
//! - [`Enc`]: one list's encoding into a job: one argument table per encoder kind
//!   ([`Tables12`], owned by the worker) bound at every encoder open.
//!
//! Errors: [`Enc12`] methods return nothing (the list encoder only issues valid sequences), so a
//! Metal-side refusal is kept as the first error ([`Enc::error`]); the executor drops such a job
//! uncommitted and replays the list.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use vmmate_metal as mtl;

use super::enc::{
    Attachment, Backend12, BufImage, Cull, Enc12, IndexType, LoadAction, PassDesc, Prim, Raster,
    Scissor, Stages, StoreAction, Sub, Viewport, VisMode, Visibility,
};
use super::list::query::stamp_ratio;
use super::root::{DataPages, RecordPages};

/// The Metal objects behind [`super::reg::Reg12`]'s entries.
pub(crate) struct Mtl;

impl Backend12 for Mtl {
    type Buffer = mtl::Buffer;
    /// Shared with the executor's objects (its textures are `Arc`s; MTLTexture wrappers have no
    /// retain-clone).
    type Texture = Arc<mtl::Texture>;
    type RenderPso = mtl::RenderPipeline;
    type ComputePso = mtl::ComputePipeline;
    /// Shared with the executor's `Object::DepthStencil` (Metal states cannot be copied).
    type DepthStencil = Arc<mtl::DepthStencilState>;
    type CounterHeap = Stamps12;
}

/// A timestamp heap shared between threads: the MTL4 counter heap is not documented as safe for
/// concurrent use, so encoding and CPU resolves take the lock (uncontended in practice).
pub(crate) struct Stamps12(pub Mutex<mtl::CounterHeap>);

/// Bytes of one data page.
pub(crate) const PAGE: usize = 64 << 10;
/// Pages one job may grow to (16 MiB of records); past it [`DataPages::write`] returns None.
pub(crate) const MAX_PAGES: usize = 256;

/// Objects in the residency set, counted: an object added twice stays until removed twice.
#[derive(Default)]
pub(crate) struct Refs {
    count: HashMap<usize, u32>,
    dirty: bool,
}

impl Refs {
    /// True when `key` is new (the caller adds it to the set).
    fn add(&mut self, key: usize) -> bool {
        let n = self.count.entry(key).or_insert(0);
        *n += 1;
        self.dirty |= *n == 1;
        *n == 1
    }

    /// True when the last reference went (the caller removes it from the set).
    fn remove(&mut self, key: usize) -> bool {
        let Some(n) = self.count.get_mut(&key) else {
            return false;
        };
        *n -= 1;
        if *n > 0 {
            return false;
        }
        self.count.remove(&key);
        self.dirty = true;
        true
    }
}

/// The device residency set (plan §5 "Residency", L3). Removal is the caller's after the last
/// commit that used the object completed (the reaper's serial).
pub(crate) struct Residency12 {
    set: mtl::ResidencySet,
    refs: Mutex<Refs>,
}

impl Residency12 {
    /// A set attached to `queue` (`addResidencySet:`).
    pub(crate) fn new(dev: &mtl::Device, queue: &mtl::Mtl4Queue) -> Result<Self, String> {
        let set = dev.new_residency_set(1024)?;
        queue.add_residency_set(&set);
        Ok(Residency12 {
            set,
            refs: Mutex::new(Refs::default()),
        })
    }

    fn refs(&self) -> std::sync::MutexGuard<'_, Refs> {
        self.refs.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn set(&self) -> &mtl::ResidencySet {
        &self.set
    }

    pub(crate) fn add_buffer(&self, b: &mtl::Buffer) {
        let mut r = self.refs();
        if r.add(b.raw() as usize) {
            self.set.add_buffer(b);
        }
    }

    pub(crate) fn remove_buffer(&self, b: &mtl::Buffer) {
        let mut r = self.refs();
        if r.remove(b.raw() as usize) {
            self.set.remove_buffer(b);
        }
    }

    pub(crate) fn add_texture(&self, t: &mtl::Texture) {
        let mut r = self.refs();
        if r.add(t.raw() as usize) {
            self.set.add_texture(t);
        }
    }

    pub(crate) fn remove_texture(&self, t: &mtl::Texture) {
        let mut r = self.refs();
        if r.remove(t.raw() as usize) {
            self.set.remove_texture(t);
        }
    }

    pub(crate) fn add_heap(&self, h: &mtl::Heap) {
        let mut r = self.refs();
        if r.add(h.raw() as usize) {
            self.set.add_heap(h);
        }
    }

    pub(crate) fn remove_heap(&self, h: &mtl::Heap) {
        let mut r = self.refs();
        if r.remove(h.raw() as usize) {
            self.set.remove_heap(h);
        }
    }

    /// `commit` when an object was added or removed since the last one; before every queue
    /// commit (the set's changes apply from its commit on).
    pub(crate) fn commit(&self) {
        drop(self.commit_held());
    }

    /// [`Residency12::commit`], keeping the set locked (no add or remove) while the guard
    /// lives: the queue commit that follows sees exactly the committed set.
    pub(crate) fn commit_held(&self) -> std::sync::MutexGuard<'_, Refs> {
        let mut r = self.refs();
        if std::mem::take(&mut r.dirty) {
            self.set.commit();
        }
        r
    }
}

/// Where a record of `len` bytes aligned to `align` lands in a page whose first `used` bytes are
/// taken: its offset, or None when it does not fit.
fn place(used: usize, len: usize, align: u64) -> Option<usize> {
    let align = usize::try_from(align.max(1)).ok()?;
    if !align.is_power_of_two() {
        return None;
    }
    let off = used.checked_next_multiple_of(align)?;
    (off.checked_add(len)? <= PAGE).then_some(off)
}

/// An allocator's data pages (plan §5.5): write-combined (the CPU writes records once, in
/// order; only the GPU reads them), in the device residency set while they exist.
pub(crate) struct Pages12 {
    dev: mtl::Device,
    res: Arc<Residency12>,
    pages: Vec<mtl::Buffer>,
    /// The page being filled and its used bytes.
    cur: usize,
    used: usize,
    max_pages: usize,
}

impl Pages12 {
    pub(crate) fn new(dev: &mtl::Device, res: &Arc<Residency12>, max_pages: usize) -> Self {
        Pages12 {
            dev: dev.clone(),
            res: res.clone(),
            pages: Vec::new(),
            cur: 0,
            used: 0,
            max_pages,
        }
    }

    /// Every record is free again; the caller guarantees the GPU finished reading them.
    pub(crate) fn reset(&mut self) {
        self.cur = 0;
        self.used = 0;
    }

    pub(crate) fn pages(&self) -> usize {
        self.pages.len()
    }
}

impl Drop for Pages12 {
    fn drop(&mut self) {
        for p in &self.pages {
            self.res.remove_buffer(p);
        }
    }
}

impl DataPages for Pages12 {
    fn write(&mut self, bytes: &[u8], align: u64) -> Option<u64> {
        let fits = self.cur < self.pages.len();
        let off = match place(self.used, bytes.len(), align) {
            Some(off) if fits => off,
            _ => {
                let off = place(0, bytes.len(), align)?;
                let next = if fits { self.cur + 1 } else { self.cur };
                if next == self.pages.len() {
                    if next >= self.max_pages {
                        return None;
                    }
                    let p = self.dev.new_write_combined_buffer(PAGE).ok()?;
                    self.res.add_buffer(&p);
                    self.pages.push(p);
                }
                self.cur = next;
                off
            }
        };
        let page = &self.pages[self.cur];
        if !page.gpu_address().is_multiple_of(align.max(1)) {
            return None;
        }
        page.write(off, bytes).ok()?;
        self.used = off + bytes.len();
        Some(page.gpu_address() + off as u64)
    }
}

/// What the commit handler reports for one commit: its serial, Metal's error (code, text) and
/// the GPU start/end times in seconds.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Done12 {
    pub serial: u64,
    pub error: Option<(isize, String)>,
    pub gpu_start: f64,
    pub gpu_end: f64,
}

/// The executor's commit feedback callback. It runs on a Metal thread: it must not panic and
/// should only hand the report on (a channel, an atomic).
pub(crate) type Feedback12 = Arc<dyn Fn(Done12) + Send + Sync>;

/// A worker's argument tables, one per encoder kind (enc.rs module docs). Root model sizes:
/// buffers 0-30 (root record, heaps, vertex buffers, aux), sampler slots 0-15, no textures.
pub(crate) struct Tables12 {
    render: mtl::ArgumentTable,
    compute: mtl::ArgumentTable,
}

impl Tables12 {
    pub(crate) fn new(dev: &mtl::Device) -> Result<Self, String> {
        let desc = |attribute_strides| mtl::ArgumentTableDesc {
            max_buffers: mtl::MAX_TABLE_BUFFERS,
            max_textures: 0,
            max_samplers: mtl::MAX_TABLE_SAMPLERS,
            initialize_bindings: true,
            attribute_strides,
        };
        Ok(Tables12 {
            render: dev.new_argument_table(&desc(true))?,
            compute: dev.new_argument_table(&desc(false))?,
        })
    }
}

/// A command-buffer boundary in a [`Job12`] ([`Job12::mark`], [`Job12::truncate`]), and whether
/// a Metal refusal was already recorded there (an earlier list's: kept by the truncate),
/// whether the job's last encoder before it suspended a pass, and the counter heap entries
/// used before it (the dropped lists' entries are free again).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mark12(usize, bool, bool, u32);

/// The job's first Metal refusal after a truncate to `mark`: one raised before the mark belongs
/// to a kept list and stays (the job is then never committed); one raised after it was the
/// dropped list's.
fn error_after_truncate(error: Option<String>, mark: Mark12) -> Option<String> {
    error.filter(|_| mark.1)
}

/// A job's counter heap and the ratio its resolved ticks scale by into
/// `list::query::STAMP_UNIT_HZ` (None: they are in it).
pub(crate) struct JobStamps {
    pub(crate) heap: mtl::CounterHeap,
    pub(crate) scale: Option<(u32, u32)>,
}

/// A job's timestamp heap of `count` entries, or None when timestamps must go to the replay
/// (`list::Cause::TimestampHeap`): its ticks (`Device::timestamp_frequency`) must scale to
/// `list::query::STAMP_UNIT_HZ` by a ratio of 32-bit terms (`list::query::stamp_ratio`, the
/// one the activation bracket checks), and a resolved entry must be 8 bytes
/// (`timestamp_entry_size`, a D3D12 UINT64 result).
pub(crate) fn timestamp_heap(dev: &mtl::Device, count: u32) -> Option<JobStamps> {
    let ratio = stamp_ratio(dev.timestamp_frequency())?;
    if dev.timestamp_entry_size() != 8 {
        return None;
    }
    Some(JobStamps {
        heap: dev.new_timestamp_heap(count).ok()?,
        scale: (ratio != (1, 1)).then_some(ratio),
    })
}

/// An allocator with its command buffers and data pages (see the module docs).
pub(crate) struct Job12 {
    alloc: mtl::Mtl4Allocator,
    cbs: Vec<mtl::Mtl4CommandBuffer>,
    /// Command buffers begun since the last recycle (`cbs[..used]`).
    used: usize,
    pub(crate) pages: RecordPages<Pages12>,
    /// The serial of its last commit; 0 = not committed since the last recycle.
    serial: u64,
    /// The first Metal-side refusal while encoding since the last recycle: never committed.
    error: Option<String>,
    /// The job's timestamp heap ([`Enc12::timestamp`]) and its entries used since the last
    /// recycle. None: timestamps go to the replay.
    stamps: Option<mtl::CounterHeap>,
    stamps_used: u32,
    /// [`JobStamps::scale`] of `stamps`.
    stamp_scale: Option<(u32, u32)>,
    /// Orders counter heap resolves after the timestamp writes ([`Enc12::stamp_fence`]).
    stamp_fence: mtl::Fence,
    /// The last encoder recorded suspended a pass (its resume must be committed with it).
    suspended: bool,
}

impl Job12 {
    pub(crate) fn new(
        dev: &mtl::Device,
        res: &Arc<Residency12>,
        max_pages: usize,
    ) -> Result<Self, String> {
        Ok(Job12 {
            alloc: dev.new_mtl4_allocator()?,
            cbs: Vec::new(),
            used: 0,
            pages: RecordPages::new(Pages12::new(dev, res, max_pages)),
            serial: 0,
            error: None,
            stamps: None,
            stamps_used: 0,
            stamp_scale: None,
            stamp_fence: dev.new_fence()?,
            suspended: false,
        })
    }

    /// Gives the job a timestamp heap ([`timestamp_heap`], which checks the tick rate and the
    /// entry size). Refused unless the job is recycled (or new): MTL4 command buffers do not
    /// retain the counter heap, so the old one must outlive every commit that wrote it.
    pub(crate) fn set_stamps(&mut self, stamps: Option<JobStamps>) -> Result<(), String> {
        if self.used != 0 || self.serial != 0 {
            return Err(format!(
                "timestamp heap swapped on a job holding {} command buffers (serial {})",
                self.used, self.serial
            ));
        }
        (self.stamps, self.stamp_scale) = match stamps {
            Some(s) => (Some(s.heap), s.scale),
            None => (None, None),
        };
        self.stamps_used = 0;
        Ok(())
    }

    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    /// The job has a timestamp heap ([`Job12::set_stamps`]).
    pub(crate) fn has_stamps(&self) -> bool {
        self.stamps.is_some()
    }

    /// The job's timestamp heap, for the GPU probes' CPU-side resolve.
    #[cfg(test)]
    pub(crate) fn stamp_heap(&self) -> Option<&mtl::CounterHeap> {
        self.stamps.as_ref()
    }

    /// Command buffers recorded since the last recycle.
    pub(crate) fn buffers(&self) -> usize {
        self.used
    }

    /// Metal refused something since the last recycle (never committed).
    pub(crate) fn failed(&self) -> bool {
        self.error.is_some()
    }

    /// Where the next list starts. Every list records into command buffers of its own
    /// (`encode_list` begins and ends them), so a mark is a command-buffer boundary. None while
    /// a buffer still records (a mark inside a buffer cannot be rolled back).
    pub(crate) fn mark(&self) -> Option<Mark12> {
        self.cbs[..self.used]
            .iter()
            .all(|cb| cb.state() != mtl::CbState::Recording)
            .then_some(Mark12(
                self.used,
                self.error.is_some(),
                self.suspended,
                self.stamps_used,
            ))
    }

    /// Drops what was recorded after `mark` (a list refused mid-encode), keeping the lists
    /// before it for the group's commit. Metal 4 cannot roll an encoder or a command buffer
    /// back, so the buffers after the mark are ended (an open encoder with them) and discarded
    /// uncommitted; their allocator memory and data-page records stay used until the job is
    /// recycled. Clears the dropped list's Metal error, never one raised before the mark.
    pub(crate) fn truncate(&mut self, mark: Mark12) -> Result<(), String> {
        if self.serial != 0 {
            return Err("truncate of a committed job".into());
        }
        if mark.0 > self.used {
            return Err(format!("mark {} past {} buffers", mark.0, self.used));
        }
        for cb in &mut self.cbs[mark.0..self.used] {
            if cb.state() == mtl::CbState::Recording {
                cb.end()?;
            }
        }
        self.cbs.truncate(mark.0);
        self.used = mark.0;
        self.suspended = mark.2;
        self.stamps_used = mark.3;
        self.error = error_after_truncate(self.error.take(), mark);
        Ok(())
    }

    /// Whether Metal refused something after `mark` (the list encoded since then caused it).
    pub(crate) fn failed_since(&self, mark: Mark12) -> bool {
        !mark.1 && self.error.is_some()
    }

    /// The job is never committed (what it recorded cannot be told apart).
    pub(crate) fn poison(&mut self, why: &str) {
        self.error.get_or_insert_with(|| why.to_string());
    }

    /// Makes the job reusable: ends a buffer left recording, resets the allocator and the data
    /// pages. The caller guarantees its last commit (if any) completed on the GPU.
    pub(crate) fn recycle(&mut self) -> Result<(), String> {
        for cb in &mut self.cbs[..self.used] {
            if cb.state() == mtl::CbState::Recording {
                cb.end()?;
            }
        }
        self.alloc.reset()?;
        self.pages.pages.reset();
        self.pages.reset();
        self.used = 0;
        self.serial = 0;
        self.error = None;
        self.stamps_used = 0;
        self.suspended = false;
        Ok(())
    }

    /// An encoder recording into this job, and the job's data pages for the list encoder.
    pub(crate) fn encoder<'a>(
        &'a mut self,
        dev: &'a mtl::Device,
        res: &'a Residency12,
        tables: &'a mut Tables12,
    ) -> (Enc<'a>, &'a mut RecordPages<Pages12>) {
        (
            Enc {
                dev,
                res,
                tables,
                alloc: &self.alloc,
                cbs: &mut self.cbs,
                used: &mut self.used,
                error: &mut self.error,
                stamps: self.stamps.as_ref(),
                stamps_used: &mut self.stamps_used,
                stamp_scale: self.stamp_scale,
                stamp_fence: &self.stamp_fence,
                suspended: &mut self.suspended,
            },
            &mut self.pages,
        )
    }

    /// Commits the buffers recorded since the last recycle in one `commit:count:` (with the
    /// feedback handler when given), after committing the residency set, then signals `event`
    /// to `serial` on the queue. The job is not committed again until recycled, and a job whose
    /// encoding Metal refused is never committed.
    ///
    /// One thread commits a queue's jobs, in increasing serial order (the executor's commit
    /// path): the event's value must never run ahead of a commit, or [`Pool12::retire`] would
    /// recycle a job the GPU still reads. A committed job is dropped only after its serial
    /// completed (or kept in a [`Pool12`]).
    pub(crate) fn commit(
        &mut self,
        queue: &mtl::Mtl4Queue,
        res: &Residency12,
        event: &mtl::SharedEvent,
        serial: u64,
        feedback: Option<&Feedback12>,
    ) -> Result<(), String> {
        Job12::commit_chain(&mut [self], queue, res, serial, feedback)?;
        queue.signal_event(event, serial);
        Ok(())
    }

    /// Validates that this job can be committed via [`Self::commit_no_signal`] before any
    /// queue-level operation (`waitForDrawable:`) is issued (PQ1 M5).
    pub(crate) fn can_commit(&self, queue: &mtl::Mtl4Queue) -> Result<(), String> {
        if self.serial != 0 {
            return Err(format!("job already committed (serial {})", self.serial));
        }
        if let Some(e) = &self.error {
            return Err(format!("commit of a job Metal refused: {e}"));
        }
        if self.used == 0 {
            return Err("commit of 0 command buffers".into());
        }
        if self.suspended {
            return Err("commit of a job leaving a pass suspended".into());
        }
        let cbs: Vec<&mtl::Mtl4CommandBuffer> = self.cbs[..self.used].iter().collect();
        queue.can_commit_with_feedback(&cbs)
    }

    /// Commits this job's command buffers with `feedback` without signalling any event (PQ1:
    /// the caller calls `signalDrawable`, `in_cb_feedback`, `drawable.present()`, then signals
    /// the executor and gate events). Holds `res.commit_held()` through the commit so newly
    /// allocated data pages are resident.
    pub(crate) fn commit_no_signal(
        &mut self,
        queue: &mtl::Mtl4Queue,
        res: &Residency12,
        serial: u64,
        feedback: Feedback12,
    ) -> Result<(), String> {
        if serial == 0 {
            return Err("commit at serial 0".into());
        }
        self.can_commit(queue)?;
        let cbs: Vec<&mtl::Mtl4CommandBuffer> = self.cbs[..self.used].iter().collect();
        let _held = res.commit_held();
        queue.commit_with_feedback(
            &cbs,
            Box::new(move |fb| {
                feedback(Done12 {
                    serial,
                    error: fb.error,
                    gpu_start: fb.gpu_start,
                    gpu_end: fb.gpu_end,
                })
            }),
        )?;
        self.serial = serial;
        Ok(())
    }

    /// [`Job12::commit`] of several jobs in one `commit:count:`, their buffers in the given
    /// order, all at `serial`: the jobs of lists whose passes are suspended and resumed across
    /// them (`list::links`; S1 probe f) are committed this way, through
    /// `list::suspend::encode_chain`, only once every list of the chain encoded. Nothing is
    /// committed if any job is refused, or if the last one ends with a pass suspended (its
    /// resume is not in the commit).
    pub(crate) fn commit_chain(
        jobs: &mut [&mut Job12],
        queue: &mtl::Mtl4Queue,
        res: &Residency12,
        serial: u64,
        feedback: Option<&Feedback12>,
    ) -> Result<(), String> {
        for job in jobs.iter() {
            if job.serial != 0 {
                return Err(format!(
                    "job committed again (serial {} then {serial})",
                    job.serial
                ));
            }
            if let Some(e) = &job.error {
                return Err(format!("commit of a job Metal refused: {e}"));
            }
            if serial == 0 || job.used == 0 {
                return Err(format!(
                    "commit of {} command buffers at serial {serial}",
                    job.used
                ));
            }
        }
        if jobs.last().is_some_and(|j| j.suspended) {
            return Err("commit of a chain whose last job leaves a pass suspended".into());
        }
        let cbs: Vec<&mtl::Mtl4CommandBuffer> =
            jobs.iter().flat_map(|j| j.cbs[..j.used].iter()).collect();
        // the residency set's lock is held from its commit through the queue commit: no
        // encode-ahead worker adds a page in between, so the queue commit sees exactly the
        // committed set. Kept (cheap: one uncontended mutex per group): d12n::gpu_s3b passed
        // with it held on 2026-11-27 (validation on, a thread adding write-combined pages
        // through the commit), which cannot show the lock unneeded
        let _held = res.commit_held();
        match feedback {
            Some(f) => {
                let f = f.clone();
                queue.commit_with_feedback(
                    &cbs,
                    Box::new(move |fb| {
                        f(Done12 {
                            serial,
                            error: fb.error,
                            gpu_start: fb.gpu_start,
                            gpu_end: fb.gpu_end,
                        })
                    }),
                )?
            }
            None => queue.commit(&cbs)?,
        }
        for job in jobs {
            job.serial = serial;
        }
        Ok(())
    }
}

/// A worker's transient jobs for re-encodes (H3), recycled once their serial completed.
pub(crate) struct Pool12 {
    free: Vec<Job12>,
    /// Committed jobs in serial order.
    busy: VecDeque<Job12>,
    /// Free jobs kept; more are dropped (their pages leave the residency set).
    keep: usize,
}

impl Pool12 {
    pub(crate) fn new(keep: usize) -> Self {
        Pool12 {
            free: Vec::new(),
            busy: VecDeque::new(),
            keep,
        }
    }

    /// Moves jobs whose serial is at most `completed` to the free list.
    pub(crate) fn retire(&mut self, completed: u64) -> Result<(), String> {
        while self.busy.front().is_some_and(|j| j.serial <= completed) {
            let mut j = self.busy.pop_front().expect("front checked");
            j.recycle()?;
            if self.free.len() < self.keep {
                self.free.push(j);
            }
        }
        Ok(())
    }

    /// A recycled job, if one is free (the caller makes a new one outside the pool's lock:
    /// [`Job12::new`] allocates Metal objects, and the pool is shared with the encode-ahead
    /// workers).
    pub(crate) fn take_free(&mut self, completed: u64) -> Result<Option<Job12>, String> {
        self.retire(completed)?;
        Ok(self.free.pop())
    }

    /// A recycled job, or a new one.
    pub(crate) fn take(
        &mut self,
        dev: &mtl::Device,
        res: &Arc<Residency12>,
        completed: u64,
    ) -> Result<Job12, String> {
        self.retire(completed)?;
        match self.free.pop() {
            Some(j) => Ok(j),
            None => Job12::new(dev, res, MAX_PAGES),
        }
    }

    /// Hands a job back: a committed job waits for its serial (kept in serial order), any
    /// other is recycled now (nothing of it reached the GPU).
    pub(crate) fn give(&mut self, mut job: Job12) -> Result<(), String> {
        if job.serial != 0 {
            let i = self.busy.partition_point(|b| b.serial <= job.serial);
            self.busy.insert(i, job);
            return Ok(());
        }
        job.recycle()?;
        if self.free.len() < self.keep {
            self.free.push(job);
        }
        Ok(())
    }

    /// Committed jobs not yet retired.
    pub(crate) fn in_flight(&self) -> usize {
        self.busy.len()
    }
}

impl Drop for Pool12 {
    /// Jobs still in flight are leaked, not freed: the GPU may still read their command
    /// buffers, allocator memory and pages (Metal 4 retains none of them).
    fn drop(&mut self) {
        for j in self.busy.drain(..) {
            std::mem::forget(j);
        }
    }
}

fn mtl_store(s: StoreAction) -> mtl::StoreAction {
    match s {
        StoreAction::DontCare => mtl::StoreAction::DontCare,
        StoreAction::Store => mtl::StoreAction::Store,
        StoreAction::Resolve => mtl::StoreAction::MultisampleResolve,
        StoreAction::StoreAndResolve => mtl::StoreAction::StoreAndMultisampleResolve,
        StoreAction::Unknown => mtl::StoreAction::Unknown,
    }
}

fn mtl_load<T>(l: LoadAction, clear: T) -> mtl::Load<T> {
    match l {
        LoadAction::DontCare => mtl::Load::DontCare,
        LoadAction::Load => mtl::Load::Load,
        LoadAction::Clear => mtl::Load::Clear(clear),
    }
}

fn mtl_prim(p: Prim) -> mtl::Primitive {
    match p {
        Prim::Point => mtl::Primitive::Point,
        Prim::Line => mtl::Primitive::Line,
        Prim::LineStrip => mtl::Primitive::LineStrip,
        Prim::Triangle => mtl::Primitive::Triangle,
        Prim::TriangleStrip => mtl::Primitive::TriangleStrip,
    }
}

fn mtl_index(t: IndexType) -> mtl::IndexType {
    match t {
        IndexType::U16 => mtl::IndexType::U16,
        IndexType::U32 => mtl::IndexType::U32,
    }
}

fn mtl_stages(s: Stages) -> mtl::Stages {
    mtl::Stages(s.0 as usize)
}

fn mtl_vis(v: Visibility) -> mtl::Visibility {
    mtl::Visibility(v.0 as usize)
}

/// Every render stage the render table serves (enc.rs module docs).
const TABLE_STAGES: mtl::RenderStages = mtl::RenderStages(
    mtl::RenderStages::VERTEX.0
        | mtl::RenderStages::FRAGMENT.0
        | mtl::RenderStages::OBJECT.0
        | mtl::RenderStages::MESH.0,
);

/// The open encoder's kind.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Open {
    None,
    Render,
    Compute,
}

/// One list's encoding into a [`Job12`] ([`Job12::encoder`]).
pub(crate) struct Enc<'a> {
    dev: &'a mtl::Device,
    res: &'a Residency12,
    tables: &'a mut Tables12,
    alloc: &'a mtl::Mtl4Allocator,
    cbs: &'a mut Vec<mtl::Mtl4CommandBuffer>,
    used: &'a mut usize,
    error: &'a mut Option<String>,
    stamps: Option<&'a mtl::CounterHeap>,
    stamps_used: &'a mut u32,
    stamp_scale: Option<(u32, u32)>,
    stamp_fence: &'a mtl::Fence,
    /// The job's [`Job12::suspended`]: set by every encoder open.
    suspended: &'a mut bool,
}

impl Enc<'_> {
    /// The first Metal-side refusal, if any: the job must not be committed.
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Attaches an additional residency set (e.g., `CAMetalLayer.residencySet`) to the
    /// recording command buffer (after `begin_buffer`, before `end_buffer`; PQ1 H3).
    pub(crate) fn use_extra_residency(&mut self, set: &mtl::ResidencySet) {
        let r = match self.cb() {
            Some(cb) => cb.use_residency_set(set),
            None => Err("useResidencySet outside a recording buffer".into()),
        };
        self.note(r);
    }

    fn note(&mut self, r: Result<(), String>) {
        if let Err(e) = r {
            self.error.get_or_insert(e);
        }
    }

    fn fail(&mut self, what: &str, needs: &str) {
        self.error
            .get_or_insert_with(|| format!("{what} without {needs}"));
    }

    fn cb(&mut self) -> Option<&mut mtl::Mtl4CommandBuffer> {
        let cb = self.cbs.get_mut(self.used.checked_sub(1)?)?;
        (cb.state() == mtl::CbState::Recording).then_some(cb)
    }

    fn open(&mut self) -> Open {
        let Some(cb) = self.cb() else {
            return Open::None;
        };
        if cb.render_encoder().is_some() {
            Open::Render
        } else if cb.compute_encoder().is_some() {
            Open::Compute
        } else {
            Open::None
        }
    }

    fn render(&mut self, what: &str) -> Option<&mut mtl::Mtl4RenderEncoder> {
        if self.open() != Open::Render {
            self.fail(what, "a render encoder");
            return None;
        }
        self.cb()?.render_encoder()
    }

    fn compute(&mut self, what: &str) -> Option<&mut mtl::Mtl4ComputeEncoder> {
        if self.open() != Open::Compute {
            self.fail(what, "a compute encoder");
            return None;
        }
        self.cb()?.compute_encoder()
    }

    fn copies(&mut self, what: &str) -> Option<&mut mtl::BlitEncoder> {
        Some(self.compute(what)?.copies())
    }

    /// The table of the open encoder's kind.
    fn table(&mut self, what: &str) -> Option<&mut mtl::ArgumentTable> {
        match self.open() {
            Open::Render => Some(&mut self.tables.render),
            Open::Compute => Some(&mut self.tables.compute),
            Open::None => {
                self.fail(what, "an open encoder");
                None
            }
        }
    }
}

impl Enc12 for Enc<'_> {
    type B = Mtl;

    fn begin_buffer(&mut self) {
        if *self.used == self.cbs.len() {
            match self.dev.new_mtl4_command_buffer() {
                Ok(cb) => self.cbs.push(cb),
                Err(e) => return self.note(Err(e)),
            }
        }
        let r = self.cbs[*self.used].begin(self.alloc);
        if r.is_ok() {
            *self.used += 1;
        }
        self.note(r);
    }

    fn use_residency(&mut self) {
        let set = self.res.set();
        let r = match self.cb() {
            Some(cb) => cb.use_residency_set(set),
            None => Err("useResidencySet outside a recording buffer".into()),
        };
        self.note(r);
    }

    fn end_buffer(&mut self) {
        let r = match self.cb() {
            Some(cb) => cb.end(),
            None => Err("endCommandBuffer outside a recording buffer".into()),
        };
        self.note(r);
    }

    fn open_render(&mut self, desc: &PassDesc<'_, Mtl>) -> bool {
        let mut colors = [None; 8];
        let mut n = 0;
        for c in &desc.colors {
            let Some(slot) = colors.get_mut(c.index as usize) else {
                self.note(Err(format!("colour attachment {}", c.index)));
                return false;
            };
            *slot = Some(mtl::PassColor {
                texture: c.target.tex,
                level: c.target.level,
                slice: c.target.slice,
                load: mtl_load(c.load, c.clear),
                store: mtl_store(c.store),
                resolve: c.resolve.map(|r| mtl::PassResolve {
                    texture: r.tex,
                    level: r.level,
                    slice: r.slice,
                }),
            });
            n = n.max(c.index as usize + 1);
        }
        let empty = n == 0 && desc.depth.is_none() && desc.stencil.is_none();
        let pass = mtl::Mtl4Pass {
            colors: &colors[..n],
            depth: desc.depth.as_ref().map(|d| mtl::PassDepth {
                texture: d.target.tex,
                level: d.target.level,
                slice: d.target.slice,
                load: mtl_load(d.load, d.clear),
                store: mtl_store(d.store),
            }),
            stencil: desc.stencil.as_ref().map(|s| mtl::PassStencil {
                texture: s.target.tex,
                level: s.target.level,
                slice: s.target.slice,
                load: mtl_load(s.load, s.clear),
                store: mtl_store(s.store),
            }),
            size: empty.then_some((desc.width, desc.height)),
            default_samples: if empty { desc.samples } else { 0 },
            visibility: desc.visibility,
            ..Default::default()
        };
        let mut options = mtl::RenderEncoderOptions::NONE;
        if desc.suspending {
            options = options | mtl::RenderEncoderOptions::SUSPENDING;
        }
        if desc.resuming {
            options = options | mtl::RenderEncoderOptions::RESUMING;
        }
        let Some(cb) = self.cbs.get_mut(self.used.wrapping_sub(1)) else {
            self.fail("render pass", "a recording buffer");
            return false;
        };
        let r = cb
            .render_pass(&pass, options)
            .map(|e| e.set_argument_table(&self.tables.render, TABLE_STAGES));
        let ok = r.is_ok();
        self.note(r);
        *self.suspended = ok && desc.suspending;
        ok
    }

    fn open_compute(&mut self) -> bool {
        let Some(cb) = self.cbs.get_mut(self.used.wrapping_sub(1)) else {
            self.fail("compute encoder", "a recording buffer");
            return false;
        };
        let r = cb
            .compute()
            .map(|e| e.set_argument_table(&self.tables.compute));
        let ok = r.is_ok();
        self.note(r);
        *self.suspended = false;
        ok
    }

    fn end_encoder(&mut self) {
        if let Some(cb) = self.cb() {
            cb.end_encoding();
        }
    }

    fn queue_barrier(&mut self, after: Stages, before: Stages, vis: Visibility) {
        let (a, b, v) = (mtl_stages(after), mtl_stages(before), mtl_vis(vis));
        match self.open() {
            Open::Render => {
                if let Some(e) = self.render("barrier") {
                    e.barrier_after_queue_stages(a, b, v);
                }
            }
            Open::Compute => {
                if let Some(e) = self.compute("barrier") {
                    e.barrier_after_queue_stages(a, b, v);
                }
            }
            Open::None => self.fail("queue barrier", "an open encoder"),
        }
    }

    fn encoder_barrier(&mut self, after: Stages, before: Stages, vis: Visibility) {
        let (a, b, v) = (mtl_stages(after), mtl_stages(before), mtl_vis(vis));
        match self.open() {
            Open::Render => {
                if let Some(e) = self.render("barrier") {
                    e.barrier_after_encoder_stages(a, b, v);
                }
            }
            Open::Compute => {
                if let Some(e) = self.compute("barrier") {
                    e.barrier_after_encoder_stages(a, b, v);
                }
            }
            Open::None => self.fail("encoder barrier", "an open encoder"),
        }
    }

    fn set_address(&mut self, index: u32, addr: u64) {
        let Some(t) = self.table("setAddress") else {
            return;
        };
        let r = t.set_address(index, addr);
        self.note(r);
    }

    fn set_vertex_buffer(&mut self, index: u32, addr: u64, stride: u32) {
        if self.render("vertex buffer").is_none() {
            return;
        }
        let r = self.tables.render.set_address_stride(index, addr, stride);
        self.note(r);
    }

    fn set_sampler(&mut self, index: u32, id: u64) {
        let Some(t) = self.table("setSamplerID") else {
            return;
        };
        let r = t.set_sampler(index, id);
        self.note(r);
    }

    fn set_render_pso(&mut self, pso: &mtl::RenderPipeline) {
        if let Some(e) = self.render("render PSO") {
            e.set_pipeline(pso);
        }
    }

    fn set_depth_stencil(&mut self, ds: Option<&Arc<mtl::DepthStencilState>>) {
        if let Some(e) = self.render("depth-stencil state") {
            e.set_depth_stencil_state(ds.map(|d| &**d));
        }
    }

    fn set_raster(&mut self, r: &Raster) {
        let Some(e) = self.render("raster state") else {
            return;
        };
        e.set_cull_mode(match r.cull {
            Cull::None => mtl::CullMode::None,
            Cull::Front => mtl::CullMode::Front,
            Cull::Back => mtl::CullMode::Back,
        });
        e.set_front_facing_winding(if r.front_ccw {
            mtl::Winding::CounterClockwise
        } else {
            mtl::Winding::Clockwise
        });
        e.set_triangle_fill_mode(if r.wireframe {
            mtl::FillMode::Lines
        } else {
            mtl::FillMode::Fill
        });
        e.set_depth_bias(r.depth_bias, r.slope_scale, r.bias_clamp);
        e.set_depth_clip_mode(if r.depth_clip {
            mtl::DepthClip::Clip
        } else {
            mtl::DepthClip::Clamp
        });
    }

    fn set_viewports(&mut self, v: &[Viewport]) {
        let vs: Vec<[f32; 6]> = v
            .iter()
            .map(|v| [v.x, v.y, v.w, v.h, v.znear, v.zfar])
            .collect();
        let Some(e) = self.render("viewports") else {
            return;
        };
        let r = e.set_viewports(&vs);
        self.note(r);
    }

    fn set_scissors(&mut self, s: &[Scissor]) {
        let rs: Vec<[u32; 4]> = s.iter().map(|s| [s.x, s.y, s.w, s.h]).collect();
        let Some(e) = self.render("scissors") else {
            return;
        };
        let r = e.set_scissors(&rs);
        self.note(r);
    }

    fn set_blend_color(&mut self, rgba: [f32; 4]) {
        if let Some(e) = self.render("blend colour") {
            e.set_blend_color(rgba);
        }
    }

    fn set_stencil_ref(&mut self, front: u32, back: u32) {
        if let Some(e) = self.render("stencil reference") {
            e.set_stencil_references(front, back);
        }
    }

    fn set_depth_bounds(&mut self, min: f32, max: f32) {
        let dev = self.dev;
        let Some(e) = self.render("depth bounds") else {
            return;
        };
        if !e.set_depth_test_bounds(dev, min, max) {
            self.note(Err("depth bounds test unsupported".into()));
        }
    }

    fn set_store(&mut self, att: Attachment, action: StoreAction) {
        let s = mtl_store(action);
        let Some(e) = self.render("store action") else {
            return;
        };
        let r = match att {
            Attachment::Color(i) => e.set_color_store_action(i as usize, s),
            Attachment::Depth => e.set_depth_store_action(s),
            Attachment::Stencil => e.set_stencil_store_action(s),
        };
        self.note(r);
    }

    fn draw(&mut self, prim: Prim, start: u32, count: u32, instances: u32, base_instance: u32) {
        if let Some(e) = self.render("draw") {
            e.draw(mtl_prim(prim), start, count, instances, base_instance);
        }
    }

    fn draw_indexed(
        &mut self,
        prim: Prim,
        ty: IndexType,
        index_addr: u64,
        index_len: u64,
        count: u32,
        instances: u32,
        base_vertex: i32,
        base_instance: u32,
    ) {
        if let Some(e) = self.render("indexed draw") {
            e.draw_indexed(
                mtl_prim(prim),
                count,
                mtl_index(ty),
                index_addr,
                index_len,
                instances,
                base_vertex,
                base_instance,
            );
        }
    }

    fn draw_indirect(&mut self, prim: Prim, args: u64) {
        if let Some(e) = self.render("indirect draw") {
            e.draw_indirect(mtl_prim(prim), args);
        }
    }

    fn draw_indexed_indirect(
        &mut self,
        prim: Prim,
        ty: IndexType,
        index_addr: u64,
        index_len: u64,
        args: u64,
    ) {
        if let Some(e) = self.render("indexed indirect draw") {
            e.draw_indexed_indirect(mtl_prim(prim), mtl_index(ty), index_addr, index_len, args);
        }
    }

    fn draw_mesh(&mut self, groups: [u32; 3], object_threads: [u32; 3], mesh_threads: [u32; 3]) {
        if let Some(e) = self.render("mesh draw") {
            e.draw_mesh_threadgroups(groups, object_threads, mesh_threads);
        }
    }

    fn draw_mesh_indirect(&mut self, args: u64, object_threads: [u32; 3], mesh_threads: [u32; 3]) {
        if let Some(e) = self.render("indirect mesh draw") {
            e.draw_mesh_threadgroups_indirect(args, object_threads, mesh_threads);
        }
    }

    fn set_compute_pso(&mut self, pso: &mtl::ComputePipeline) {
        if let Some(e) = self.compute("compute PSO") {
            e.set_pipeline(pso);
        }
    }

    fn dispatch(&mut self, groups: [u32; 3], threads: [u32; 3]) {
        if let Some(e) = self.compute("dispatch") {
            e.dispatch_threadgroups(groups, threads);
        }
    }

    fn dispatch_indirect(&mut self, args: u64, threads: [u32; 3]) {
        if let Some(e) = self.compute("indirect dispatch") {
            e.dispatch_threadgroups_indirect(args, threads);
        }
    }

    fn copy_buffer(
        &mut self,
        src: &mtl::Buffer,
        src_off: u64,
        dst: &mtl::Buffer,
        dst_off: u64,
        len: u64,
    ) {
        let Some(c) = self.copies("buffer copy") else {
            return;
        };
        let r = c.copy_buffer(src, src_off as usize, dst, dst_off as usize, len as usize);
        self.note(r);
    }

    fn copy_texture(
        &mut self,
        src: Sub<'_, Mtl>,
        origin: [u32; 3],
        size: [u32; 3],
        dst: Sub<'_, Mtl>,
        dst_origin: [u32; 3],
    ) {
        let Some(c) = self.copies("texture copy") else {
            return;
        };
        let r = c.copy_texture(
            src.tex,
            (src.level, src.slice),
            (origin.into(), size.into()),
            dst.tex,
            (dst.level, dst.slice),
            dst_origin.into(),
        );
        self.note(r);
    }

    fn copy_buffer_to_texture(
        &mut self,
        src: &mtl::Buffer,
        layout: BufImage,
        size: [u32; 3],
        dst: Sub<'_, Mtl>,
        dst_origin: [u32; 3],
    ) {
        let Some(c) = self.copies("buffer to texture copy") else {
            return;
        };
        let r = c.copy_buffer_to_box(
            src,
            layout.offset as usize,
            (layout.row_pitch as usize, layout.image_pitch as usize),
            dst.tex,
            dst.level,
            dst.slice,
            (dst_origin.into(), size.into()),
        );
        self.note(r);
    }

    fn copy_texture_to_buffer(
        &mut self,
        src: Sub<'_, Mtl>,
        origin: [u32; 3],
        size: [u32; 3],
        dst: &mtl::Buffer,
        layout: BufImage,
    ) {
        let Some(c) = self.copies("texture to buffer copy") else {
            return;
        };
        let r = c.copy_box_to_buffer(
            src.tex,
            src.level,
            src.slice,
            (origin.into(), size.into()),
            dst,
            layout.offset as usize,
            (layout.row_pitch as usize, layout.image_pitch as usize),
        );
        self.note(r);
    }

    fn fill_buffer(&mut self, buf: &mtl::Buffer, off: u64, len: u64, value: u8) {
        let Some(c) = self.copies("buffer fill") else {
            return;
        };
        let r = c.fill_buffer(buf, off as usize, len as usize, value);
        self.note(r);
    }

    fn write_timestamp(&mut self, heap: &Stamps12, index: u32) {
        let heap = heap.0.lock().unwrap_or_else(|p| p.into_inner());
        let g = mtl::TimestampGranularity::Precise;
        let r = match self.open() {
            Open::Render => match self.render("timestamp") {
                Some(e) => e.write_timestamp(g, mtl::RenderStages::FRAGMENT, &heap, index),
                None => return,
            },
            Open::Compute => match self.compute("timestamp") {
                Some(e) => e.write_timestamp(g, &heap, index),
                None => return,
            },
            Open::None => match self.cb() {
                Some(cb) => cb.write_timestamp(&heap, index),
                None => Err("timestamp outside a recording buffer".into()),
            },
        };
        self.note(r);
    }

    fn set_visibility_mode(&mut self, mode: VisMode, offset: u64) {
        let m = match mode {
            VisMode::Disabled => mtl::VisibilityMode::Disabled,
            VisMode::Counting => mtl::VisibilityMode::Counting,
        };
        let Some(e) = self.render("visibility result mode") else {
            return;
        };
        let r = e.set_visibility_result_mode(m, offset as usize);
        self.note(r);
    }

    fn timestamp(&mut self) -> Option<u32> {
        let heap = self.stamps?;
        let index = *self.stamps_used;
        if index >= heap.count() {
            return None;
        }
        let g = mtl::TimestampGranularity::Precise;
        let r = match self.open() {
            Open::Render => self.render("timestamp")?.write_timestamp(
                g,
                mtl::RenderStages::FRAGMENT,
                heap,
                index,
            ),
            Open::Compute | Open::None => {
                Err("timestamp outside a render encoder (unordered: list::query::stamp)".into())
            }
        };
        let ok = r.is_ok();
        self.note(r);
        ok.then(|| {
            *self.stamps_used += 1;
            index
        })
    }

    fn resolve_timestamps(&mut self, first: u32, n: u32, dst: &mtl::Buffer, offset: u64) {
        let Some(heap) = self.stamps else {
            return self.fail("counter heap resolve", "a counter heap");
        };
        let fence = self.stamp_fence;
        let r = match self.cb() {
            Some(cb) => cb.resolve_counter_heap(heap, first, n, dst, offset, Some(fence)),
            None => Err("counter heap resolve outside a recording buffer".into()),
        };
        self.note(r);
    }

    fn stamp_scale(&self) -> Option<(u32, u32)> {
        self.stamp_scale
    }

    fn stamp_fence(&mut self) {
        let fence = self.stamp_fence;
        let Some(e) = self.compute("timestamp fence") else {
            return;
        };
        e.update_fence(fence, mtl::Stages::DISPATCH | mtl::Stages::BLIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_pack_into_pages_aligned() {
        assert_eq!(place(0, 24, 8), Some(0));
        assert_eq!(place(24, 16, 256), Some(256));
        assert_eq!(place(13, 4, 4), Some(16));
        assert_eq!(place(PAGE - 8, 8, 8), Some(PAGE - 8));
        assert_eq!(place(PAGE - 7, 8, 8), None, "past the page");
        assert_eq!(place(0, PAGE + 1, 8), None, "larger than a page");
        assert_eq!(place(0, 8, 0), Some(0), "align 0 = 1");
        assert_eq!(place(0, 8, 12), None, "not a power of two");
        assert_eq!(place(usize::MAX - 2, 1, 8), None, "no overflow");
    }

    #[test]
    fn a_truncate_keeps_an_error_raised_before_its_mark() {
        let err = || Some("refused".to_string());
        assert_eq!(
            error_after_truncate(err(), Mark12(2, true, false, 0)),
            err(),
            "an earlier list's refusal: the job is never committed"
        );
        assert_eq!(
            error_after_truncate(err(), Mark12(2, false, false, 0)),
            None,
            "the dropped list's refusal goes with it"
        );
        assert_eq!(error_after_truncate(None, Mark12(0, false, false, 0)), None);
    }

    #[test]
    fn residency_counts_each_object() {
        let mut r = Refs::default();
        assert!(r.add(1));
        assert!(!r.add(1), "second add of the same object");
        assert!(r.dirty);
        r.dirty = false;
        assert!(!r.remove(1), "one reference left");
        assert!(!r.dirty);
        assert!(r.remove(1), "last reference");
        assert!(r.dirty);
        assert!(!r.remove(1), "unknown object");
        assert!(!r.remove(7));
    }

    #[test]
    fn enum_values_are_metals() {
        for (a, b) in [
            (StoreAction::DontCare, 0),
            (StoreAction::Store, 1),
            (StoreAction::Resolve, 2),
            (StoreAction::StoreAndResolve, 3),
            (StoreAction::Unknown, 4),
        ] {
            assert_eq!(mtl_store(a) as usize, b);
        }
        for p in [
            Prim::Point,
            Prim::Line,
            Prim::LineStrip,
            Prim::Triangle,
            Prim::TriangleStrip,
        ] {
            assert_eq!(mtl_prim(p) as usize, p as usize);
        }
        assert_eq!(mtl_index(IndexType::U32) as usize, 1);
        assert_eq!(mtl_stages(Stages::ALL).0, isize::MAX as usize);
        assert_eq!(mtl_vis(Visibility::ALIAS).0, 3);
        assert_eq!(TABLE_STAGES.0, 1 | 2 | 8 | 16);
        assert!(matches!(
            mtl_load(LoadAction::Clear, [1.0; 4]),
            mtl::Load::Clear([1.0, 1.0, 1.0, 1.0])
        ));
    }
}

/// GPU probe of the adapter: hand-written MSL without loops, bounded waits,
/// run in a child with Metal's API validation on.
///
/// The probes are `#[ignore]`: no host test filter or gate run starts them (two runs inside an
/// FPS window came from a plain `--lib d12n` filter). Run them only explicitly, through the gate
/// invocation, outside the FPS windows (22:00-06:00, 13:00-15:00) and never while
/// ~/.vmmate/locks/quiet exists. Gate line copied from scripts/check.sh:
///   gpu_gate "tests gpu" cargo test -p vmmate-gpu -- --test-threads=1
/// Explicit run:
///   scripts/with-lock.sh gpu-tests scripts/nocrash.sh cargo test -p vmmate-gpu --lib \
///     -- --test-threads=1 --include-ignored --nocapture d12n::mtl4::gpu::
#[cfg(test)]
pub(crate) mod gpu {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::d12n::barrier::BarrierMode;
    use crate::d12n::list::{NoHooks, encode_list};
    use crate::d12n::reg::{
        Buf12, GfxPso12, Obj12, Reg12, RootSig12, RootSlot, View12, ViewTarget,
    };
    use vmmate_gpucmd::cmd12::{self, Bind, Cmd12};
    use vmmate_gpucmd::wire::List;

    pub(crate) const CHILD: &str = "VMMATE_D12N_MTL4_PROBE_CHILD";
    pub(crate) const GPU_WAIT: Duration = Duration::from_secs(5);

    /// Reruns test `name` of this binary in a child with validation on; panics unless it passed.
    /// A child still running after 120 s is left alone.
    pub(crate) fn must_pass(name: &str) {
        let mut child = Command::new(std::env::current_exe().expect("test binary"))
            .args([
                name,
                "--exact",
                "--test-threads=1",
                "--nocapture",
                "--include-ignored",
            ])
            .env(CHILD, "1")
            .env(vmmate_gpulock::HELD_BY_VAR, std::process::id().to_string())
            .env("MTL_DEBUG_LAYER", "1")
            .env("MTL_DEBUG_LAYER_ERROR_MODE", "assert")
            .env("MTL_DEBUG_LAYER_WARNING_MODE", "nslog")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the probe child");
        let pipe = |r: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut s = String::new();
                if let Some(mut r) = r {
                    let _ = r.read_to_string(&mut s);
                }
                s
            })
        };
        let out = pipe(
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let err = pipe(
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let end = Instant::now() + Duration::from_secs(120);
        let status = loop {
            if let Some(s) = child.try_wait().expect("child status") {
                break s;
            }
            assert!(
                Instant::now() < end,
                "probe child {} ({name}) still running after 120 s: left running, not killed",
                child.id()
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        let text = format!(
            "{}{}",
            out.join().unwrap_or_default(),
            err.join().unwrap_or_default()
        );
        for l in text
            .lines()
            .filter_map(|l| l.find("FACT ").map(|i| &l[i..]))
        {
            eprintln!("{l} [validation on]");
        }
        assert!(
            text.contains("Metal API Validation Enabled"),
            "the validation layer did not load:\n{text}"
        );
        assert!(
            status.success() && !text.contains("failed assertion"),
            "{name} failed under Metal validation:\n{text}"
        );
    }

    const SHADER: &str = "#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; };
vertex V vs_main(uint vid [[vertex_id]]) {
    V o;
    o.pos = float4(vid == 2 ? 0.0 : -1.0, vid == 1 ? 1.0 : -1.0, 0.0, 1.0);
    return o;
}
fragment float4 ps_main(constant float4& root [[buffer(0)]]) { return root; }
";

    const SIG: u32 = 1;
    const PSO: u32 = 2;
    const RT: u32 = 10;
    const RTV: u32 = 11;
    const W: u32 = 64;
    const H: u32 = 32;

    fn list(color: [f32; 4]) -> Vec<Cmd12<'static>> {
        let values: &'static [u32] = Box::leak(Box::new(color.map(f32::to_bits)));
        vec![
            Cmd12::SetRootSig {
                bind: Bind::Graphics,
                sig: SIG,
            },
            Cmd12::SetPso { pso: PSO },
            Cmd12::Topology(4),
            Cmd12::Viewports(List::Slice(&[cmd12::Viewport {
                x: 0.0,
                y: 0.0,
                width: W as f32,
                height: H as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }])),
            Cmd12::ClearRtv {
                view: RTV,
                color: [0.0, 0.0, 0.0, 1.0],
                rects: List::Slice(&[]),
            },
            Cmd12::Targets {
                rtvs: List::Slice(&[RTV]),
                dsv: 0,
                flags: 0,
            },
            Cmd12::RootConsts {
                bind: Bind::Graphics,
                param: 0,
                first: 0,
                values: List::Slice(values),
            },
            Cmd12::Draw {
                vertices: 3,
                instances: 1,
                first_vertex: 0,
                first_instance: 0,
            },
        ]
    }

    fn rgba(px: &[u8], x: u32, y: u32) -> [u8; 4] {
        let i = ((y * W + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    }

    fn near(a: [u8; 4], b: [u8; 4]) -> bool {
        a.iter().zip(b).all(|(&a, b)| a.abs_diff(b) <= 1)
    }

    /// A hand-built Cmd12 list (root signature, PSO, viewport, RTV clear, targets, root
    /// constants, one draw) through `encode_list` on the MTL4 adapter: clear folded into the
    /// pass's load action, colour from the root record at buffer(0), committed with feedback.
    /// Then the job goes through the pool (retired by serial, recycled) and the list is encoded
    /// again into it in another colour (H3: re-record, never recommit).
    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn adapter_draws_a_cmd12_list() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass("d12n::mtl4::gpu::adapter_draws_a_cmd12_list");
        }
        let dev = mtl::Device::system_default().expect("Metal device");
        if let Some(why) = dev.mtl4_commands_unavailable() {
            println!("FACT d12n-mtl4: skipped, no Metal 4 command buffers: {why}");
            return;
        }
        let queue = dev.new_mtl4_queue("d12n-probe").expect("MTL4 queue");
        let res = Arc::new(Residency12::new(&dev, &queue).expect("residency set"));
        let mut tables = Tables12::new(&dev).expect("argument tables");
        let event = dev.new_shared_event().expect("event");
        let dummy = dev.new_buffer(64 << 10).expect("dummy buffer");
        res.add_buffer(&dummy);
        let reg = Reg12::<Mtl>::new(Buf12 {
            addr: dummy.gpu_address(),
            len: 64 << 10,
            buf: dummy,
        });
        reg.insert(
            SIG,
            Obj12::RootSig(RootSig12 {
                len: 16,
                params: vec![RootSlot::Consts { offset: 0, num: 4 }],
            }),
        );
        let lib = dev.compile(SHADER).expect("MSL");
        let (vs, ps) = (
            lib.function("vs_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        let pso = dev
            .new_render_pipeline(&mtl::PipelineDesc {
                vertex: &vs,
                fragment: Some(&ps),
                colors: &[Some(mtl::PixelFormat::Rgba8Unorm)],
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            })
            .expect("pipeline");
        reg.insert(
            PSO,
            Obj12::Gfx(GfxPso12 {
                pso,
                ds: None,
                raster: Raster::default(),
                root_sig: SIG,
                mesh: None,
                tess: false,
                samplers: Default::default(),
            }),
        );
        let target = dev
            .new_texture_2d(
                mtl::PixelFormat::Rgba8Unorm,
                W,
                H,
                mtl::TextureUsage::RENDER_TARGET,
                mtl::StorageMode::Shared,
            )
            .expect("render target");
        res.add_texture(&target);
        let view = target
            .view(
                mtl::PixelFormat::Rgba8Unorm,
                mtl::TextureType::D2,
                0..1,
                0..1,
            )
            .expect("RTV");
        reg.insert(
            RTV,
            Obj12::View(View12 {
                resource: RT,
                target: ViewTarget::Texture {
                    tex: Arc::new(view),
                    level: 0,
                    slice: 0,
                    slices: 1,
                    width: W,
                    height: H,
                    samples: 1,
                    is_depth: false,
                    has_stencil: false,
                },
            }),
        );
        let (tx, rx) = mpsc::channel();
        let feedback: Feedback12 = Arc::new(move |d| {
            let _ = tx.send(d);
        });
        let mut pool = Pool12::new(2);
        let mut fact = String::from("FACT d12n-mtl4:");
        for (serial, color, want) in [
            (1u64, [0.25f32, 0.5, 0.75, 1.0], [64u8, 128, 191, 255]),
            (2, [1.0, 0.0, 0.5, 1.0], [255, 0, 128, 255]),
        ] {
            let mut job = pool.take(&dev, &res, serial - 1).expect("job");
            let out = {
                let (mut enc, pages) = job.encoder(&dev, &res, &mut tables);
                let out = encode_list(
                    &reg,
                    &mut list(color)[..],
                    &mut enc,
                    pages,
                    &mut NoHooks,
                    BarrierMode::Full,
                )
                .unwrap_or_else(|e| panic!("list failed: {e:?}"));
                assert_eq!(enc.error(), None);
                out
            };
            assert_eq!(out.buffers, 1);
            let mark = job.mark().expect("mark between lists");
            {
                let (mut enc, pages) = job.encoder(&dev, &res, &mut tables);
                let mut bad = [Cmd12::SetPso { pso: 999 }];
                let r = encode_list(
                    &reg,
                    &mut bad[..],
                    &mut enc,
                    pages,
                    &mut NoHooks,
                    BarrierMode::Full,
                );
                assert!(r.is_err(), "a list naming a missing PSO is refused");
            }
            assert_eq!(job.buffers(), 2);
            job.truncate(mark).expect("truncate to the mark");
            assert_eq!(job.buffers(), 1, "the refused list's buffer is discarded");
            job.commit(&queue, &res, &event, serial, Some(&feedback))
                .expect("commit");
            assert!(
                job.commit(&queue, &res, &event, serial + 10, None).is_err(),
                "second commit refused"
            );
            assert!(event.wait(serial, GPU_WAIT), "GPU timeout");
            let done = rx.recv_timeout(GPU_WAIT).expect("feedback within 5 s");
            assert_eq!((done.serial, &done.error), (serial, &None), "{done:?}");
            let px = target.read_all().expect("pixels");
            let (inside, outside) = (rgba(&px, 2, H - 3), rgba(&px, W - 4, 2));
            assert!(near(inside, want), "drawn {inside:?}, want {want:?}");
            assert!(near(outside, [0, 0, 0, 255]), "cleared {outside:?}");
            fact += &format!(
                " serial {serial}: drawn {inside:?}, cleared {outside:?}, GPU {:.1} us, {} data page(s);",
                (done.gpu_end - done.gpu_start) * 1e6,
                job.pages.pages.pages()
            );
            pool.give(job).expect("give back");
            drop(out);
        }
        assert_eq!(
            pool.in_flight(),
            1,
            "serial 2 still in flight until retired"
        );
        pool.retire(2).expect("retire");
        assert_eq!(pool.in_flight(), 0);
        println!("{fact} job re-recorded after its serial completed");
    }

    /// Device, MTL4 queue, residency set, argument tables and event for one probe; None (with
    /// a FACT line) without Metal 4 command buffers.
    pub(crate) fn rig(
        probe: &str,
    ) -> Option<(
        mtl::Device,
        mtl::Mtl4Queue,
        Arc<Residency12>,
        Tables12,
        mtl::SharedEvent,
    )> {
        let dev = mtl::Device::system_default().expect("Metal device");
        if let Some(why) = dev.mtl4_commands_unavailable() {
            println!("FACT {probe}: skipped, no Metal 4 command buffers: {why}");
            return None;
        }
        let queue = dev.new_mtl4_queue(probe).expect("MTL4 queue");
        let res = Arc::new(Residency12::new(&dev, &queue).expect("residency set"));
        let tables = Tables12::new(&dev).expect("argument tables");
        let event = dev.new_shared_event().expect("event");
        Some((dev, queue, res, tables, event))
    }

    const COPY_KERNEL: &str = "#include <metal_stdlib>
using namespace metal;
kernel void cs_main(device const uint* src [[buffer(0)]], device uint* dst [[buffer(1)]],
                    uint i [[thread_position_in_grid]]) { dst[i] = src[i] + 1u; }
";

    /// (i) A classic compute pipeline (`newComputePipelineStateWithFunction:error:`) dispatched
    /// through the adapter on an MTL4 compute encoder, its buffers bound by address in the
    /// compute argument table.
    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn classic_compute_pipeline_on_the_adapter() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass("d12n::mtl4::gpu::classic_compute_pipeline_on_the_adapter");
        }
        let Some((dev, queue, res, mut tables, event)) = rig("d12n-mtl4 compute") else {
            return;
        };
        let lib = dev.compile(COPY_KERNEL).expect("MSL");
        let pso = dev
            .new_compute_pipeline(&lib.function("cs_main").unwrap())
            .expect("classic compute pipeline");
        let src: Vec<u8> = (0..64u32).flat_map(|i| (i * 3).to_le_bytes()).collect();
        let a = dev.new_buffer_with_bytes(&src).expect("src");
        let b = dev.new_buffer(256).expect("dst");
        res.add_buffer(&a);
        res.add_buffer(&b);
        let mut job = Job12::new(&dev, &res, 4).expect("job");
        {
            let (mut enc, _) = job.encoder(&dev, &res, &mut tables);
            enc.begin_buffer();
            enc.use_residency();
            assert!(enc.open_compute());
            enc.queue_barrier(Stages::ALL, Stages::ALL, Visibility::DEVICE);
            enc.set_compute_pso(&pso);
            enc.set_address(0, a.gpu_address());
            enc.set_address(1, b.gpu_address());
            enc.dispatch([1, 1, 1], [64, 1, 1]);
            enc.end_encoder();
            enc.end_buffer();
            assert_eq!(enc.error(), None);
        }
        job.commit(&queue, &res, &event, 1, None).expect("commit");
        assert!(event.wait(1, GPU_WAIT), "GPU timeout");
        let mut out = vec![0u8; 256];
        b.read(0, &mut out).expect("read back");
        let got: Vec<u32> = out
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        let want: Vec<u32> = (0..64u32).map(|i| i * 3 + 1).collect();
        assert_eq!(got, want);
        println!(
            "FACT d12n-mtl4 compute: a classic compute pipeline (newComputePipelineStateWithFunction:error:) dispatched on an MTL4 compute encoder through the argument table wrote all 64 words"
        );
    }

    const MESH: &str = "#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; };
using M = metal::mesh<V, void, 3, 1, topology::triangle>;
[[mesh]] void ms_main(M m, uint t [[thread_index_in_threadgroup]]) {
    if (t == 0) {
        V v;
        v.pos = float4(-1.0, -1.0, 0.0, 1.0); m.set_vertex(0, v);
        v.pos = float4(-1.0, 1.0, 0.0, 1.0); m.set_vertex(1, v);
        v.pos = float4(0.0, -1.0, 0.0, 1.0); m.set_vertex(2, v);
        m.set_index(0, 0); m.set_index(1, 1); m.set_index(2, 2);
        m.set_primitive_count(1);
    }
}
fragment float4 ps_main(constant float4& root [[buffer(0)]]) { return root; }
";

    /// (ii) A classic mesh render pipeline (`MTLMeshRenderPipelineDescriptor`) drawn through the
    /// adapter with `drawMeshThreadgroups:` on an MTL4 render encoder, its colour read from a
    /// root record in the data pages (render table bound at Vertex|Fragment|Object|Mesh).
    #[test]
    #[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
    fn classic_mesh_pipeline_on_the_adapter() {
        vmmate_gpulock::gpu_test_guard!();
        if std::env::var_os(CHILD).is_none() {
            return must_pass("d12n::mtl4::gpu::classic_mesh_pipeline_on_the_adapter");
        }
        let Some((dev, queue, res, mut tables, event)) = rig("d12n-mtl4 mesh") else {
            return;
        };
        let lib = dev.compile(MESH).expect("MSL");
        let (ms, ps) = (
            lib.function("ms_main").unwrap(),
            lib.function("ps_main").unwrap(),
        );
        let pso = dev
            .new_mesh_pipeline(&mtl::MeshPipelineDesc {
                object: None,
                mesh: &ms,
                fragment: Some(&ps),
                colors: &[Some(mtl::PixelFormat::Rgba8Unorm)],
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                payload_bytes: 0,
                object_threads: 0,
                mesh_threads: 1,
                rasterize: true,
            })
            .expect("classic mesh pipeline");
        let target = dev
            .new_texture_2d(
                mtl::PixelFormat::Rgba8Unorm,
                W,
                H,
                mtl::TextureUsage::RENDER_TARGET,
                mtl::StorageMode::Shared,
            )
            .expect("render target");
        let target = Arc::new(target);
        res.add_texture(&target);
        let mut job = Job12::new(&dev, &res, 4).expect("job");
        {
            let (mut enc, pages) = job.encoder(&dev, &res, &mut tables);
            let rec: Vec<u8> = [0.25f32, 0.5, 0.75, 1.0]
                .iter()
                .flat_map(|f| f.to_le_bytes())
                .collect();
            let root = pages.pages.write(&rec, 16).expect("root record");
            enc.begin_buffer();
            enc.use_residency();
            let desc = PassDesc {
                colors: vec![super::super::enc::ColorAtt {
                    index: 0,
                    target: Sub {
                        tex: &target,
                        level: 0,
                        slice: 0,
                    },
                    load: LoadAction::Clear,
                    store: StoreAction::Unknown,
                    clear: [0.0, 0.0, 0.0, 1.0],
                    resolve: None,
                }],
                depth: None,
                stencil: None,
                width: W,
                height: H,
                samples: 1,
                visibility: None,
                suspending: false,
                resuming: false,
            };
            assert!(enc.open_render(&desc));
            enc.queue_barrier(Stages::ALL, Stages::ALL, Visibility::DEVICE);
            enc.set_render_pso(&pso);
            enc.set_viewports(&[Viewport {
                x: 0.0,
                y: 0.0,
                w: W as f32,
                h: H as f32,
                znear: 0.0,
                zfar: 1.0,
            }]);
            enc.set_address(0, root);
            enc.draw_mesh([1, 1, 1], [1, 1, 1], [1, 1, 1]);
            enc.set_store(Attachment::Color(0), StoreAction::Store);
            enc.end_encoder();
            enc.end_buffer();
            assert_eq!(enc.error(), None);
        }
        job.commit(&queue, &res, &event, 1, None).expect("commit");
        assert!(event.wait(1, GPU_WAIT), "GPU timeout");
        let px = target.read_all().expect("pixels");
        let (inside, outside) = (rgba(&px, 2, H - 3), rgba(&px, W - 4, 2));
        assert!(near(inside, [64, 128, 191, 255]), "drawn {inside:?}");
        assert!(near(outside, [0, 0, 0, 255]), "cleared {outside:?}");
        println!(
            "FACT d12n-mtl4 mesh: a classic mesh render pipeline (MTLMeshRenderPipelineDescriptor) drew with drawMeshThreadgroups on an MTL4 render encoder, colour from a root record by setAddress: drawn {inside:?}, cleared {outside:?}"
        );
    }
}
