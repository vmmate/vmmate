//! Safe-point reach (plan-entry-poll.md): forward links and forward inline-cache
//! hits enter a block past its `ldrb w16, [x28, #PENDING]; cbnz w16` check (`Jit::link_entry`),
//! so a suspension or a split-lock stop relies on every cycle of executed blocks passing a check
//! somewhere. Each loop below closes its cycle without a backward direct link: through a RET whose
//! address was replaced (a ring miss), a backward indirect JMP (an inline-cache hit, or the hashed
//! table with the caches off), a forward indirect CALL whose callee returns backward, and an x87
//! loop with a self back edge and one whose zone exit links back through an express word. Each
//! loop's path is asserted from the run's statistics (`took_path`). The guest itself sets the pending byte at one iteration, so the
//! bound is exact: the request is taken before the next iteration stores its count.
//!
//! A cycle closed by a RET that hits the return ring needs a backward edge elsewhere: a CALL's
//! return address lies above the CALL, so a cycle through it climbs back down through some
//! other edge. That edge is one of the kinds tested here.
//!
//! Its own test binary: `SAFE_POINT` is process-wide.

#[path = "difforacle/allon.rs"]
mod allon;

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::SeqCst;
use vmmate_x86::jit::{Config, JitThread, SAFE_POINT, SharedJit, ZONE_EXPRESS_LINKS, fault, ic};
use vmmate_x86::{CpuState, Exit, testkit};

static CALLS: AtomicU64 = AtomicU64::new(0);
static COUNT_AT: AtomicU64 = AtomicU64::new(0);
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// [`SAFE_POINT`]: take the request and note the loop count the guest last stored.
extern "C" fn take(cpu: *mut CpuState) -> u64 {
    CALLS.fetch_add(1, SeqCst);
    // SAFETY: the run loop passes its own thread's live state; COUNTER is the guest's counter
    // word, alive for the run.
    unsafe {
        COUNT_AT.store(
            std::ptr::read_volatile(COUNTER.load(SeqCst) as *const u32) as u64,
            SeqCst,
        );
        (*cpu).set_pending_byte(0, 0);
    }
    0
}

const ITERS: u64 = 200_000;
const PAGE: usize = 16384;

/// An anonymous read-write mapping of its own, unmapped on drop.
struct Pages(u64, usize);

impl Pages {
    fn new(len: usize) -> Self {
        // SAFETY: a fresh anonymous mapping.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        Pages(p as u64, len)
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: our own mapping, no longer used.
        unsafe { libc::munmap(self.0 as *mut libc::c_void, self.1) };
    }
}
const AT: u64 = 150_000;

/// Every loop: `Lh` stores rcx at (%rbx), sets the pending byte through %r9 when rcx equals %rdx,
/// counts rcx down and leaves at `Lx` (the last byte, an exit) at zero.
const HEAD: &str = "Lh: mov %ecx,(%rbx); cmp %rdx,%rcx; jne 1f; movb $1,(%r9); 1: dec %rcx; jz Lx";

fn cases() -> Vec<(&'static str, String)> {
    vec![
        (
            "ret_miss",
            format!("{HEAD}; call Lf; ud2; Lf: lea Lh(%rip),%rax; mov %rax,(%rsp); ret; Lx: nop"),
        ),
        ("jmp_back", format!("{HEAD}; lea Lh(%rip),%rax; jmp *%rax; Lx: nop")),
        (
            "jmp_back_two_targets",
            format!(
                "Lh2: nop; {HEAD}; lea Lh(%rip),%rax; lea Lh2(%rip),%r8; test $1,%cl; cmovz %r8,%rax; jmp *%rax; Lx: nop"
            ),
        ),
        (
            "call_fwd_ret_miss",
            format!(
                "{HEAD}; lea Lf(%rip),%rax; call *%rax; ud2; Lf: lea Lh(%rip),%rax; mov %rax,(%rsp); ret; Lx: nop"
            ),
        ),
        (
            // (every block opens an x87 zone and ends in a Jcc, and every target starts with an
            // x87 instruction: Tr::zone_exit's express words, linked forward past the zone
            // switch and back through the checked stub)
            "x87_zone_express",
            "Lh: fld1; fstp %st(0); mov %ecx,(%rbx); cmp %rdx,%rcx; jne La; fld1; fstp %st(0); movb $1,(%r9); La: fld1; fstp %st(0); dec %rcx; jnz Lh; Lx: nop"
                .to_string(),
        ),
        (
            "x87_loop",
            "Lh: mov %ecx,(%rbx); cmp %rdx,%rcx; jne 1f; movb $1,(%r9); 1: fld1; fadd %st(0),%st; fstp %st(0); dec %rcx; jnz Lh; Lx: nop"
                .to_string(),
        ),
        (
            // `Config::leaf_poll`: backward BL from a loop to a strict
            // `pure_ret_leaf` at a lower guest address skips the leaf's entry poll (+8); the
            // loop's own back edge (`jnz Lh`) must still bound suspension.
            "call_back_pure_ret_leaf",
            format!(
                "jmp Lh; Lleaf: add $1,%eax; ret; {HEAD}; call Lleaf; jmp Lh; Lx: nop"
            ),
        ),
    ]
}

fn configs() -> Vec<(&'static str, Config)> {
    let mut no_ic = allon::config();
    no_ic.ic_calls = false;
    no_ic.ic_jumps = false;
    let mut t2 = allon::config();
    t2.tier2 = 2;
    t2.tier2_i386 = true;
    let mut counted = allon::config();
    counted.count_ind = true;
    let mut no_ic_counted = no_ic;
    no_ic_counted.count_ind = true;
    vec![
        ("default", Config::default()),
        ("allon", allon::config()),
        ("allon-no-ic", no_ic),
        ("allon-t2", t2),
        ("allon-count", counted),
        ("allon-no-ic-count", no_ic_counted),
    ]
}

/// The path each loop exists to test, from the statistics of its run: `ic::HITS`, `ic::PROBES`
/// and `ic::STUB_PROBES` (`Config::count_ind`, so the counted configurations only) and
/// `ZONE_EXPRESS_LINKS` (link time, any configuration with `x87_zone_links`).
fn took_path(name: &str, cname: &str, p: Paths) -> Result<(), String> {
    let half = ITERS / 2;
    let ok = match (name, cname) {
        ("ret_miss", "allon-count" | "allon-no-ic-count") => p.stub >= half,
        ("jmp_back", "allon-count") => p.hits >= half,
        ("jmp_back_two_targets", "allon-no-ic-count") => p.hits == 0 && p.probes + p.stub >= half,
        ("call_fwd_ret_miss", "allon-count") => p.hits >= half && p.stub >= half,
        ("x87_zone_express", "allon" | "allon-no-ic" | "allon-count" | "allon-no-ic-count") => {
            p.zone > 0
        }
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("[{cname}] {name}: did not take its path: {p:?}"))
    }
}

#[derive(Debug)]
struct Paths {
    hits: u64,
    probes: u64,
    stub: u64,
    zone: u64,
}

fn run(name: &str, cname: &str, src: &str, cfg: Config) -> Result<(), String> {
    let p = run_paths(name, cname, src, cfg)?;
    took_path(name, cname, p)
}

fn run_paths(name: &str, cname: &str, src: &str, cfg: Config) -> Result<Paths, String> {
    // (local L labels only: a plain label is a Mach-O symbol, which ends the function and
    // leaves its references to the linker)
    let bytes = testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .map_err(|e| format!("{name}: assemble: {e}"))?
        .func("p")
        .to_vec();
    // code and data on pages of their own: translated code's pages are write-watched (smc.rs)
    let (code, data) = (Pages::new(PAGE), Pages::new(8 * PAGE));
    // SAFETY: the bytes fit the fresh code mapping.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), code.0 as *mut u8, bytes.len()) };
    let base = code.0;
    let exit = base + bytes.len() as u64 - 1;
    let counter = data.0;
    let j = SharedJit::new(cfg);
    j.lock().add_exit(exit);
    let mut th = JitThread::new(j);
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = base;
    cpu.gpr[1] = ITERS;
    cpu.gpr[2] = AT;
    cpu.gpr[3] = counter;
    cpu.gpr[4] = data.0 + 8 * PAGE as u64 - 64;
    cpu.gpr[9] = &raw mut cpu.pending as u64;
    COUNTER.store(counter, SeqCst);
    for c in [
        &ic::HITS,
        &ic::PROBES,
        &ic::STUB_PROBES,
        &ZONE_EXPRESS_LINKS,
    ] {
        c.store(0, SeqCst);
    }
    CALLS.store(0, SeqCst);
    COUNT_AT.store(0, SeqCst);
    // SAFETY: the test's code; its memory operands are the counter, the stack and the pending
    // byte, all alive until the run returns.
    let e = unsafe { th.run(&mut cpu) };
    let calls = CALLS.load(SeqCst);
    let at = COUNT_AT.load(SeqCst);
    let paths = Paths {
        hits: ic::HITS.load(SeqCst),
        probes: ic::PROBES.load(SeqCst),
        stub: ic::STUB_PROBES.load(SeqCst),
        zone: ZONE_EXPRESS_LINKS.load(SeqCst),
    };
    drop((code, data));
    if e != Exit::Boundary(exit) || cpu.gpr[1] != 0 {
        return Err(format!(
            "[{cname}] {name}: ended {e:?} with rcx {}",
            cpu.gpr[1]
        ));
    }
    if calls != 1 {
        return Err(format!(
            "[{cname}] {name}: the request was taken {calls} times (never polled if 0)"
        ));
    }
    if !(AT - 1..=AT).contains(&at) {
        return Err(format!(
            "[{cname}] {name}: requested at count {AT}, taken at {at}"
        ));
    }
    Ok(paths)
}

#[test]
fn every_cycle_reaches_a_safe_point() {
    fault::install_guest_faults();
    SAFE_POINT.store(take as *const () as usize, SeqCst);
    let mut bad = Vec::new();
    for (cname, cfg) in configs() {
        for (name, src) in cases() {
            if let Err(e) = run(name, cname, &src, cfg) {
                bad.push(e);
            }
        }
    }
    SAFE_POINT.store(0, SeqCst);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
