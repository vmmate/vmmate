//! The completeness stats line's unix-side writer (OBS1; the format is vmmate-gpucmd
//! `statline`, docs/designs/frame-metrics.md "Completeness stats line"): the executor's
//! sessions (in the app process or the GPU process) and the OpenGL layer register what they
//! count, and one writer thread per process prints a `vmmate-stats v1` line per source every
//! period (30 s; `VMMATE_STATS_LINE=0` off, `=<seconds>` another period).
//!
//! Nothing here runs on a draw, present or drain: sources count into relaxed atomics they own
//! (the executor publishes once per drain), and the writer reads them. The registry lock is
//! taken only by register/detach and the writer's snapshot; a source's line lock only by its
//! own lines. Lines go out with one `write(2)` each, never through Rust's stderr lock, so a
//! blocked log pipe stalls the writer thread alone and lines of different processes never
//! interleave.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use vmmate_gpucmd::statline::{self, Source, Why};

/// What one counting source reports.
pub trait Counts: Send + Sync {
    /// The counter keys, in line order.
    fn keys(&self) -> &'static [&'static str];
    /// Their totals now (relaxed loads), in `keys` order, and the error kinds (the same kinds
    /// in the same order every call; none for most sources).
    fn read(&self, totals: &mut Vec<u64>, kinds: &mut Vec<(&'static str, u64)>);
}

/// One registered source.
pub struct Entry {
    counts: Arc<dyn Counts>,
    /// The line's `id` key (an executor's handle; 0: the process's only source of its kind).
    id: u64,
    /// The line's state; held from reading the counts to the end of the write, so a source's
    /// lines reach the log in their `seq` order with totals that never go back.
    line: Mutex<Source>,
    /// Set by the `why=detach` line (under `line`): a tick from an older snapshot prints nothing.
    detached: AtomicBool,
}

struct Writer {
    period: Duration,
    entries: Mutex<Vec<Arc<Entry>>>,
}

/// The process's writer (None: switched off). Its thread starts with the first source.
fn writer() -> Option<&'static Writer> {
    static W: OnceLock<Option<Writer>> = OnceLock::new();
    W.get_or_init(|| {
        let v = vmmate_brand::var("VMMATE_STATS_LINE").ok();
        let s = statline::period_from(v.as_deref())?;
        Some(Writer {
            period: Duration::from_secs(s),
            entries: Mutex::new(Vec::new()),
        })
    })
    .as_ref()
}

/// Milliseconds since the first call in this process (the lines' clock).
fn now_ms() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// The app process a GPU process serves (0: this is no GPU process): its lines carry `app=`.
static APP_PID: AtomicU32 = AtomicU32::new(0);

/// Marks this process's lines as the GPU process of app process `pid` (`VMMATE_GPU_PROCESS=1`).
pub fn set_app_pid(pid: u32) {
    APP_PID.store(pid, Ordering::Relaxed);
}

/// Whether the stats line is on (`VMMATE_STATS_LINE` is not `0`).
pub fn enabled() -> bool {
    writer().is_some()
}

/// Registers a source and prints its `why=start` line; None when the line is switched off.
/// Called on attach paths only (never per frame).
pub fn register(src: &'static str, id: u64, counts: Arc<dyn Counts>) -> Option<Arc<Entry>> {
    let w = writer()?;
    let e = Arc::new(Entry {
        counts,
        id,
        line: Mutex::new(Source::new(src, now_ms())),
        detached: AtomicBool::new(false),
    });
    emit(&e, Why::Start);
    let first = match w.entries.lock() {
        Ok(mut v) => {
            v.push(e.clone());
            v.len() == 1
        }
        Err(_) => return Some(e),
    };
    if first {
        start_thread(w);
    }
    Some(e)
}

/// Unregisters `e` and prints its `why=detach` line (the source ended cleanly).
pub fn detach(e: &Arc<Entry>) {
    if let Some(w) = writer()
        && let Ok(mut v) = w.entries.lock()
    {
        v.retain(|x| !Arc::ptr_eq(x, e));
    }
    emit(e, Why::Detach);
}

/// Starts the writer thread once per process (it never stops: like the boundary counters'
/// sampler, it lives as long as the library).
fn start_thread(w: &'static Writer) {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let spawned = std::thread::Builder::new()
            .name("vmmate-stats".into())
            .spawn(move || run(w));
        if let Err(e) = spawned {
            eprintln!("vmmate-stats: no writer thread ({e}): only start and detach lines");
        }
    });
}

fn run(w: &'static Writer) {
    #[cfg(target_os = "macos")]
    // SAFETY: plain call on the current thread.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    let mut next = Instant::now() + w.period;
    loop {
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
            continue;
        }
        next += w.period;
        if next <= now {
            next = now + w.period;
        }
        let list = match w.entries.lock() {
            Ok(v) => v.clone(),
            Err(_) => return,
        };
        for e in &list {
            emit(e, Why::Tick);
        }
    }
}

/// Formats `e`'s line and writes it (writer thread, attach and detach only), holding its line
/// lock throughout: only this source's own lines take it, never a draw, drain or present.
fn emit(e: &Entry, why: Why) {
    let Ok(mut l) = e.line.lock() else { return };
    if e.detached.load(Ordering::Relaxed) {
        return;
    }
    if why == Why::Detach {
        e.detached.store(true, Ordering::Relaxed);
    }
    let mut out = String::with_capacity(512);
    let (mut totals, mut kinds) = (Vec::new(), Vec::new());
    e.counts.read(&mut totals, &mut kinds);
    let pid = u64::from(std::process::id());
    let app = u64::from(APP_PID.load(Ordering::Relaxed));
    let mut ids = vec![("pid", pid)];
    if app != 0 {
        ids.push(("app", app));
    }
    ids.push(("id", e.id));
    l.line(
        &mut out,
        &ids,
        why,
        now_ms(),
        e.counts.keys(),
        &totals,
        &kinds,
    );
    #[cfg(test)]
    eprint!("{out}");
    #[cfg(not(test))]
    write_lines(&out);
    drop(l);
}

/// Writes each of out's lines (at most statline::MAX_LINE bytes, so one atomic write(2)
/// each, never mixed with another process's lines) under Rust's stderr lock, which every
/// eprintln! of this library holds for its whole line (e.g. "detached after"), so neither
/// splits the other. This writer is a plain unix thread, which Wine's ExitProcess does not
/// kill, so it never leaves the lock held for an exit path.
#[cfg(not(test))]
fn write_lines(out: &str) {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    for l in out.split_inclusive('\n') {
        let _ = err.write_all(l.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    struct Two(AtomicU64, AtomicU64);

    impl Counts for Two {
        fn keys(&self) -> &'static [&'static str] {
            &["a", "b"]
        }
        fn read(&self, totals: &mut Vec<u64>, kinds: &mut Vec<(&'static str, u64)>) {
            totals.extend([
                self.0.load(Ordering::Relaxed),
                self.1.load(Ordering::Relaxed),
            ]);
            kinds.push(("Shader", self.1.load(Ordering::Relaxed)));
        }
    }

    /// A registered source is listed for the writer until it detaches; its lines number on.
    #[test]
    fn register_then_detach() {
        let c = Arc::new(Two(AtomicU64::new(0), AtomicU64::new(0)));
        let Some(e) = register("test", 77, c.clone()) else {
            return; // VMMATE_STATS_LINE=0 in this environment
        };
        let listed = |e: &Arc<Entry>| {
            writer()
                .and_then(|w| w.entries.lock().ok())
                .is_some_and(|v| v.iter().any(|x| Arc::ptr_eq(x, e)))
        };
        assert!(listed(&e));
        c.0.store(5, Ordering::Relaxed);
        emit(&e, Why::Tick);
        detach(&e);
        assert!(!listed(&e));
        assert_eq!(e.line.lock().unwrap().seq(), 3, "start, tick, detach");
        emit(&e, Why::Tick);
        assert_eq!(
            e.line.lock().unwrap().seq(),
            3,
            "a late tick after detach prints nothing"
        );
    }
}
