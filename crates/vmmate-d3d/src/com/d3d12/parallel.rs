//! Parallel list replay (DP1, `VMMATE_D3D12_PARALLEL=1`, docs/designs/d3d12-parallel.md):
//! the lists of one ExecuteCommandLists replay on worker threads, each through a D3D11 context
//! of its own over a chunk recorder (`recorder::chunk`), and the queue thread splices the
//! chunks into the device's stream in submission order. Lists that need the queue thread
//! (queries, predication, stream output, upscales, ExecuteIndirect reading GPU-written
//! arguments, copies touching readback or CPU-visible custom memory) and lists whose chunk
//! spoiled replay on the immediate context as before. `VMMATE_D3D12_PARALLEL=2` also logs, once
//! a second, where the lists went and why (section 10 of the design).

use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;

use crate::parscan::{Mem, Op, WHY_NAMES, Why};
use crate::pool::{Pool, RunStats, Taken};
use crate::recorder::Recorder;
use crate::recorder::chunk::{Cfg, ChunkMaps, ChunkOut};

use super::list::{Cmd, Cmds, Kept, Loc, Replay, gpu_read_indirect};
use super::*;

/// A list replayed on a worker: its chunk, the object references its context held and the
/// replay's own (both given back after the splice, so a release cannot destroy an object
/// before the chunk that uses it is in the stream).
struct Out {
    chunk: ChunkOut,
    held: Vec<usize>,
    kept: Kept,
}

// SAFETY: `held` are raw COM pointers and `kept` references of our own free-threaded objects,
// released once, by whichever thread takes the result.
unsafe impl Send for Out {}

/// `VMMATE_D3D12_PARALLEL`: on by default (FL1, 2026-11-10), `0` off (the kill switch), `2` on
/// with a summary line once a second.
fn mode() -> u8 {
    #[cfg(test)]
    if TEST_FORCE.load(Ordering::Relaxed) {
        return 2;
    }
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| mode_of(std::env::var("VMMATE_D3D12_PARALLEL").ok().as_deref()))
}

fn mode_of(v: Option<&str>) -> u8 {
    match v {
        Some("0") => 0,
        Some("2") => 2,
        _ => 1,
    }
}

/// Tests: the switch on (mode 2) and in-place buffers not required (the in-process drain has
/// no `BufferMemory`).
#[cfg(test)]
pub(super) static TEST_FORCE: AtomicBool = AtomicBool::new(false);

/// Tests: lists replayed on workers so far.
#[cfg(test)]
pub(super) static TEST_ON_WORKERS: AtomicU64 = AtomicU64::new(0);

/// A worker's state: the mappings its last chunk recorder left, for the next one.
type Worker = Option<ChunkMaps>;

/// The process's pool (every device shares it; one Execute uses it at a time). Half the CPUs,
/// 1 to 4 workers, at THREAD_PRIORITY_HIGHEST (pecores: USER_INITIATED, the P cores).
fn pool() -> Option<&'static Pool<Worker, Out>> {
    static POOL: OnceLock<Option<Pool<Worker, Out>>> = OnceLock::new();
    POOL.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
        let make: Arc<dyn Fn() -> Option<Worker> + Send + Sync> = Arc::new(|| {
            use windows::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
            };
            // SAFETY: the calling thread's pseudo handle.
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
            Some(None)
        });
        let p = Pool::new((cpus / 2).clamp(1, 4), crate::com::spawn_pinned, make);
        (p.workers() > 0).then_some(p)
    })
    .as_ref()
}

/// The pool is in use by an Execute (of any device).
static BUSY: AtomicBool = AtomicBool::new(false);

/// Where a resource's bytes live, for the pre-scan (an upload heap's CPU memory, other CPU
/// memory, or GPU memory).
pub(super) fn mem(r: &ResInner) -> Mem {
    match &r.cpu {
        None => Mem::Gpu,
        Some(_) if r.heap.Type == D3D12_HEAP_TYPE_UPLOAD => Mem::Upload,
        Some(_) => Mem::Cpu,
    }
}

/// A recorded command as the pre-scan (`crate::parscan`) sees it.
fn classify(c: &Cmd) -> Op<'_, Cmd> {
    let loc = |l: &Loc| match l {
        Loc::Sub(r, _) | Loc::Placed(r, _) => mem(r),
    };
    match c {
        Cmd::Timestamp(..)
        | Cmd::OcclusionBegin(..)
        | Cmd::OcclusionEnd(..)
        | Cmd::ResolveOcclusion { .. }
        | Cmd::ResolveTimestamps { .. } => Op::Serial(Why::Query),
        Cmd::SoSet(..) | Cmd::SoQuery(..) | Cmd::SoResolve { .. } => Op::Serial(Why::StreamOutput),
        Cmd::Predicate(..) => Op::Serial(Why::Predication),
        Cmd::Upscale(..) => Op::Serial(Why::Upscale),
        Cmd::Indirect {
            sig, args, count, ..
        } => Op::Indirect {
            gpu_read: gpu_read_indirect(sig, count.is_some()),
            args: mem(args),
            count: count.as_ref().map(|(c, _)| mem(c)),
        },
        Cmd::Bundle(b) => Op::Bundle(b),
        Cmd::CopyBuffer { dst, src, .. } | Cmd::CopyResource(dst, src) => Op::Copy {
            dst: mem(dst),
            src: mem(src),
        },
        Cmd::Resolve(dst, _, src, ..) => Op::Resolve {
            dst: mem(dst),
            src: mem(src),
        },
        Cmd::CopyTexture { dst, src, .. } => Op::Copy {
            dst: loc(dst),
            src: loc(src),
        },
        _ => Op::Other,
    }
}

/// Whether list `cmds` may replay on a worker (Err: why not).
fn eligible(cmds: &Cmds) -> std::result::Result<(), Why> {
    crate::parscan::eligible(&cmds.0, classify)
}

/// Replays one list on this worker into a chunk over the worker's mappings; None: it spoiled
/// (the queue thread replays it).
///
/// Only the context's slot holds are deferred past the splice (`Recorder::chunk_defer`); the
/// views its render-target, clear and predicate calls release at once are safe only because the
/// list's commands (`Cmd::Targets`, `ClearRtv`, `ClearDsv`) own them for the whole Execute.
fn replay_chunk(core: &Core, cfg: &Cfg, cmds: &Cmds, w: &mut Worker) -> Option<Out> {
    let device: ID3D11Device = core.d11.cast().ok()?;
    let gpu: Gpu = Arc::new(Mutex::new(Recorder::new_chunk(cfg, w.take())?));
    let ctx = crate::com::replay_context(device, gpu.clone());
    let kept = {
        let mut r = Replay::with_target(core, &ctx, &gpu);
        r.begin_list();
        r.run(&cmds.0);
        r.into_kept()
    };
    let (out, mut held) = rec(&gpu, |g| {
        let mut held = std::mem::take(&mut g.holds).ptrs;
        held.extend(g.take_deferred());
        (g.finish_chunk(), held)
    })?;
    drop(ctx);
    // the context is gone, so the chunk recorder is ours alone: its mappings serve the next list
    if let Ok(m) = Arc::try_unwrap(gpu) {
        *w = m.into_inner().ok().and_then(Recorder::into_chunk_maps);
    }
    held.retain(|&p| p != 0);
    match out {
        Ok(chunk) => Some(Out { chunk, held, kept }),
        Err(why) => {
            crate::com::release_held(held);
            drop(kept);
            once12(&format!(
                "parallel replay: a list replays on the queue thread ({why})"
            ));
            None
        }
    }
}

/// `VMMATE_D3D12_PARALLEL=2` counters since the last summary line (indexes below).
static C: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
const EXECS: usize = 0;
const EXECS_PARALLEL: usize = 1;
/// Lists on workers; eligible lists the queue thread took (no worker had started them);
/// chunks that spoiled.
const ON_WORKERS: usize = 2;
const DIRECT: usize = 3;
const SPOILED: usize = 4;
const WAITS: usize = 5;
const WAIT_NS: usize = 6;
const SPLICE_NS: usize = 7;
const CHUNK_BYTES: usize = 8;
/// Bytes the splices staged into the upload heap (uploads copied twice: chunk, then heap).
const STAGED_BYTES: usize = 9;
const FRAMES: usize = 10;
/// Eligible lists kept serial with their Execute: the only eligible one, the pool busy (another
/// device's Execute), no in-place upload buffers, no pool (no worker thread started, or the
/// device recorder unavailable).
const ALONE: usize = 11;
const BUSY_LISTS: usize = 12;
const NO_IN_PLACE: usize = 13;
const NO_POOL: usize = 14;
/// Lists kept serial by a command, by [`Why`].
const WHY0: usize = 15;
const N: usize = WHY0 + WHY_NAMES.len();

/// When the last summary line went out (milliseconds on the summary's clock).
static LAST_MS: AtomicU64 = AtomicU64::new(0);

fn add(k: usize, v: u64) {
    if mode() == 2 && v != 0 {
        C[k].fetch_add(v, Ordering::Relaxed);
    }
}

/// A frame ended (the queue thread ran a Present): counted for the per-frame values.
pub(super) fn frame() {
    add(FRAMES, 1);
}

/// Counts lists kept on the queue thread: by their command's reason, the eligible ones in
/// `eligible_as`.
fn count_serial(why: &[std::result::Result<(), Why>], eligible_as: usize) {
    crate::bstats::add(crate::bstats::col::D12_SER, why.len() as u64);
    for w in why {
        add(w.map_or_else(|w| WHY0 + w as usize, |()| eligible_as), 1);
    }
}

/// Replays `recorded` through the pool into `r`'s stream; false (nothing replayed): the
/// switch is off, fewer than two lists may go parallel, the pool is busy or absent, or the
/// device's upload buffers are not read in place.
pub(super) fn replay(core: &Core, recorded: &[Arc<Cmds>], r: &mut Replay) -> bool {
    let m = mode();
    if m == 0 {
        return false;
    }
    // (mode 2 classifies even one-list Executes, for the summary's reasons)
    if m == 1 && recorded.len() < 2 {
        return false;
    }
    let went = run(core, recorded, r);
    if m == 2 {
        add(EXECS, 1);
        add(EXECS_PARALLEL, went.into());
        summary();
    }
    went
}

fn run(core: &Core, recorded: &[Arc<Cmds>], r: &mut Replay) -> bool {
    let why: Vec<std::result::Result<(), Why>> = recorded.iter().map(|c| eligible(c)).collect();
    if why.iter().filter(|w| w.is_ok()).count() < 2 {
        count_serial(&why, ALONE);
        return false;
    }
    let Some(pool) = pool() else {
        count_serial(&why, NO_POOL);
        return false;
    };
    if BUSY.swap(true, Ordering::Acquire) {
        count_serial(&why, BUSY_LISTS);
        return false;
    }
    let cfg = match Recorder::chunk_cfg(&core.gpu) {
        // without in-place buffers every chunk would upload again the upload ranges it reads
        Some(cfg) if (cfg.buffer_memory() || test_force()) && super::objects::in_place_on() => cfg,
        cfg => {
            BUSY.store(false, Ordering::Release);
            count_serial(&why, if cfg.is_some() { NO_IN_PLACE } else { NO_POOL });
            return false;
        }
    };
    let job = |w: &mut Worker, i: usize| {
        let t = crate::prof::start();
        let out = replay_chunk(core, &cfg, &recorded[i], w);
        if let Some(o) = &out {
            crate::prof::done(crate::prof::Ev::D12Par, t, o.chunk.bytes());
        }
        out
    };
    let (mut chunk_bytes, mut staged, mut splice_ns) = (0u64, 0u64, 0u64);
    let st: RunStats = pool.run(
        recorded.len(),
        |i| why[i].is_ok(),
        &job,
        |i, t| match t {
            Taken::Done(Out { chunk, held, kept }) => {
                let t = std::time::Instant::now();
                // as `begin_list` does for a list replayed here: the executor keeps D3D12
                // stream-output targets until they are set again
                r.so_unbind();
                staged += rec(&core.gpu, |g| g.splice(&chunk)).unwrap_or(0) as u64;
                crate::com::release_held(held);
                drop(kept);
                r.after_splice();
                let ns = t.elapsed().as_nanos() as u64;
                chunk_bytes += chunk.bytes() as u64;
                splice_ns += ns;
                crate::prof::add(crate::prof::Ev::D12Splice, 1, chunk.bytes() as u64, ns);
            }
            Taken::Direct | Taken::Spoiled => {
                r.begin_list();
                r.run(&recorded[i].0);
            }
        },
    );
    BUSY.store(false, Ordering::Release);
    {
        use crate::bstats::{add, col};
        add(col::D12_PAR, st.parallel.into());
        add(col::D12_SER, recorded.len() as u64 - u64::from(st.parallel));
        add(col::D12_SPLICE_BYTES, chunk_bytes);
        add(col::D12_SPWAIT_NS, st.wait_ns);
    }
    crate::prof::add(crate::prof::Ev::D12SpWait, st.waits.into(), 0, st.wait_ns);
    for w in why.iter().filter_map(|w| w.err()) {
        add(WHY0 + w as usize, 1);
    }
    add(ON_WORKERS, st.parallel.into());
    #[cfg(test)]
    TEST_ON_WORKERS.fetch_add(st.parallel.into(), Ordering::Relaxed);
    add(DIRECT, st.direct.into());
    add(SPOILED, st.spoiled.into());
    add(WAITS, st.waits.into());
    add(WAIT_NS, st.wait_ns);
    add(SPLICE_NS, splice_ns);
    add(CHUNK_BYTES, chunk_bytes);
    add(STAGED_BYTES, staged);
    true
}

fn test_force() -> bool {
    #[cfg(test)]
    return TEST_FORCE.load(Ordering::Relaxed);
    #[cfg(not(test))]
    false
}

/// The `VMMATE_D3D12_PARALLEL=2` line, at most once a second (and resets the counters).
fn summary() {
    static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    let now = ORIGIN
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64;
    let last = LAST_MS.load(Ordering::Relaxed);
    if now < last + 1000
        || LAST_MS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let v: Vec<u64> = C.iter().map(|c| c.swap(0, Ordering::Relaxed)).collect();
    log12(&summary_line((now - last) as f64 / 1000.0, &v));
}

/// The summary line for counters `v` (indexes above) over `secs` seconds.
fn summary_line(secs: f64, v: &[u64]) -> String {
    let frames = v[FRAMES].max(1) as f64;
    let reasons: Vec<String> = WHY_NAMES
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{n} {}", v[WHY0 + i]))
        .collect();
    format!(
        "parallel replay: {secs:.1} s, {} frames, {} Executes ({} parallel); lists: {} on workers, {} taken by the queue thread, {} spoiled; serial lists: {}, alone {}, pool busy {}, no in-place buffers {}, no pool {}; per frame: {:.1} lists on workers, {:.1} KiB of chunks, {:.1} KiB re-staged, {:.0} us splicing, {:.0} us waiting for workers ({} waits)",
        v[FRAMES],
        v[EXECS],
        v[EXECS_PARALLEL],
        v[ON_WORKERS],
        v[DIRECT],
        v[SPOILED],
        reasons.join(", "),
        v[ALONE],
        v[BUSY_LISTS],
        v[NO_IN_PLACE],
        v[NO_POOL],
        v[ON_WORKERS] as f64 / frames,
        v[CHUNK_BYTES] as f64 / 1024.0 / frames,
        v[STAGED_BYTES] as f64 / 1024.0 / frames,
        v[SPLICE_NS] as f64 / 1000.0 / frames,
        v[WAIT_NS] as f64 / 1000.0 / frames,
        v[WAITS],
    )
}

#[cfg(test)]
mod tests {
    use super::mode_of;

    /// FL1: parallel replay is on by default; `0` is the kill switch, `2` adds the summary line.
    #[test]
    fn parallel_replay_is_on_by_default() {
        assert_eq!(mode_of(None), 1);
        assert_eq!(mode_of(Some("1")), 1);
        assert_eq!(mode_of(Some("2")), 2);
        assert_eq!(mode_of(Some("0")), 0);
        assert_eq!(mode_of(Some("")), 1);
    }
}
