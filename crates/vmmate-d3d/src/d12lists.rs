//! Native D3D12 lists, the submission side (docs/designs/d3d12-mtl4.md §5.3,
//! §13 H2): a device's arena pages and ack slots, command allocators that own an arena (epochs,
//! `AllocReset`), lists with generations, Close as Cmd12 records in the allocator's arena plus
//! one `ListClosed`, and ExecuteCommandLists as runs of `Execute12` and replayed lists in
//! submission order. Host-testable: the COM side (`com/d3d12`) wraps it, and the tests run it
//! against a recorder whose consumer advertises protocol 1.39 and `hello_flags::D3D12_MTL4`.
//!
//! Replay fallback: the executor stores a verdict
//! per list and a state per pipeline into device-lifetime [`Words`]. A list object goes native
//! only once a check of one of its closes passed (until then each close is sent as a check, a
//! dry run on the executor, and replays); a list the executor refused or lost is held on the
//! replay for 16, 32 ... 1024 generations, then checked again. At Execute a list whose pipelines
//! are not all ready, or whose close the executor lost, replays in its place in the run.
//!
//! Lock order: an allocator's arena, then the device's page pool or its recorder (a list's
//! serialisation may take the recorder for executor ids while it writes); a list's trust state
//! is taken under the arena's lock, and a device's words last (nothing is taken under them).

use std::ops::Range;
use std::sync::atomic::{
    AtomicU32, AtomicU64, Ordering::AcqRel, Ordering::Acquire, Ordering::Release,
};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use vmmate_d3d12::rootpack::{PackedKind, RootPack};
use vmmate_d3d12::rootsig::{RangeKind, ViewKind};
use vmmate_gpucmd::cmd::{ListRef, RootParam12, RootRange12, StaticSampler12, list_flags, verdict};
use vmmate_gpucmd::cmd12::{self, Cmd12};

use crate::d12arena::{AckTable, AllocArena, DEVICE_ACKS, DEVICE_PAGES, ListWriter, Pool};
use crate::d12native::{Caps, Cause, Device12, PASS_RESUMING, PASS_SUSPENDING};
use crate::recorder::Recorder;

/// The device's recorder, for one call.
pub trait Rec {
    fn with<R>(&self, f: impl FnOnce(&mut Recorder) -> R) -> Option<R>;
}

impl Rec for Mutex<Recorder> {
    fn with<R>(&self, f: impl FnOnce(&mut Recorder) -> R) -> Option<R> {
        self.lock().ok().map(|mut r| f(&mut r))
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Words in chunks of this many.
const WORD_CHUNK: usize = 1024;
/// At most this many chunks per device (256 Ki words, 2 MiB).
const WORD_CHUNKS: usize = 256;

/// A device's executor-written words (verdicts, pipeline states, the device word): chunks that
/// never move or go away while the device lives, so every address a record names stays valid.
/// A word is reused only once the executor can no longer store to it for its old owner: a list's
/// word once an `AllocReset` sent after the list was dropped is acknowledged ([`Words::seal`]),
/// a pipeline's word once its final state is visible (at the drop, or later: the executor stores
/// the terminal state when it destroys a pipeline whose build had not finished).
pub struct Words {
    inner: Mutex<WordsInner>,
}

type At = (usize, usize);

struct WordsInner {
    chunks: Vec<Box<[AtomicU64]>>,
    free: Vec<At>,
    /// Dropped list words not sealed yet.
    quarantine: Vec<At>,
    /// (ack slot, epoch, words): free once the executor acknowledged `epoch` in that slot.
    sealed: Vec<(u32, u64, Vec<At>)>,
    /// Dropped pipeline words without a final state yet, (word, pipeline): free once the
    /// executor stored one (it stores the terminal state at the pipeline's Destroy).
    pso_wait: Vec<(At, u32)>,
}

impl Words {
    pub fn new() -> Arc<Words> {
        Arc::new(Words {
            inner: Mutex::new(WordsInner {
                chunks: Vec::new(),
                free: Vec::new(),
                quarantine: Vec::new(),
                sealed: Vec::new(),
                pso_wait: Vec::new(),
            }),
        })
    }

    /// A list's word (or the device's) reset to 0 (None: the device's words are spent).
    pub fn take(self: &Arc<Self>, acks: &AckTable) -> Option<Arc<Word>> {
        self.take_for(acks, None)
    }

    /// Pipeline `id`'s state word.
    pub fn take_pso(self: &Arc<Self>, acks: &AckTable, id: u32) -> Option<Arc<Word>> {
        self.take_for(acks, Some(id))
    }

    /// The `AllocReset` of epoch `epoch` acknowledged in ack slot `slot` goes out now (called
    /// under the recorder's lock, so every record naming a dropped list went out before it):
    /// the list words dropped so far are reused once it is acknowledged.
    pub fn seal(&self, slot: u32, epoch: u64) {
        let mut g = lock(&self.inner);
        if !g.quarantine.is_empty() {
            let q = std::mem::take(&mut g.quarantine);
            g.sealed.push((slot, epoch, q));
        }
    }

    fn take_for(self: &Arc<Self>, acks: &AckTable, pso: Option<u32>) -> Option<Arc<Word>> {
        let mut g = lock(&self.inner);
        let g = &mut *g;
        if g.free.is_empty() {
            let mut i = 0;
            while i < g.sealed.len() {
                if acks.acked(g.sealed[i].0) >= g.sealed[i].1 {
                    let (_, _, ws) = g.sealed.swap_remove(i);
                    g.free.extend(ws);
                } else {
                    i += 1;
                }
            }
            let chunks = &g.chunks;
            let free = &mut g.free;
            g.pso_wait.retain(|&((c, i), id)| {
                let done = verdict::pso_state(chunks[c][i].load(Acquire), id) != 0;
                if done {
                    free.push((c, i));
                }
                !done
            });
        }
        if g.free.is_empty() {
            if g.chunks.len() >= WORD_CHUNKS {
                return None;
            }
            let c = g.chunks.len();
            g.chunks
                .push((0..WORD_CHUNK).map(|_| AtomicU64::new(0)).collect());
            g.free.extend((0..WORD_CHUNK).rev().map(|i| (c, i)));
        }
        let (c, i) = g.free.pop()?;
        let w = &g.chunks[c][i];
        w.store(0, Release);
        Some(Arc::new(Word {
            words: self.clone(),
            at: (c, i),
            addr: w.as_ptr() as usize,
            pso,
        }))
    }
}

/// One word of a device's [`Words`], given back when dropped (see [`Words`] for when it is
/// reused).
pub struct Word {
    words: Arc<Words>,
    at: At,
    addr: usize,
    /// The pipeline whose state word this is (None: a list's or the device's).
    pso: Option<u32>,
}

impl Word {
    /// The address the executor stores to (`Ext::ListClosed::word`, `Ext::Pso12::word`).
    pub fn addr(&self) -> u64 {
        self.addr as u64
    }

    pub fn load(&self) -> u64 {
        // SAFETY: `addr` is an AtomicU64 in a chunk of `words`, which `self` keeps alive and
        // which never moves or shrinks.
        unsafe { (*(self.addr as *const AtomicU64)).load(Acquire) }
    }

    /// Tests and the in-process oracle: what the executor does.
    pub fn store(&self, v: u64) {
        // SAFETY: as for `load`.
        unsafe { (*(self.addr as *const AtomicU64)).store(v, Release) }
    }
}

impl Drop for Word {
    fn drop(&mut self) {
        let mut g = lock(&self.words.inner);
        match self.pso {
            None => g.quarantine.push(self.at),
            // the state is stored once: final means no later store
            Some(id) if verdict::pso_state(self.load(), id) != 0 => g.free.push(self.at),
            Some(id) => g.pso_wait.push((self.at, id)),
        }
    }
}

/// `VMMATE_D3D12_MTL4_CHECK`: a list object goes native only after a check (on unless `0`;
/// off: lists are trusted at once, failures still hold them).
fn check_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VMMATE_D3D12_MTL4_CHECK").is_ok_and(|v| v == "0"))
}

/// One device's native-list state: the H4 latch and log-once, the page pool, the ack slots,
/// the executor's words.
pub struct Native12 {
    pub dev: Device12,
    pool: Mutex<Pool>,
    acks: AckTable,
    pub words: Arc<Words>,
    /// The device word (`Ext::ListClosed::device`): the executor stores
    /// `verdict::DEVICE_OFF` there once it runs no more native lists (None: words spent).
    off: Option<Arc<Word>>,
    /// Whether list shapes start trusted (no check before their first native close).
    trust_new: bool,
}

impl Native12 {
    pub fn new() -> Native12 {
        Native12::with_budget(DEVICE_PAGES, DEVICE_ACKS)
    }

    /// A device with `pages` arena pages and `acks` ack slots.
    pub fn with_budget(pages: usize, acks: u32) -> Native12 {
        let acks = AckTable::new(acks);
        let words = Words::new();
        Native12 {
            dev: Device12::new(),
            pool: Mutex::new(Pool::new(pages)),
            off: words.take(&acks),
            acks,
            words,
            trust_new: !check_on(),
        }
    }

    /// The device word's address (0: none).
    pub fn off_word(&self) -> u64 {
        self.off.as_ref().map_or(0, |w| w.addr())
    }

    /// Native lists are off on this device, the executor's word (read now) included.
    pub fn off(&self) -> Option<Cause> {
        if self
            .off
            .as_ref()
            .is_some_and(|w| w.load() == verdict::DEVICE_OFF)
        {
            self.dev.executor_off();
        }
        self.dev.off()
    }

    /// Pipeline `id`'s state word (None: the device's words are spent).
    pub fn pso_word(&self, id: u32) -> Option<Arc<Word>> {
        self.words.take_pso(&self.acks, id)
    }

    /// Tests: whether list objects start trusted.
    pub fn trust_new(mut self, on: bool) -> Native12 {
        self.trust_new = on;
        self
    }

    /// Arena pages that exist.
    pub fn pages(&self) -> usize {
        lock(&self.pool).live()
    }
}

/// Teardown: records still in the executor's ring when the device goes can
/// store into its words (ListClosed and Execute12 verdicts, pipeline states, the device word's
/// DEVICE_OFF) and ack slots, and read the arena pages of released allocators in place; nothing
/// fences the executor at the drop. The words, the ack slots and the unacknowledged orphan pages
/// are leaked instead of freed, so a late store or read always lands in live memory nobody
/// else uses. Per device created: at most WORD_CHUNKS × 8 KiB (2 MiB) of words, 32 KiB of ack
/// slots and the orphans still waiting (64 KiB each; normally a few, at most DEVICE_PAGES).
impl Drop for Native12 {
    fn drop(&mut self) {
        std::mem::forget(self.words.clone());
        lock(&self.pool).leak(&self.acks);
        self.acks.leak();
    }
}

impl Default for Native12 {
    fn default() -> Self {
        Native12::new()
    }
}

/// A command allocator's arena (ID3D12CommandAllocator), None once released.
pub struct Alloc12 {
    pub id: u32,
    arena: Mutex<Option<AllocArena>>,
    /// The arena's epoch (0 once released), written under its lock and read without it.
    epoch: AtomicU64,
}

impl Alloc12 {
    pub fn new(id: u32) -> Alloc12 {
        Alloc12 {
            id,
            arena: Mutex::new(Some(AllocArena::new())),
            epoch: AtomicU64::new(1),
        }
    }

    /// The current epoch (0 once released).
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Acquire)
    }

    /// ID3D12CommandAllocator::Reset: a new epoch. Lists closed before it are stale, and the
    /// pages of a sent epoch come back only once the executor's ack word passes the epoch that
    /// the `AllocReset` sent here names.
    pub fn reset(&self, dev: &Native12, rec: &impl Rec) {
        let (r, slot) = {
            let mut g = lock(&self.arena);
            let r = g.as_mut().and_then(|a| a.reset(&dev.acks));
            self.epoch
                .store(g.as_ref().map_or(0, AllocArena::epoch), Release);
            (r, g.as_ref().and_then(AllocArena::slot))
        };
        self.send_reset(r, slot, dev, rec);
    }

    /// The allocator is released: its pages go back to the device's pool (unacknowledged ones
    /// once acknowledged).
    pub fn release(&self, dev: &Native12, rec: &impl Rec) {
        let a = {
            let mut g = lock(&self.arena);
            self.epoch.store(0, Release);
            g.take()
        };
        let slot = a.as_ref().and_then(AllocArena::slot);
        let r = a.and_then(|a| a.release(&dev.pool, &dev.acks));
        self.send_reset(r, slot, dev, rec);
    }

    /// Sends the `AllocReset`; the list words dropped before it are reused once it is
    /// acknowledged (sealed under the recorder's lock, after every record naming them).
    fn send_reset(&self, r: Option<(u64, u64)>, slot: Option<u32>, dev: &Native12, rec: &impl Rec) {
        if let Some((epoch, ack)) = r {
            rec.with(|x| {
                if x.alloc_reset(self.id, epoch, ack)
                    && let Some(slot) = slot
                {
                    dev.words.seal(slot, epoch);
                }
            });
        }
    }
}

/// Generations a list is held on the replay after its first refusal; doubled per refusal.
pub const HOLD_MIN: u32 = 16;
pub const HOLD_MAX: u32 = 1024;

/// How a list object's next close goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Native,
    /// Sent as a check: it replays until the check passed, then goes native at an Execute.
    Check,
    /// Replays without a check (held after a refusal).
    Held,
}

/// Shapes a list object remembers per kind of verdict, and closes it remembers.
const SHAPES: usize = 8;

/// What the producer knows of the executor's verdicts on a list object's closes, by their
/// shape (`cmd12::Cmd12::shape`: the records without their immediates). A verdict depends
/// on the shape and on executor state the records name, so a list re-recorded with the same
/// objects keeps its verdict and one whose structure changed is checked again.
#[derive(Default)]
struct Trust {
    /// Shapes whose check passed, newest last.
    ok: Vec<u64>,
    /// Shapes the executor refused: (shape, held on the replay before this generation (wrapping
    /// order), hold length).
    bad: Vec<(u64, u32, u32)>,
    /// The shapes of the latest closes: (generation, shape), newest last.
    sent: Vec<(u32, u64)>,
    /// The last verdict word acted on.
    seen: u64,
}

fn remember<T>(v: &mut Vec<T>, t: T) {
    if v.len() == SHAPES {
        v.remove(0);
    }
    v.push(t);
}

impl Trust {
    /// Takes the latest verdict in `word` (once each) and decides the close of `shape` at
    /// `generation`.
    fn mode(&mut self, list: u32, word: u64, generation: u32, shape: u64, trust_new: bool) -> Mode {
        if word != self.seen {
            self.seen = word;
            self.take(list, word, generation);
        }
        let held = self.bad.iter().find(|b| b.0 == shape);
        let mode = if self.ok.contains(&shape) {
            Mode::Native
        } else if held.is_some_and(|b| (generation.wrapping_sub(b.1) as i32) < 0) {
            Mode::Held
        } else if trust_new {
            Mode::Native
        } else {
            Mode::Check
        };
        if mode != Mode::Held {
            self.sent.retain(|s| s.0 != generation);
            remember(&mut self.sent, (generation, shape));
        }
        mode
    }

    /// The verdict `word` holds, applied to the shape of the close it names.
    fn take(&mut self, list: u32, word: u64, now: u32) {
        let Some((g, code)) = verdict::list_latest(word, list) else {
            return;
        };
        let Some(&(_, shape)) = self.sent.iter().rev().find(|s| s.0 & 0xff_ffff == g) else {
            return;
        };
        match code {
            verdict::CHECK_OK => {
                self.bad.retain(|b| b.0 != shape);
                if !self.ok.contains(&shape) {
                    remember(&mut self.ok, shape);
                }
            }
            verdict::CHECK_FAIL | verdict::FAILED => {
                self.ok.retain(|&s| s != shape);
                let hold = self
                    .bad
                    .iter()
                    .position(|b| b.0 == shape)
                    .map_or(0, |i| self.bad.remove(i).2);
                let hold = (hold * 2).clamp(HOLD_MIN, HOLD_MAX);
                remember(&mut self.bad, (shape, now.wrapping_add(hold), hold));
            }
            _ => {}
        }
    }
}

/// A command list on the executor: its id, the generation of its last Reset, its verdict word
/// and what its verdicts said.
pub struct List12 {
    pub id: u32,
    generation: Arc<AtomicU32>,
    word: std::sync::OnceLock<Option<Arc<Word>>>,
    trust: Mutex<Trust>,
}

impl List12 {
    pub fn new(id: u32) -> List12 {
        List12 {
            id,
            generation: Arc::new(AtomicU32::new(0)),
            word: std::sync::OnceLock::new(),
            trust: Mutex::new(Trust::default()),
        }
    }

    pub fn generation(&self) -> u32 {
        self.generation.load(Acquire)
    }

    /// ID3D12GraphicsCommandList::Reset: what earlier Closes sent is stale from here on.
    pub fn reset(&self) -> u32 {
        self.generation.fetch_add(1, AcqRel).wrapping_add(1)
    }
}

/// The pipelines a list binds: (executor id, state word), each once.
pub type Psos12 = Vec<(u32, Arc<Word>)>;

/// A list closed natively, while its list's generation and its allocator's epoch last.
#[derive(Clone)]
pub struct Closed12 {
    pub list: ListRef,
    pub records: u32,
    alloc: Arc<Alloc12>,
    epoch: u64,
    generation: Arc<AtomicU32>,
    word: Arc<Word>,
    psos: Arc<Psos12>,
    /// Sent as a check: native at an Execute only once the check passed.
    check: bool,
    /// A `BeginPass` has SUSPENDING: the next list of an Execute resumes its pass.
    suspends: bool,
    /// A `BeginPass` has RESUMING: it resumes the previous list's pass.
    resumes: bool,
    /// Its timestamp queries: a chain's must fit one executor job ([`cmd12::STAMPS_PER_JOB`]).
    stamps: u32,
}

impl Closed12 {
    /// What an Execute names; None once the list was Reset or its allocator reset or released
    /// after the Close (a later `ListClosed` or `AllocReset` may be in the ring already, so the
    /// list replays its own commands), or the executor lost this close, or a pipeline it binds
    /// is not ready ([`Closed12::why_not`]). Lock-free.
    pub fn live(&self) -> Option<ListRef> {
        self.why_not().is_none().then_some(self.list)
    }

    /// Why an Execute now replays this close (None: it goes native). A Reset since the close
    /// is `Cause::Invalid` (not counted as a fallback by [`execute`]); a check close is
    /// `Cause::Check` until its check passed.
    pub fn why_not(&self) -> Option<Cause> {
        if self.alloc.epoch() != self.epoch || self.generation.load(Acquire) != self.list.generation
        {
            return Some(Cause::Invalid);
        }
        match verdict::list_code(self.word.load(), self.list.list, self.list.generation) {
            Some(verdict::FAILED | verdict::CHECK_FAIL) => return Some(Cause::Executor),
            Some(verdict::CHECK_OK) => {}
            _ if self.check => return Some(Cause::Check),
            _ => {}
        }
        self.psos
            .iter()
            .any(|(id, w)| verdict::pso_state(w.load(), *id) != verdict::PSO_READY)
            .then_some(Cause::PsoBuilding)
    }
}

/// Cmd12 records from which a Close wakes an executor that encodes ahead (shorter lists wait
/// for their `Execute12`: a wake costs more than encoding them there).
pub const EARLY_MIN_CMDS: u32 = 64;

/// Close: `write` puts the list's Cmd12 records into its allocator's arena (and names the
/// pipelines they bind) and one `ListClosed` goes out; a native list of [`EARLY_MIN_CMDS`]
/// records or more then wakes an executor that encodes ahead ([`Recorder::wake12`]).
/// Ok(None): the list has no records (it replays, which does nothing). Err: the list replays,
/// for that cause: `Cause::Executor` when the executor refused a close of this shape and the
/// list is held on the replay (nothing sent). A close of a shape not checked yet goes out as a
/// check ([`Closed12::why_not`]: it replays until the check passed).
pub fn close(
    dev: &Native12,
    alloc: &Arc<Alloc12>,
    list: &List12,
    rec: &impl Rec,
    write: impl FnOnce(&mut ListWriter<'_>) -> Result<Psos12, Cause>,
) -> Result<Option<Closed12>, Cause> {
    if let Some(c) = dev.off() {
        return Err(c);
    }
    let word = list
        .word
        .get_or_init(|| dev.words.take(&dev.acks))
        .clone()
        .ok_or(Cause::Arena)?;
    let mut g = lock(&alloc.arena);
    let a = g.as_mut().ok_or(Cause::Invalid)?;
    let epoch = a.epoch();
    let mut w = a.writer(&dev.pool, &dev.acks);
    let psos = match write(&mut w) {
        Ok(p) => p,
        Err(c) => {
            w.rollback();
            return Err(c);
        }
    };
    if w.records() == 0 {
        w.rollback();
        return Ok(None);
    }
    let generation = list.generation();
    let mode = lock(&list.trust).mode(list.id, word.load(), generation, w.shape(), dev.trust_new);
    if mode == Mode::Held {
        // nothing goes out: the arena takes the records back
        w.rollback();
        return Err(Cause::Executor);
    }
    if w.ack_slot().is_none() {
        w.rollback();
        return Err(Cause::Arena);
    }
    let check = mode == Mode::Check;
    let sent = rec.with(|r| {
        let sent = r.list_closed(
            list.id,
            generation,
            alloc.id,
            w.records(),
            if check { list_flags::CHECK } else { 0 },
            word.addr(),
            dev.off_word(),
            w.ranges(),
        );
        if sent && !check && w.records() >= EARLY_MIN_CMDS {
            r.wake12();
        }
        sent
    });
    if sent != Some(true) {
        w.rollback();
        return Err(Cause::Arena);
    }
    let closed = w.finish();
    a.note_sent(&dev.acks);
    Ok(Some(Closed12 {
        list: ListRef {
            list: list.id,
            generation,
        },
        records: closed.records,
        alloc: alloc.clone(),
        epoch,
        generation: list.generation.clone(),
        word,
        psos: Arc::new(psos),
        check,
        suspends: closed.passes & PASS_SUSPENDING != 0,
        resumes: closed.passes & PASS_RESUMING != 0,
        stamps: closed.stamps,
    }))
}

/// ExecuteCommandLists on a queue of D3D12_COMMAND_LIST_TYPE `queue` (`lists`: each list's
/// native close, None to replay it), in submission order, by chains: a list joins the previous
/// list's chain when that one suspends a pass or it resumes one, so a pass suspended in one list
/// and resumed in the next is never split between an `Execute12` and the replay.
/// Each run of chains whose lists are all live ([`Closed12::live`], checked under the
/// recorder's lock just before their `Execute12`, so a Reset and Close since the
/// ExecuteCommandLists, already in the ring, makes that list replay) goes out as one
/// `Execute12`; every other chain replays whole (`replay(range)`) in its place. A run the
/// recorder refuses replays too. Lists that replay for a pipeline still building, a check
/// not passed yet or a close the executor lost are counted
/// (`d12n_would_fallback{pso-building|check|executor-refused}`). Everything replays once
/// native lists are off on `dev` (the executor's device word included), and on a queue whose
/// async lane byte `lane` is lane 1 when the executor does not order an Execute12 there
/// ([`Caps::lane_native`], M7; keyed on the lane, not the queue's type).
pub fn execute(
    rec: &impl Rec,
    dev: &Native12,
    queue: u32,
    lane: u8,
    caps: Caps,
    lists: &[Option<&Closed12>],
    mut replay: impl FnMut(Range<usize>),
) {
    if !caps.lane_native(lane) || dev.off().is_some() {
        if !lists.is_empty() {
            replay(0..lists.len());
        }
        return;
    }
    let linked =
        |i: usize| lists[i - 1].is_some_and(|c| c.suspends) || lists[i].is_some_and(|c| c.resumes);
    let mut chains: Vec<Range<usize>> = Vec::new();
    for i in 0..lists.len() {
        match chains.last_mut() {
            Some(r) if linked(i) => r.end = i + 1,
            _ => chains.push(i..i + 1),
        }
    }
    // a chain goes into one executor job: one whose timestamps pass its counter heap replays
    let live = |r: &Range<usize>| -> Option<Vec<ListRef>> {
        let stamps = lists[r.clone()]
            .iter()
            .fold(0u32, |n, c| n.saturating_add(c.map_or(0, |c| c.stamps)));
        if stamps > cmd12::STAMPS_PER_JOB {
            return None;
        }
        lists[r.clone()]
            .iter()
            .map(|c| c.and_then(Closed12::live))
            .collect()
    };
    let mut c = 0;
    while c < chains.len() {
        let (k, sent) = rec
            .with(|x| {
                let mut refs = Vec::new();
                let mut k = 0;
                for r in &chains[c..] {
                    let Some(m) = live(r) else { break };
                    refs.extend(m);
                    k += 1;
                }
                (k, !refs.is_empty() && x.execute12(queue, &refs))
            })
            .unwrap_or((0, false));
        if sent {
            c += k;
            continue;
        }
        let k = if k > 0 {
            k
        } else {
            let mut d = c;
            while d < chains.len() && live(&chains[d]).is_none() {
                for l in &lists[chains[d].clone()] {
                    if let Some(e @ (Cause::PsoBuilding | Cause::Check | Cause::Executor)) =
                        l.and_then(Closed12::why_not)
                    {
                        crate::d12native::COUNTS.add(Err(e));
                    }
                }
                d += 1;
            }
            (d - c).max(1)
        };
        replay(chains[c].start..chains[c + k - 1].end);
        c += k;
    }
}

/// The Cmd12 record of a SetPredication: the predicate's buffer (executor id) and byte offset,
/// and its D3D12_PREDICATION_OP; None turns predication off (buffer 0, offset 0, op 0, whatever
/// op the app passed).
pub fn predicate12(at: Option<(u32, u64)>, op: i32) -> Cmd12<'static> {
    match at {
        Some((buffer, offset)) => Cmd12::Predicate {
            buffer,
            offset,
            op: op as u32,
        },
        None => Cmd12::Predicate {
            buffer: 0,
            offset: 0,
            op: 0,
        },
    }
}

/// A root signature's pack as `Ext::RootSig12` records: parameters, table ranges, static
/// samplers. None: a static sampler with D3D12_SAMPLER_FLAGS (root signature 1.2: non-normalised
/// coordinates, UINT border colours), which the wire does not carry; its lists replay.
pub fn root_sig_records(
    p: &RootPack,
) -> Option<(Vec<RootParam12>, Vec<RootRange12>, Vec<StaticSampler12>)> {
    if p.samplers.iter().any(|s| s.flags != 0) {
        return None;
    }
    let params = p
        .params
        .iter()
        .map(|q| {
            let (kind, reg, space, first, num) = match q.kind {
                PackedKind::Constants { reg, space, num } => (0, reg, space, 0, num),
                PackedKind::View { kind, reg, space } => {
                    let k = match kind {
                        ViewKind::Cbv => 1,
                        ViewKind::Srv => 2,
                        ViewKind::Uav => 3,
                    };
                    (k, reg, space, 0, 0)
                }
                PackedKind::Table { first, count } => (4, 0, 0, first, count),
            };
            RootParam12 {
                kind,
                visibility: q.visibility,
                offset: q.offset,
                reg,
                space,
                first,
                num,
            }
        })
        .collect();
    let ranges = p
        .ranges
        .iter()
        .map(|g| RootRange12 {
            class: match g.kind {
                RangeKind::Srv => 0,
                RangeKind::Uav => 1,
                RangeKind::Cbv => 2,
                RangeKind::Sampler => 3,
            },
            base: g.base,
            count: g.count,
            space: g.space,
            table_offset: g.table_offset,
            flags: g.flags,
        })
        .collect();
    let samplers = p
        .samplers
        .iter()
        .map(|s| StaticSampler12 {
            filter: s.filter,
            address_u: s.address[0],
            address_v: s.address[1],
            address_w: s.address[2],
            mip_lod_bias: f32::from_bits(s.mip_lod_bias),
            max_anisotropy: s.max_anisotropy,
            comparison: s.comparison,
            border_color: s.border,
            min_lod: f32::from_bits(s.min_lod),
            max_lod: f32::from_bits(s.max_lod),
            reg: s.reg,
            space: s.space,
            visibility: s.visibility,
        })
        .collect();
    Some((params, ranges, samplers))
}

#[cfg(test)]
mod tests;
