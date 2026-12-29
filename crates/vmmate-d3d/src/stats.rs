//! The Direct3D face's completeness counts on the stats line (OBS1; format: vmmate-gpucmd
//! `statline`, docs/designs/frame-metrics.md "Completeness stats line"): fence waits that
//! timed out, the D3D12 gaps (every skip, refusal and drop line, counted at each occurrence,
//! not only when logged), and the D3D9 shaders not translated. The executor's own line comes
//! from winemagic (another side of the process, or the GPU process); this one is the PE side's
//! `src=d3d` line, keyed by the Windows pid (`wpid`).
//!
//! The counters are relaxed atomics bumped only on those error paths (beside the log lines
//! they already take a lock for). A writer thread prints the line every period while an
//! executor is attached, from the first attach to the last detach; each detach prints a
//! `why=detach` line on the detaching thread. Its lock is taken only by attach, detach and
//! the writer.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use vmmate_gpucmd::statline::{self, Source, Why};

/// One completeness count (a relaxed add on an error path).
pub struct Counter(AtomicU64);

impl Counter {
    const fn new() -> Counter {
        Counter(AtomicU64::new(0))
    }

    #[inline]
    pub fn bump(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// The face's counts, on lines of their own.
#[repr(align(128))]
pub struct Counts {
    /// Fence waits that gave up (`fence … timed out`, `readback timed out`).
    pub fence_timeouts: Counter,
    /// Every D3D12 skip/drop/unsupported line's occurrence (`once12`), logged or not.
    pub d12_gaps: Counter,
    /// Every refused D3D12 call (`refused12`), logged or not.
    pub d12_refused: Counter,
    /// D3D12 draws and dispatches skipped for want of a (matching) pipeline state.
    pub d12_no_pso: Counter,
    /// D3D12 pipeline states the device refused.
    pub d12_pso_refused: Counter,
    /// D3D12 ExecuteIndirect calls that dropped or cut some of their work.
    pub d12_ei_dropped: Counter,
    /// D3D9 shader variants not translated (distinct variants, each logged once).
    pub d9_vs_untranslated: Counter,
    pub d9_ps_untranslated: Counter,
    /// D3D11 Releases past an object's references, ignored (`com::refs`: a view's or the
    /// context's hidden reference keeps it, or a shell kept after its last one).
    pub over_releases: Counter,
}

pub static COUNTS: Counts = Counts {
    fence_timeouts: Counter::new(),
    d12_gaps: Counter::new(),
    d12_refused: Counter::new(),
    d12_no_pso: Counter::new(),
    d12_pso_refused: Counter::new(),
    d12_ei_dropped: Counter::new(),
    d9_vs_untranslated: Counter::new(),
    d9_ps_untranslated: Counter::new(),
    over_releases: Counter::new(),
};

/// The line's keys, in [`Counts`] order.
pub const KEYS: &[&str] = &[
    "fence_timeouts",
    "d12_gaps",
    "d12_refused",
    "d12_no_pso",
    "d12_pso_refused",
    "d12_ei_dropped",
    "d9_vs_untranslated",
    "d9_ps_untranslated",
    "over_releases",
];

fn totals() -> [u64; 9] {
    let c = &COUNTS;
    [
        &c.fence_timeouts,
        &c.d12_gaps,
        &c.d12_refused,
        &c.d12_no_pso,
        &c.d12_pso_refused,
        &c.d12_ei_dropped,
        &c.d9_vs_untranslated,
        &c.d9_ps_untranslated,
        &c.over_releases,
    ]
    .map(Counter::get)
}

/// The period (None: `VMMATE_STATS_LINE=0`).
fn period() -> Option<Duration> {
    static P: OnceLock<Option<Duration>> = OnceLock::new();
    *P.get_or_init(|| {
        let v = vmmate_brand::var("VMMATE_STATS_LINE").ok();
        statline::period_from(v.as_deref()).map(Duration::from_secs)
    })
}

fn now_ms() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Attached executors and whether the writer thread runs.
struct Life {
    live: u32,
    running: bool,
}

/// The writer's lifetime: from the first attach to the last detach.
struct Writer {
    life: Mutex<Life>,
    wake: Condvar,
    /// `life.live`, for the tick to read under the line's lock without taking `life`.
    live_now: AtomicU32,
}

static WRITER: Writer = Writer::new();

/// The line's state (previous totals, line number).
fn source() -> &'static Mutex<Source> {
    static S: OnceLock<Mutex<Source>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Source::new("d3d", now_ms())))
}

/// The line as written now, into `out` (`s`: the line's state, locked by the caller).
fn format(s: &mut Source, why: Why, out: &mut String) {
    let wpid = u64::from(std::process::id());
    s.line(out, &[("wpid", wpid)], why, now_ms(), KEYS, &totals(), &[]);
}

/// The line as written now.
#[cfg(test)]
pub fn line(why: Why) -> String {
    let mut out = String::with_capacity(320);
    if let Ok(mut s) = source().lock() {
        format(&mut s, why, &mut out);
    }
    out
}

/// Formats and writes the line, holding its state's lock until the write ends (only these lines
/// take it), so lines reach the log in `seq` order. `gate` (a tick): the writer's executor
/// count, read under that lock, so no tick follows the last `why=detach`.
fn emit(why: Why, gate: Option<&AtomicU32>) {
    let Ok(mut s) = source().lock() else { return };
    if gate.is_some_and(|g| g.load(Ordering::Relaxed) == 0) {
        return;
    }
    let mut out = String::with_capacity(320);
    format(&mut s, why, &mut out);
    #[cfg(test)]
    eprint!("{out}");
    #[cfg(not(test))]
    sink(&out);
    drop(s);
}

/// Wine's `int __wine_dbg_write(const char *, unsigned)` (wine/debug.h): one write(2) to the
/// unix stderr of the run, where Wine's own log lines go.
type DbgWrite = unsafe extern "system" fn(*const u8, u32) -> i32;

/// ntdll's `RtlDllShutdownInProgress`: true while the process is exiting (its other threads,
/// this module's writer among them, are gone).
type Shutdown = unsafe extern "system" fn() -> u8;

/// The ntdll exports the line uses, resolved at the first attach.
#[derive(Clone, Copy)]
struct Sys {
    #[cfg_attr(
        all(test, not(windows)),
        allow(
            dead_code,
            reason = "the writer's route; host tests print through eprint!"
        )
    )]
    dbg_write: Option<DbgWrite>,
    shutdown: Option<Shutdown>,
}

static SYS: OnceLock<Sys> = OnceLock::new();

fn sys() -> Sys {
    *SYS.get_or_init(|| {
        #[cfg(windows)]
        {
            use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
            use windows::core::s;
            // SAFETY: NUL-terminated names; ntdll stays loaded; each export has the signature
            // its type names (wine/debug.h, winternl.h).
            unsafe {
                if let Ok(nt) = GetModuleHandleA(s!("ntdll.dll")) {
                    return Sys {
                        dbg_write: GetProcAddress(nt, s!("__wine_dbg_write"))
                            .map(|p| std::mem::transmute::<_, DbgWrite>(p)),
                        shutdown: GetProcAddress(nt, s!("RtlDllShutdownInProgress"))
                            .map(|p| std::mem::transmute::<_, Shutdown>(p)),
                    };
                }
            }
        }
        Sys {
            dbg_write: None,
            shutdown: None,
        }
    })
}

/// Whether the process is exiting (never resolves anything: false before the first attach).
fn shutting_down() -> bool {
    SYS.get()
        .and_then(|s| s.shutdown)
        // SAFETY: ntdll's RtlDllShutdownInProgress, no arguments.
        .is_some_and(|f| unsafe { f() } != 0)
}

/// Writes `out`'s lines (each at most statline::MAX_LINE bytes, so one atomic write each)
/// under Rust's stderr lock, which this crate's `eprintln!` lines hold for their whole line,
/// so neither splits the other. Inside Wine each goes to the unix stderr of the run through
/// `__wine_dbg_write`, whatever the app did to its Win32 standard handles (SetStdHandle,
/// `freopen` of stderr, CloseHandle and a reused handle value); elsewhere, to Rust's stderr.
/// Returns whether Wine's route took them.
#[cfg_attr(
    all(test, not(windows)),
    allow(
        dead_code,
        reason = "the writer's route; host tests print through eprint!"
    )
)]
fn sink(out: &str) -> bool {
    use std::io::Write;
    let route = sys().dbg_write;
    let mut err = std::io::stderr().lock();
    for l in out.split_inclusive('\n') {
        match route {
            // SAFETY: Wine's __wine_dbg_write reads len bytes at the pointer: l's bytes (a
            // line of at most MAX_LINE bytes, so the length fits).
            Some(f) => unsafe {
                f(l.as_ptr(), l.len() as u32);
            },
            None => {
                let _ = err.write_all(l.as_bytes());
            }
        }
    }
    route.is_some()
}

/// An executor attached (device creation): starts the writer with `spawn` (it runs the
/// closure on a new thread; false: no thread) unless it runs, printing the `why=start` line.
pub fn attached(spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> bool) {
    if let Some(p) = period() {
        sys();
        WRITER.attached(p, spawn);
    }
}

/// An executor detached (device release): prints the `why=detach` line (for d3d: one device's
/// executor went; ticks go on while another is attached, and the line after the last detach
/// is the process's final record); the writer stops after the last one. While the process
/// exits, nothing: ExitProcess has killed the writer, perhaps inside a lock of this module
/// or Rust's stderr lock, and a release from DLL_PROCESS_DETACH must never wait for it.
pub fn detached() {
    if period().is_some() && !shutting_down() {
        WRITER.detached();
    }
}

impl Writer {
    const fn new() -> Writer {
        Writer {
            life: Mutex::new(Life {
                live: 0,
                running: false,
            }),
            wake: Condvar::new(),
            live_now: AtomicU32::new(0),
        }
    }

    fn attached(&'static self, p: Duration, spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> bool) {
        let Ok(mut l) = self.life.lock() else { return };
        l.live += 1;
        self.live_now.store(l.live, Ordering::Relaxed);
        if l.running {
            return;
        }
        l.running = true;
        drop(l);
        emit(Why::Start, None);
        if !spawn(Box::new(move || self.run(p))) {
            if let Ok(mut l) = self.life.lock() {
                l.running = false;
            }
            eprintln!("vmmate-stats: no writer thread: only start and detach lines");
        }
    }

    fn detached(&self) {
        if let Ok(mut l) = self.life.lock() {
            l.live = l.live.saturating_sub(1);
            self.live_now.store(l.live, Ordering::Relaxed);
            if l.live == 0 {
                self.wake.notify_all();
            }
        }
        emit(Why::Detach, None);
    }

    /// The writer thread: a line every `period` while an executor is attached.
    fn run(&self, period: Duration) {
        let mut next = Instant::now() + period;
        let Ok(mut l) = self.life.lock() else { return };
        loop {
            if l.live == 0 {
                l.running = false;
                return;
            }
            let now = Instant::now();
            if now < next {
                l = match self.wake.wait_timeout(l, next - now) {
                    Ok((g, _)) => g,
                    Err(_) => return,
                };
                continue;
            }
            next = (next + period).max(now + period / 2);
            drop(l);
            emit(Why::Tick, Some(&self.live_now));
            l = match self.life.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
        }
    }

    #[cfg(test)]
    fn running(&self) -> bool {
        self.life.lock().is_ok_and(|l| l.running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The writer starts with the first attach, prints, and stops after the last detach; the
    /// d3d line carries every key even at zero.
    #[test]
    fn writer_lives_from_first_attach_to_last_detach() {
        // a writer of its own: devices other tests open count on the process's one
        let w: &'static Writer = Box::leak(Box::new(Writer::new()));
        let p = Duration::from_secs(30);
        let spawned = std::sync::Arc::new(Mutex::new(Vec::new()));
        let s = spawned.clone();
        let spawn = move |f: Box<dyn FnOnce() + Send>| {
            s.lock().unwrap().push(std::thread::spawn(f));
            true
        };
        w.attached(p, spawn.clone());
        w.attached(p, spawn.clone());
        assert_eq!(
            spawned.lock().unwrap().len(),
            1,
            "one writer for two executors"
        );
        w.detached();
        assert!(w.running());
        w.detached();
        let t = spawned.lock().unwrap().pop().unwrap();
        t.join().unwrap();
        assert!(!w.running(), "stopped after the last detach");
        w.attached(p, spawn);
        assert_eq!(
            spawned.lock().unwrap().len(),
            1,
            "a later attach starts it again"
        );
        w.detached();
        spawned.lock().unwrap().pop().unwrap().join().unwrap();
        assert!(!w.running());
        // no thread: start and detach lines only, and the next attach tries again
        w.attached(p, |_| false);
        assert!(!w.running());
        w.detached();
    }

    /// A tick after the last detach prints nothing: the gate is read under the line's lock.
    #[test]
    fn no_tick_after_the_last_detach() {
        let seq = || source().lock().unwrap().seq();
        let before = seq();
        emit(Why::Tick, Some(&AtomicU32::new(0)));
        assert_eq!(seq(), before, "gated tick printed nothing");
        emit(Why::Tick, Some(&AtomicU32::new(1)));
        assert_eq!(seq(), before + 1);
    }

    /// Inside Wine the line goes to the run's unix stderr whatever the app did to its Win32
    /// stderr: redirected to a file (SetStdHandle, as msvcrt's freopen of stderr does) or
    /// cleared, the line still takes Wine's route and nothing reaches the app's file.
    #[cfg(windows)]
    #[test]
    fn line_reaches_the_run_log_when_the_app_redirects_stderr() {
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(which: u32) -> *mut core::ffi::c_void;
            fn SetStdHandle(which: u32, h: *mut core::ffi::c_void) -> i32;
            fn WriteFile(
                file: *mut core::ffi::c_void,
                buf: *const u8,
                len: u32,
                written: *mut u32,
                overlapped: *mut core::ffi::c_void,
            ) -> i32;
        }
        const STD_ERROR_HANDLE: u32 = -12i32 as u32;
        if sys().dbg_write.is_none() {
            eprintln!(
                "line_reaches_the_run_log_when_the_app_redirects_stderr: skipped: not under Wine"
            );
            return;
        }
        let path =
            std::env::temp_dir().join(format!("vmmate-stats-redirect-{}.txt", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        let marker = "vmmate-stats v1 src=d3d redirect-test=1\n";
        // SAFETY: the process's standard error handle, swapped for our file and restored;
        // WriteFile writes our 8 bytes into the file (the app's view of stderr).
        unsafe {
            let old = GetStdHandle(STD_ERROR_HANDLE);
            assert_ne!(SetStdHandle(STD_ERROR_HANDLE, file.as_raw_handle()), 0);
            let mut n = 0;
            WriteFile(
                GetStdHandle(STD_ERROR_HANDLE),
                b"control\n".as_ptr(),
                8,
                &mut n,
                core::ptr::null_mut(),
            );
            let routed = sink(marker);
            assert_ne!(SetStdHandle(STD_ERROR_HANDLE, core::ptr::null_mut()), 0);
            let cleared = sink(marker);
            SetStdHandle(STD_ERROR_HANDLE, old);
            assert!(routed && cleared, "Wine's route both times");
        }
        drop(file);
        let got = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            got, "control\n",
            "the app's file has its own bytes and no stats line"
        );
    }

    #[test]
    fn line_has_every_key() {
        COUNTS.d12_no_pso.bump();
        let l = line(Why::Tick);
        let f = statline::parse(&l).expect("a stats line");
        assert!(l.starts_with("vmmate-stats v1 src=d3d wpid="), "{l}");
        for k in KEYS {
            assert!(f.iter().any(|(n, _, _)| n == k), "{k} in {l}");
        }
        assert!(
            f.iter().any(|&(n, t, _)| n == "d12_no_pso" && t >= 1),
            "{l}"
        );
    }
}
