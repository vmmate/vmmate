//! REPBULK poll under the engine's configuration (`x64_config`: every switch the
//! engine reads from its environment: REPBULK, split_lock_exact and tier 2 on). Run it by hand
//! only through scripts/nocrash.sh (its guest faults and stops must never reach the crash
//! reporter).
//!
//! - A loop around a long REP MOVS / STOS (bytes and quadwords; 256 MiB storing bytes, 32 MiB
//!   otherwise) whose guest raises a suspend request (pending byte 0) just before the REP each
//!   lap: every stop comes within two 4 KiB segments of the string's start (what the stop itself
//!   costs, whatever the host's load), RIP at the REP, the parked state x86's.
//! - The same loop suspended from another thread at random points (parked in the safe-point hook
//!   as Wine's suspend handler parks) and beside a split locked operation on another emulated
//!   thread (stop_world's kick): every parked state x86's (RCX/RSI/RDI against the bytes stored,
//!   the bytes before RDI this lap's, after it the previous lap's), most of them inside the
//!   string, no split-lock stop timed out; the latencies are logged, not asserted.
//! - A loop around a 20000-byte REP STOSB, above the tier-2 profile's slice, still tiers up; a
//!   suspend arriving while the profile runs that REP stops it after one slice, and the head,
//!   asked again, tiers up.
//!
//! Its own test binary: the hook and the fault handler are process-wide.

use std::sync::Mutex;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{JitThread, SAFE_POINT, SharedJit, fault};
use vmmate_x86::{CpuState, Emulator, Exit, Mode, mem, testkit};

/// Suspensions and split locked operations per form.
const STOPS: usize = 24;
/// Bytes a stop may move past the request: two segments.
const SEGS2: u64 = 2 * 4096;

static PARK_CPU: AtomicUsize = AtomicUsize::new(0);
static PARKED: AtomicBool = AtomicBool::new(false);
static RESUME: AtomicBool = AtomicBool::new(false);
/// Parks the hook has left: a resume is seen by its count, since the guest may park again before
/// the test looks at PARKED.
static UNPARKS: AtomicU64 = AtomicU64::new(0);
/// Parks the hook let go after 60 s with no resume: each fails the test.
static PARK_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
/// When the hook was entered: nanoseconds since EPOCH.
static PARKED_AT: AtomicU64 = AtomicU64::new(0);
static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
/// Every stop the hook served: (RIP, RCX, RDI).
static SEEN: Mutex<Vec<[u64; 3]>> = Mutex::new(Vec::new());

fn now_ns() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

extern "C" fn park(cpu: *mut CpuState) -> u64 {
    let t = now_ns();
    // SAFETY: the run loop passes its own thread's live state.
    let c = unsafe { &mut *cpu };
    c.set_pending_byte(0, 0);
    SEEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .push([c.rip, c.gpr[1], c.gpr[7]]);
    if cpu as usize == PARK_CPU.load(SeqCst) {
        PARKED_AT.store(t, SeqCst);
        PARKED.store(true, SeqCst);
        let t0 = Instant::now();
        while !RESUME.swap(false, SeqCst) {
            if t0.elapsed() >= Duration::from_secs(60) {
                PARK_TIMEOUTS.fetch_add(1, SeqCst);
                break;
            }
            std::thread::yield_now();
        }
        PARKED.store(false, SeqCst);
        UNPARKS.fetch_add(1, SeqCst);
    }
    0
}

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(
            t0.elapsed() < Duration::from_secs(120),
            "timed out waiting for {what}"
        );
        std::thread::yield_now();
    }
}

fn map(len: u64) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    p as u64
}

fn unmap(at: u64, len: u64) {
    // SAFETY: a mapping of our own, no longer used.
    unsafe { libc::munmap(at as *mut _, len as usize) };
}

fn slice<'a>(at: u64, n: u64) -> &'a [u8] {
    // SAFETY: inside the test's mappings; read while the guest thread is parked or gone.
    unsafe { std::slice::from_raw_parts(at as *const u8, n as usize) }
}

/// `code` at the start of a fresh 64 KiB mapping, a NOP after it (the exit): (base, exit).
fn place(code: &[u8]) -> (u64, u64) {
    let base = map(0x10000);
    let end = base + code.len() as u64;
    // SAFETY: our mapping.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len());
        *(end as *mut u8) = 0x90;
    }
    (base, end)
}

/// The loop: lap n (R8) fills the buffer at R10 with byte n mod 256 (STOS) or copies `len` bytes from
/// R11 + (n & 1) (MOVS), writes n + 1 to (R12), ends once (R13) is non-zero; `raise`: a store
/// of 1 to (R14), the thread's own pending byte, just before the REP.
fn source(op: &str, size: u64, len: u64, raise: bool) -> Vec<u8> {
    let count = len / size;
    let setup = if op.starts_with("movs") {
        "mov %r8,%rsi\nand $1,%esi\nadd %r11,%rsi\n"
    } else {
        "mov $0x0101010101010101,%r9\nmovzbl %r8b,%eax\nimul %r9,%rax\n"
    };
    let raise = if raise { "movb $1,(%r14)\n" } else { "" };
    let text = format!(
        ".text\n_p:\n1:\n{setup}mov %r10,%rdi\nmov ${count},%ecx\n{raise}rep {op}\ninc %r8\nmov %r8,(%r12)\nmov (%r13),%ecx\njrcxz 1b\n_e:\n"
    );
    testkit::assemble(&text)
        .expect("assemble")
        .func("p")
        .to_vec()
}

/// The REP's offset in `code` (its F3 prefix: the only one).
fn rep_at(code: &[u8]) -> u64 {
    let k: Vec<usize> = (0..code.len()).filter(|&k| code[k] == 0xf3).collect();
    assert_eq!(k.len(), 1, "one REP prefix in {code:x?}");
    k[0] as u64
}

struct Form {
    what: String,
    len: u64,
    dst: u64,
    src: u64,
    movs: bool,
    size: u64,
}

impl Form {
    /// The parked state against x86's, RIP inside [base, end): Some(bytes done) when it is at
    /// the REP at `rep`.
    fn check(&self, k: usize, cpu: &CpuState, base: u64, rep: u64, end: u64) -> Option<u64> {
        let what = &self.what;
        let (lap, rip) = (cpu.gpr[8], cpu.rip);
        assert!(rip >= base && rip <= end, "{what}: stop {k} at {rip:#x}");
        if rip != base + rep {
            return None;
        }
        let left = cpu.gpr[1];
        assert!(
            left <= self.len / self.size,
            "{what}: stop {k}: RCX {left:#x}"
        );
        let done = self.len - left * self.size;
        assert_eq!(
            cpu.gpr[7],
            self.dst + done,
            "{what}: stop {k}: RDI against RCX {left:#x}"
        );
        let b = slice(self.dst, self.len);
        let d = done as usize;
        if self.movs {
            let (now, prev) = ((lap & 1) as usize, (lap.wrapping_sub(1) & 1) as usize);
            assert_eq!(
                cpu.gpr[6],
                self.src + now as u64 + done,
                "{what}: stop {k}: RSI"
            );
            let p = slice(self.src, self.len + 1);
            assert!(
                b[..d] == p[now..now + d],
                "{what}: stop {k}: bytes before RDI"
            );
            assert!(
                b[d..] == p[prev + d..prev + self.len as usize],
                "{what}: stop {k}: bytes from RDI"
            );
        } else {
            let (now, prev) = (lap as u8, lap.wrapping_sub(1) as u8);
            let bad = |r: &[u8], want: u8| r.iter().position(|&x| x != want).map(|i| (i, r[i]));
            assert_eq!(
                bad(&b[..d], now),
                None,
                "{what}: stop {k} (lap {lap}, {done:#x} done): (offset, byte) before RDI, want {now:#x}"
            );
            assert_eq!(
                bad(&b[d..], prev),
                None,
                "{what}: stop {k} (lap {lap}, {done:#x} done): (offset, byte) from RDI, want {prev:#x}"
            );
        }
        Some(done)
    }
}

fn pct(v: &mut [Duration], p: usize) -> Duration {
    v.sort();
    v[(v.len() * p / 100).min(v.len() - 1)]
}

fn host_load() -> String {
    std::process::Command::new("uptime")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map_or_else(|| "uptime unavailable".into(), |s| s.trim().to_owned())
}

/// One run of the loop on its own thread: (base, REP offset, exit, the thread's state pointer
/// once it runs, the lap counter, the stop word, the join handle).
struct Running {
    base: u64,
    rep: u64,
    end: u64,
    cpu: *mut CpuState,
    laps: u64,
    stop: u64,
    t: std::thread::JoinHandle<(Exit, Box<CpuState>)>,
}

impl Running {
    fn start(form: &Form, op: &str, raise: bool) -> Running {
        let cfg = vmmate_xtajit::x64_config();
        let code = source(op, form.size, form.len, raise);
        let rep = rep_at(&code);
        let (base, end) = place(&code);
        let stop = Box::into_raw(Box::new(0u32)) as u64;
        let laps = Box::into_raw(Box::new(0u64)) as u64;
        let j = SharedJit::new(cfg);
        j.lock().add_exit(end);
        PARKED.store(false, SeqCst);
        RESUME.store(false, SeqCst);
        PARK_CPU.store(0, SeqCst);
        let (dst, src) = (form.dst, form.src);
        let t = std::thread::spawn(move || {
            let mut th = JitThread::new(j);
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = base;
            cpu.gpr[10] = dst;
            cpu.gpr[11] = src;
            cpu.gpr[12] = laps;
            cpu.gpr[13] = stop;
            cpu.gpr[14] = &raw mut cpu.pending as u64;
            cpu.set_rflags(0x202);
            let inside = mem::Inside::enter(&mut cpu);
            assert!(
                inside.is_some(),
                "split_lock_exact: the thread shows to stoppers"
            );
            PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
            // SAFETY: the code, buffers, stop word and counter are the test's, alive until the
            // join.
            let e = unsafe { th.run(&mut cpu) };
            drop(inside);
            fault::forget_cpu(&mut *cpu);
            (e, cpu)
        });
        wait_for("the thread to start", || PARK_CPU.load(SeqCst) != 0);
        Running {
            base,
            rep,
            end,
            cpu: PARK_CPU.load(SeqCst) as *mut CpuState,
            laps,
            stop,
            t,
        }
    }

    fn count(&self) -> u64 {
        // SAFETY: the loop's counter, written by the guest.
        unsafe { std::ptr::read_volatile(self.laps as *const u64) }
    }

    /// The stop word set, the thread joined: its end checked as x86's last lap.
    fn finish(self, form: &Form) {
        // SAFETY: the stop word the guest loop reads.
        unsafe { std::ptr::write_volatile(self.stop as *mut u32, 1) };
        // (a parked thread let go)
        RESUME.store(true, SeqCst);
        let (e, fin) = self.t.join().expect("the thread");
        let what = &form.what;
        assert_eq!(e, Exit::Boundary(self.end), "{what}");
        assert_eq!(
            (fin.gpr[1], fin.gpr[7]),
            (1, form.dst + form.len),
            "{what}: the end (RCX: the stop word, RDI)"
        );
        let mut last = (*fin).clone();
        last.rip = self.base + self.rep;
        last.gpr[8] = fin.gpr[8] - 1;
        last.gpr[1] = 0;
        assert_eq!(
            form.check(STOPS, &last, self.base, self.rep, self.end),
            Some(form.len),
            "{what}: the last lap"
        );
        RESUME.store(false, SeqCst);
        // SAFETY: boxed or mapped above, the thread is gone.
        unsafe {
            drop(Box::from_raw(self.stop as *mut u32));
            drop(Box::from_raw(self.laps as *mut u64));
        }
        unmap(self.base, 0x10000);
    }
}

/// A split locked increment (14..18 crosses 16 bytes), one per run.
fn split_code() -> Vec<u8> {
    testkit::assemble(".text\n_q:\nlock incl 14(%rbx)\n_f:\n")
        .expect("assemble")
        .func("q")
        .to_vec()
}

fn stop_form(op: &str, size: u64, len: u64) {
    let cfg = vmmate_xtajit::x64_config();
    assert!(cfg.rep_bulk, "REPBULK is on in the engine");
    assert!(cfg.split_lock_exact, "split_lock_exact is on in the engine");
    let _ = Emulator::with_config(Mode::Jit, cfg);
    let movs = op.starts_with("movs");
    let dst = map(len);
    let src = if movs { map(len + 0x4000) } else { 0 };
    if movs {
        // SAFETY: our mappings: the pattern, and the buffer as lap -1 (odd) leaves it.
        unsafe {
            let p = std::slice::from_raw_parts_mut(src as *mut u8, len as usize + 1);
            for (i, x) in p.iter_mut().enumerate() {
                *x = ((i as u64).wrapping_mul(0x9e37_79b9) >> 13) as u8;
            }
            std::ptr::copy_nonoverlapping((src + 1) as *const u8, dst as *mut u8, len as usize);
        }
    } else {
        // SAFETY: our mapping: lap -1's byte.
        unsafe { std::ptr::write_bytes(dst as *mut u8, 0xff, len as usize) };
    }
    let form = Form {
        what: format!("rep {op} {} MiB", len >> 20),
        len,
        dst,
        src,
        movs,
        size,
    };
    let what = &form.what;
    // (a) the guest's own request before each REP: the stop within two segments of its start
    let r = Running::start(&form, op, true);
    let mut worst = 0;
    let mut inside = 0;
    for k in 0..STOPS {
        wait_for("the thread to park", || PARKED.load(SeqCst));
        // SAFETY: the parked thread waits in park and touches nothing until RESUME.
        let done = form.check(k, unsafe { &*r.cpu }, r.base, r.rep, r.end);
        let Some(done) = done else {
            // SAFETY: as above.
            let rip = unsafe { (*r.cpu).rip } - r.base;
            panic!("{what}: guest request {k}: the stop at +{rip:#x}, not at the REP");
        };
        assert!(
            done <= SEGS2,
            "{what}: guest request {k}: {done:#x} bytes moved past the request"
        );
        worst = worst.max(done);
        inside += (done > 0 && done < len) as usize;
        if k + 1 == STOPS {
            // SAFETY: the stop word; this lap is the last.
            unsafe { std::ptr::write_volatile(r.stop as *mut u32, 1) };
        }
        let u = UNPARKS.load(SeqCst);
        RESUME.store(true, SeqCst);
        wait_for("the thread to resume", || UNPARKS.load(SeqCst) > u);
    }
    let (e, fin) = r.t.join().expect("the thread");
    assert_eq!(e, Exit::Boundary(r.end), "{what}");
    assert_eq!(fin.gpr[7], dst + len, "{what}: the end (RDI)");
    eprintln!(
        "{what}: {STOPS} guest requests, at most {worst:#x} bytes past one, {inside} inside the string"
    );
    assert!(
        inside * 2 >= STOPS,
        "{what}: {inside}/{STOPS} guest requests stopped inside the string"
    );
    // SAFETY: boxed in Running::start; the thread is joined.
    unsafe {
        drop(Box::from_raw(r.stop as *mut u32));
        drop(Box::from_raw(r.laps as *mut u64));
    }
    unmap(r.base, 0x10000);
    // (b) suspensions from another thread at random points of a lap, a split locked operation
    // beside it
    let r = Running::start(&form, op, false);
    wait_for("a lap", || r.count() >= 1);
    let t0 = Instant::now();
    let c0 = r.count();
    wait_for("four laps", || r.count() >= c0 + 4);
    let lap_time = (t0.elapsed() / (r.count() - c0) as u32).min(Duration::from_millis(50));
    let mut lat = Vec::new();
    let mut inside = 0;
    for k in 0..STOPS {
        std::thread::sleep(lap_time / 3 + Duration::from_micros((k as u64 * 7919) % 3000));
        let asked = now_ns();
        // SAFETY: the running thread's state (boxed, alive until the join); pending byte 0 is
        // what a suspend signal handler sets.
        unsafe { CpuState::request_suspend(r.cpu) };
        wait_for("the thread to park", || PARKED.load(SeqCst));
        lat.push(Duration::from_nanos(PARKED_AT.load(SeqCst) - asked));
        // SAFETY: the parked thread waits in park and touches nothing until RESUME.
        let at = form.check(k, unsafe { &*r.cpu }, r.base, r.rep, r.end);
        inside += at.is_some_and(|d| d > 0 && d < len) as usize;
        let u = UNPARKS.load(SeqCst);
        RESUME.store(true, SeqCst);
        wait_for("the thread to resume", || UNPARKS.load(SeqCst) > u);
    }
    let (p50, p90, max) = (pct(&mut lat, 50), pct(&mut lat, 90), pct(&mut lat, 100));
    eprintln!(
        "{what}: lap {lap_time:?} ({:.1} GB/s), suspend latency p50 {p50:?} p90 {p90:?} max {max:?}, {inside}/{STOPS} inside the string",
        len as f64 * if movs { 2.0 } else { 1.0 } / lap_time.as_secs_f64() / 1e9
    );
    let sc = split_code();
    let (qbase, qend) = place(&sc);
    let data = map(0x4000);
    let jq = SharedJit::new(cfg);
    jq.lock().add_exit(qend);
    let read = |c: &AtomicU64| c.load(SeqCst);
    let (s0, to0) = (read(&mem::SPLIT_STOPS), read(&mem::SPLIT_STOP_TIMEOUTS));
    let split = std::thread::spawn(move || {
        let mut th = JitThread::new(jq);
        let mut cpu = Box::new(CpuState::new());
        let inside = mem::Inside::enter(&mut cpu);
        let mut lat = Vec::new();
        for k in 0..=STOPS {
            std::thread::sleep(lap_time / 3 + Duration::from_micros((k as u64 * 6007) % 3000));
            cpu.rip = qbase;
            cpu.gpr[3] = data;
            let t = Instant::now();
            // SAFETY: the code and the data are our mappings.
            let e = unsafe { th.run(&mut cpu) };
            assert_eq!(e, Exit::Boundary(qend));
            // (the first run translates the block)
            if k > 0 {
                lat.push(t.elapsed());
            }
        }
        drop(inside);
        fault::forget_cpu(&mut *cpu);
        lat
    });
    let mut slat = split.join().expect("the split-lock thread");
    let (stops, timeouts) = (
        read(&mem::SPLIT_STOPS) - s0,
        read(&mem::SPLIT_STOP_TIMEOUTS) - to0,
    );
    let (q50, q90, qmax) = (pct(&mut slat, 50), pct(&mut slat, 90), pct(&mut slat, 100));
    eprintln!(
        "{what}: split locked op beside it p50 {q50:?} p90 {q90:?} max {qmax:?}, {stops} stops, {timeouts} timed out"
    );
    r.finish(&form);
    assert!(
        inside * 2 >= STOPS,
        "{what}: {inside}/{STOPS} suspensions inside the string"
    );
    if timeouts != 0 {
        panic!(
            "{what}: {timeouts} split-lock stops timed out (load: {})",
            host_load()
        );
    }
    assert_eq!(
        PARK_TIMEOUTS.load(SeqCst),
        0,
        "{what}: parks let go with no resume"
    );
    assert!(stops >= STOPS as u64, "{what}: {stops} split-lock stops");
    unmap(dst, len);
    if movs {
        unmap(src, len + 0x4000);
    }
    unmap(qbase, 0x10000);
    unmap(data, 0x4000);
}

#[test]
fn engine_config_stops_a_long_rep_within_two_segments() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    SAFE_POINT.store(park as *const () as usize, SeqCst);
    for (op, size, len) in [
        ("stosb", 1, 256 << 20),
        ("stosq", 8, 32 << 20),
        ("movsb", 1, 32 << 20),
        ("movsq", 8, 32 << 20),
    ] {
        stop_form(op, size, len);
    }
}

/// The thread whose profile a step hook raises a request on when its RIP is at REP_AT (0:
/// none).
static PROFILE_CPU: AtomicUsize = AtomicUsize::new(0);
static REP_AT: AtomicU64 = AtomicU64::new(0);

/// [`vmmate_x86::jit::PROFILE_STEP_HOOK`]: a suspend request arrives as the profile runs the
/// REP (once).
fn raise_in_profile() {
    let c = PROFILE_CPU.load(SeqCst) as *mut CpuState;
    // SAFETY: the profiling thread's own state (this hook runs on it), alive for its run.
    if !c.is_null() && unsafe { (*c).rip } == REP_AT.load(SeqCst) {
        // SAFETY: as above.
        unsafe { (*c).set_pending_byte(0, 1) };
        PROFILE_CPU.store(0, SeqCst);
    }
}

/// Tier 2 under the engine's configuration: a loop around a REP STOSB of 20000 bytes, above
/// the profile's slice, still tiers up with x86's end; and a suspend that arrives while the
/// profile runs that REP stops it after one slice (4096 elements), RIP at it, with x86's
/// registers, gives the profile up and asks again, so the loop still tiers up and ends as
/// x86's.
#[test]
fn engine_config_a_loop_around_a_long_rep_tiers_up_and_its_profile_stops_after_a_slice() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    SAFE_POINT.store(park as *const () as usize, SeqCst);
    let mut cfg = vmmate_xtajit::x64_config();
    assert!(cfg.tier2 != 0, "tier 2 is on in the engine");
    // (no profile budget: this tests slicing and asking again, not Config::tier2_budget, whose
    // 1 % of wall time is process-wide; a slow profile in the other test of this binary at
    // night load could have used it up, and its refusals leave no log)
    cfg.tier2_budget = 0;
    const COUNT: u64 = 20000;
    const LAPS: u64 = 3000;
    // Tier 2 stops its region before the REP (not lowered) and refuses an x64 loop region with no
    // back edge when fewer than 16 instructions run inside it per iteration (`tier2::NO_LOOP` /
    // `hot_exit`), so the body runs 17 lowered, flag-neutral instructions before the REP (the 3
    // setup MOVs plus 14 LEAs on unused scratch R11).
    let work = "lea 1(%r11),%r11\n".repeat(14);
    let text = format!(
        ".text\n_p:\n1:\nmov %r10,%rdi\nmov ${COUNT},%ecx\nmov %r8d,%eax\n{work}rep stosb\ninc %r8\nadd %r8,%rdx\ncmp %r9,%r8\njne 1b\n_e:\n"
    );
    let code = testkit::assemble(&text)
        .expect("assemble")
        .func("p")
        .to_vec();
    let rep = rep_at(&code);
    let (base, end) = place(&code);
    let buf = map(0x8000);
    for stop in [false, true] {
        // SAFETY: our mapping.
        unsafe { std::ptr::write_bytes(buf as *mut u8, 0xee, 0x8000) };
        SEEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
        PARK_CPU.store(0, SeqCst);
        let j = SharedJit::new(cfg);
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = base;
        cpu.gpr[9] = LAPS;
        cpu.gpr[10] = buf;
        cpu.set_rflags(0x202);
        REP_AT.store(base + rep, SeqCst);
        PROFILE_CPU.store(if stop { &raw mut *cpu as usize } else { 0 }, SeqCst);
        vmmate_x86::jit::PROFILE_STEP_HOOK.store(raise_in_profile as fn() as usize, SeqCst);
        let s0 = vmmate_x86::jit::tier2_stats();
        // SAFETY: the code and the buffer are our mappings.
        let e = unsafe { th.run(&mut cpu) };
        vmmate_x86::jit::PROFILE_STEP_HOOK.store(0, SeqCst);
        let s1 = vmmate_x86::jit::tier2_stats();
        let (regions, asked) = (s1.regions - s0.regions, s1.given_up[0] - s0.given_up[0]);
        let seen = std::mem::take(&mut *SEEN.lock().unwrap_or_else(|e| e.into_inner()));
        let what = format!("stop in the profile {stop}");
        assert_eq!(e, Exit::Boundary(end), "{what}");
        assert_eq!(
            (cpu.gpr[8], cpu.gpr[7], cpu.gpr[2]),
            (LAPS, buf + COUNT, LAPS * (LAPS + 1) / 2),
            "{what}: the end (laps, RDI, RDX)"
        );
        let b = slice(buf, 0x8000);
        assert!(
            b[..COUNT as usize].iter().all(|&x| x == (LAPS - 1) as u8)
                && b[COUNT as usize..].iter().all(|&x| x == 0xee),
            "{what}: the last lap's bytes"
        );
        if stop {
            assert_eq!(
                PROFILE_CPU.load(SeqCst),
                0,
                "{what}: the profile ran the REP"
            );
            assert_eq!(
                seen.as_slice(),
                &[[base + rep, COUNT - 4096, buf + 4096]],
                "{what}: the stops (RIP, RCX, RDI)"
            );
            assert!(asked >= 1, "{what}: the profile given up for the request");
        } else {
            assert!(seen.is_empty(), "{what}: stops {seen:x?}");
        }
        // (an interrupted profile asks again: the loop still tiers up)
        assert!(
            regions >= 1,
            "{what}: the loop tiered up ({regions} regions; before {s0:?}, after {s1:?}; tier-2 log {:?})",
            vmmate_x86::jit::tier2_log()
        );
        fault::forget_cpu(&mut *cpu);
        drop((th, j));
    }
    unmap(base, 0x10000);
    unmap(buf, 0x8000);
}
