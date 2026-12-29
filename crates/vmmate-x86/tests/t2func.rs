//! HOT-TIER stage B (docs/designs/x86-t2-func.md): function-seeded tier 2. A CALL's
//! target counts its calls, asks tier 2 at Config::t2func_hot, has Config::t2func_k
//! invocations profiled and becomes a region whose RETs out of the frame are exits to tier 1;
//! with the switch off tier 1's words are those without it. Call-outs (Config::t2func_callout):
//! a call the profile does not follow is made by tier 1, the profile goes on at its return, and
//! the region makes tier 1's CALL with a ring-only continuation. x64 (the i386 suites are
//! Linux-only: tests/tier2_i386.rs). Its own test binary: the tier-2 log and counters are
//! process-wide, and every test counts region executions (VMMATE_X86_TIER2_COUNT, read once).

use vmmate_x86::jit::{
    self, Config, JitThread, SharedJit, TIER2_COUNT_NAMES, fault, tier2_counts, tier2_log,
    tier2_stats,
};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// body; jmp past funcs; funcs; the exit (its last byte).
fn code(body: &str, funcs: &str) -> Vec<u8> {
    let src = format!("{body}; jmp 99f; {funcs}; 99: nop");
    testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .unwrap_or_else(|e| panic!("assemble {src}: {e}"))
        .func("p")
        .to_vec()
}

/// Every test first: region execution counts on (read once per process, so before any test
/// runs code) and the guest-fault handlers.
fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: every test of this binary calls this first, and the others wait in call_once
    // meanwhile: nothing reads the environment while it is written.
    ONCE.call_once(|| unsafe { std::env::set_var("VMMATE_X86_TIER2_COUNT", "1") });
    fault::install_guest_faults();
}

/// Runs `bytes` from its start under cfg until its last byte or a fault: the exit, the state,
/// the log lines it added.
fn run_cpu(cfg: Config, bytes: &[u8]) -> (Exit, CpuState, Vec<String>) {
    let w = testkit::window();
    // SAFETY: the window is ours while the test holds the testkit lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), w.code as *mut u8, bytes.len());
    }
    let before = tier2_log().len();
    let end = w.code + bytes.len() as u64 - 1;
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(end);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[reg::RSP] = w.data + 0x8000;
    // SAFETY: code and stack live in the window.
    let e = unsafe { emu.run(&mut cpu) };
    let log = tier2_log();
    let added = log[before.min(log.len())..].to_vec();
    (e, cpu, added)
}

/// Runs `bytes` from its start to its last byte under cfg: (rax, rdx, rcx), the log lines it
/// added.
fn run(cfg: Config, bytes: &[u8]) -> ([u64; 3], Vec<String>) {
    let end = testkit::window().code + bytes.len() as u64 - 1;
    let (e, cpu, added) = run_cpu(cfg, bytes);
    assert_eq!(e, Exit::Boundary(end), "{added:#?}");
    (
        [cpu.gpr[reg::RAX], cpu.gpr[reg::RDX], cpu.gpr[reg::RCX]],
        added,
    )
}

/// Tier 2 with function seeds, loops left in tier 1 (their heads never hot enough here).
fn on(hot: u32, k: u32) -> Config {
    Config {
        tier2: 32,
        tier2_heat: 1 << 12,
        tier2_func: true,
        t2func_hot: hot,
        t2func_k: k,
        ..Config::default()
    }
}

const LOOP: &str =
    "mov $400,%ecx; xor %eax,%eax; xor %edx,%edx; 1: call Lf; call Lg; dec %ecx; jnz 1b";
const FUNCS: &str = "Lf: lea 3(%rax),%rax; add %rax,%rdx; ret; \
     Lg: push %rbx; mov %rax,%rbx; call Lf; add %rbx,%rdx; pop %rbx; ret";

#[test]
fn a_hot_function_tiers_up_and_computes_the_same() {
    init();
    let _g = testkit::lock();
    let b = code(LOOP, FUNCS);
    let (want, _) = run(Config::default(), &b);
    let s0 = tier2_stats();
    let (got, log) = run(on(8, 2), &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log:#?}");
    assert!(s1.func_slots > s0.func_slots, "no head counted: {log:#?}");
    assert!(s1.func_asks > s0.func_asks, "no head asked: {log:#?}");
    assert!(
        s1.regions > s0.regions && log.iter().any(|l| l.contains("installed")),
        "no function region: {log:#?}"
    );
    assert!(
        s1.func_patched > s0.func_patched,
        "no counter patched out: {log:#?}"
    );
}

#[test]
fn a_recursive_head_tiers_up_and_computes_the_same() {
    init();
    let _g = testkit::lock();
    let b = code(
        "mov $300,%ecx; xor %eax,%eax; xor %edx,%edx; 1: mov $3,%edi; call Lr; dec %ecx; jnz 1b",
        "Lr: add %rdi,%rax; test %edi,%edi; jz 2f; dec %edi; call Lr; add $1,%rdx; 2: ret",
    );
    let (want, _) = run(Config::default(), &b);
    let s0 = tier2_stats();
    let (got, log) = run(on(8, 2), &b);
    assert_eq!(got, want, "{log:#?}");
    assert!(tier2_stats().func_asks > s0.func_asks, "{log:#?}");
}

/// A function returning to an address it pushed (RSP not above its entry's) is given up and
/// its countdown patched out: it asks no more, and runs as before.
#[test]
fn a_return_inside_the_frame_gives_the_head_up() {
    init();
    let _g = testkit::lock();
    let b = code(
        "mov $300,%ecx; xor %eax,%eax; xor %edx,%edx; 1: call Lh; dec %ecx; jnz 1b",
        "Lh: add $1,%rax; lea 2f(%rip),%r11; push %r11; ret; 2: add $2,%rdx; ret",
    );
    let (want, _) = run(Config::default(), &b);
    let s0 = tier2_stats();
    let (got, log) = run(on(8, 4), &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log:#?}");
    assert!(s1.func_asks > s0.func_asks, "{log:#?}");
    assert!(
        s1.func_patched > s0.func_patched,
        "not patched out: {log:#?}"
    );
    // once patched out, one ask at most per head (here one head)
    assert!(
        s1.func_asks - s0.func_asks <= 2,
        "{} asks",
        s1.func_asks - s0.func_asks
    );
}

/// Off (Config::default()'s and VMMATE_X86_T2FUNC=0's), a CALL's target is translated as
/// without the switch; on, the only difference is the countdown after the safe point and its
/// ask stub before the block's data words: the code with those words taken out is the same.
#[test]
fn off_is_word_for_word_and_on_adds_only_the_countdown() {
    init();
    let _g = testkit::lock();
    let w = testkit::window();
    let b = code("call Lf", "Lf: lea 3(%rax),%rax; add %rax,%rdx; ret");
    // SAFETY: the window is ours while the test holds the testkit lock.
    unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), w.code as *mut u8, b.len()) };
    // Lf: the call's target (e8 rel32 at 0)
    let lf = w.code + 5 + i32::from_le_bytes(b[1..5].try_into().unwrap()) as i64 as u64;
    let base = Config {
        tier2: 32,
        ..Config::default()
    };
    let off = Config {
        tier2_func: false,
        ..on(8, 2)
    };
    let (plain, c0) = jit::t2f_block_words(base, lf, true).expect("translates");
    let (off_w, c1) = jit::t2f_block_words(off, lf, true).expect("translates");
    let (not_call, c2) = jit::t2f_block_words(on(8, 2), lf, false).expect("translates");
    let (on_w, c3) = jit::t2f_block_words(on(8, 2), lf, true).expect("translates");
    assert!(!c0 && !c1 && !c2 && c3, "counted: {c0} {c1} {c2} {c3}");
    assert_eq!(off_w, plain, "off: not the words without the switch");
    assert_eq!(
        not_call, plain,
        "not a call's target: not the words without the switch"
    );
    // the countdown: NOP, ADD x16, LDR, SUB, STR, TBNZ after the two safe-point words
    assert_eq!(on_w[2], 0xd503_201f, "{on_w:x?}");
    assert_eq!(
        on_w[3],
        0x9140_0000 | 0x401 << 10 | 23 << 5 | 16,
        "{on_w:x?}"
    );
    assert_eq!(on_w[7] & 0x7f00_001f, 0x3700_0011, "tbnz w17: {on_w:x?}");
    // (the safe point's CBNZ reaches its stub 6 words further)
    assert_eq!(on_w[0], plain[0]);
    assert_eq!(on_w[1], plain[1] + (6 << 5), "{on_w:x?}");
    // the stub: the guest rip (3), the exit code, the branch to exit; under the forced
    // NZCV-CARRIER: its exit into Rust first saves the carrier (mrs FS2, nzcv;
    // movz FOP, #NZCV_OP): the countdown runs before the block's entry save
    let carrier = jit::has_flagm()
        && std::env::var("VMMATE_X86_LEVERS_FORCE")
            .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"));
    let stub = if carrier { 7 } else { 5 };
    if carrier {
        assert_eq!(
            on_w[on_w.len() - 3..on_w.len() - 1],
            [0xd53b_4207, 0xd281_016d],
            "{on_w:x?}"
        );
    }
    let mut stripped = plain[..2].to_vec();
    stripped.extend_from_slice(&on_w[8..on_w.len() - stub]);
    assert_eq!(stripped, plain, "on: more than the countdown and its stub");
    assert_eq!(on_w.len(), plain.len() + 6 + stub);
}

/// Tier 2 with function seeds and call-outs, as the defaults run them (call continuations and
/// the dispatch2 ring kept across exits).
fn callout(hot: u32, k: u32) -> Config {
    Config {
        call_cont: true,
        dispatch2: true,
        t2func_callout: true,
        ..on(hot, k)
    }
}

/// The flags at a guest fault exact (Config::fault_flags, the engine's setting), with tier 1's
/// call continuations and ring as the engine runs them.
fn exact(c: Config) -> Config {
    Config {
        fault_flags: true,
        call_cont: true,
        dispatch2: true,
        ..c
    }
}

/// Continuations entered so far (TIER2_COUNT, every counted region).
fn conts() -> u64 {
    let k = TIER2_COUNT_NAMES
        .iter()
        .position(|&n| n == "continuations entered")
        .expect("a continuation counter");
    tier2_counts(0).0[k]
}

/// The main loop: L0 called 600 times (RCX counts down; R12 = the stack's top, 0 from the
/// fifth call before the end).
const MAIN: &str = "mov %rsp,%r12; mov $600,%ecx; xor %eax,%eax; xor %edx,%edx; \
                    1: cmp $5,%ecx; jne 5f; xor %r12d,%r12d; 5: call L0; dec %ecx; jnz 1b";

/// L0 to L5 call one another, each one deeper; L6 (body: what it does after its call) calls
/// L7 (callee) at depth 7 from L0, past the profile's depth: L0's profile calls it out.
fn chain(l6: &str, l7: &str) -> String {
    let mut s = String::new();
    for k in 0..6 {
        s += &format!(
            "L{k}: add \x24{},%rax; call L{}; add %rax,%rdx; ret; ",
            k + 1,
            k + 1
        );
    }
    format!("{s}L6: add $7,%rax; call L7; {l6}; ret; L7: {l7}")
}

/// A long callee: a 20-round loop.
const LONG: &str = "mov $20,%r8d; 3: add %r8,%rax; dec %r8d; jnz 3b; ret";

/// The call past the depth is made by tier 1 and the profile goes on at its return; the region
/// then calls the callee through tier 1's CALL and goes on in its continuation: the results are
/// tier 1's.
#[test]
fn a_call_out_to_a_long_callee_comes_back() {
    init();
    let _g = testkit::lock();
    let b = code(MAIN, &chain("add %rax,%rdx", LONG));
    let (want, _) = run(Config::default(), &b);
    let (s0, c0) = (tier2_stats(), conts());
    let (got, log) = run(callout(8, 2), &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log:#?}");
    assert!(s1.func_callouts > s0.func_callouts, "no call-out: {log:#?}");
    assert!(s1.func_resumes > s0.func_resumes, "no resume: {log:#?}");
    assert!(s1.regions > s0.regions, "no region: {log:#?}");
    assert!(conts() > c0, "no continuation entered: {log:#?}");
}

/// A guest fault in the callee of a call-out (tier 1's code, entered from a region's CALL): the
/// exception's context is tier 1's.
#[test]
fn a_fault_in_a_called_out_callee_has_tier_1s_context() {
    init();
    let _g = testkit::lock();
    let l7 = format!("cmp $5,%ecx; jne 4f; mov (%r12),%r10; 4: {LONG}");
    let b = code(MAIN, &chain("add %rax,%rdx", &l7));
    let (e0, want, _) = run_cpu(exact(Config::default()), &b);
    let c0 = conts();
    let (e1, got, log) = run_cpu(exact(callout(8, 2)), &b);
    assert!(matches!(e0, Exit::Fault(_)), "{e0:?}");
    assert_eq!(e1, e0, "{log:#?}");
    assert_eq!(
        (got.rip, got.fault_addr, got.gpr, got.rflags() & 0x8d5),
        (want.rip, want.fault_addr, want.gpr, want.rflags() & 0x8d5),
        "{log:#?}"
    );
    assert!(conts() > c0, "no continuation entered: {log:#?}");
}

/// A guest fault in a region after a continuation (L6's load after its call, in L0's region):
/// raised through its deopt record with tier 1's context.
#[test]
fn a_fault_after_a_continuation_has_tier_1s_context() {
    init();
    let _g = testkit::lock();
    let b = code(
        MAIN,
        &chain("mov (%r12),%r10; add %r10,%rdx; add %rax,%rdx", LONG),
    );
    let (e0, want, _) = run_cpu(exact(Config::default()), &b);
    let s0 = tier2_stats();
    let (e1, got, log) = run_cpu(exact(callout(8, 2)), &b);
    assert!(matches!(e0, Exit::Fault(_)), "{e0:?}");
    assert_eq!(e1, e0, "{log:#?}");
    assert_eq!(
        (got.rip, got.fault_addr, got.gpr, got.rflags() & 0x8d5),
        (want.rip, want.fault_addr, want.gpr, want.rflags() & 0x8d5),
        "{log:#?}"
    );
    assert!(
        tier2_stats().deopts > s0.deopts,
        "not raised by a region: {log:#?}"
    );
}

/// The callee writes to the region's code (a NOP after the call, the same byte) while the
/// region's continuation is on the thread's ring: the region is dropped, its continuation's NOP
/// becomes a dispatch exit, and the return goes on in tier 1.
#[test]
fn a_region_dropped_under_a_live_continuation_returns_to_tier_1() {
    init();
    let _g = testkit::lock();
    let l7 = format!("cmp $50,%ecx; jne 6f; movb $0x90,Lnop(%rip); 6: {LONG}");
    let b = code(MAIN, &chain("Lnop: nop; add %rax,%rdx", &l7));
    let (want, _) = run(Config::default(), &b);
    let (s0, c0) = (tier2_stats(), conts());
    let (got, log) = run(callout(8, 2), &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log:#?}");
    assert!(conts() > c0, "no continuation entered: {log:#?}");
    assert!(s1.requeued > s0.requeued, "no region dropped: {log:#?}");
}

/// The callee returns past the instruction after its call (a RET to another address): the ring
/// misses, the suspended invocation is abandoned when its head is called again, and the head is
/// given up after a few; the results are tier 1's.
#[test]
fn a_callee_returning_elsewhere_abandons_the_invocation() {
    init();
    let _g = testkit::lock();
    let b = code(
        MAIN,
        &chain(
            "inc %rdx; add %rax,%rdx",
            &format!("addq $3,(%rsp); {LONG}"),
        ),
    );
    let (want, _) = run(Config::default(), &b);
    let s0 = tier2_stats();
    let (got, log) = run(callout(8, 2), &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log:#?}");
    assert!(s1.func_callouts > s0.func_callouts, "no call-out: {log:#?}");
    assert!(
        s1.func_abandoned > s0.func_abandoned,
        "nothing abandoned: {log:#?}"
    );
}

/// "region <head>: N guest insts, M" (host words) of each region installed (log lines).
fn region_sizes(log: &[String]) -> Vec<String> {
    log.iter()
        .filter_map(|l| {
            let (head, rest) = l.split_once(": installed at ")?;
            let (_, rest) = rest.split_once(": ")?;
            let (sizes, _) = rest.split_once(" host words")?;
            Some(format!("{head}: {sizes}"))
        })
        .collect()
}

/// VMMATE_X86_T2FUNC_CALLOUT=0 (Config::t2func_callout off), and on without the call
/// continuations it needs: no call-out, no continuation, tier 1's results; on code with no call
/// past the depth, the regions are the same with the switch on and off.
#[test]
fn callout_off_is_as_without_it() {
    init();
    let _g = testkit::lock();
    let b = code(MAIN, &chain("add %rax,%rdx", LONG));
    let (want, _) = run(Config::default(), &b);
    let (s0, c0) = (tier2_stats(), conts());
    let off = Config {
        t2func_callout: false,
        ..callout(8, 2)
    };
    let (got, log_off) = run(off, &b);
    let no_cont = Config {
        call_cont: false,
        ..callout(8, 2)
    };
    let (got2, log_nc) = run(no_cont, &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log_off:#?}");
    assert_eq!(got2, want, "{log_nc:#?}");
    assert_eq!(
        s1.func_callouts, s0.func_callouts,
        "a call-out: {log_off:#?}"
    );
    assert_eq!(conts(), c0, "a continuation: {log_off:#?}");
    let b = code(LOOP, FUNCS);
    let (_, l0) = run(off, &b);
    let (_, l1) = run(callout(8, 2), &b);
    assert!(!region_sizes(&l0).is_empty(), "no region: {l0:#?}");
    assert_eq!(region_sizes(&l0), region_sizes(&l1), "{l0:#?}\n{l1:#?}");
}

/// NZCV-CARRIER (Config::nzcv_carrier) with function regions: the flags cross a head's
/// countdown (its ask leaves before the entry's save) and a call-out both ways (into
/// the callee, then back to the continuation); the results are tier 1's without the carrier.
fn carried(c: Config) -> Option<Config> {
    if !jit::has_flagm() {
        // (every Apple core from M1 on has it: a Mac without it is a detection bug)
        if cfg!(target_os = "macos") {
            panic!("FEAT_FlagM not detected on macOS");
        }
        return None;
    }
    Some(Config {
        nzcv_carrier: true,
        ..c
    })
}

#[test]
fn carrier_flags_reach_an_asking_head() {
    init();
    let _g = testkit::lock();
    let b = code(
        "mov $400,%ecx; xor %eax,%eax; xor %edx,%edx; \
         1: mov %rcx,%r9; shr $2,%r9; call Lh; dec %ecx; jnz 1b",
        "Lh: adc $1,%rdx; lea 3(%rax),%rax; ret",
    );
    let (want, _) = run(Config::default(), &b);
    let Some(c) = carried(on(8, 2)) else { return };
    let s0 = tier2_stats();
    let (got, log) = run(c, &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log:#?}");
    assert!(s1.func_asks > s0.func_asks, "no head asked: {log:#?}");
}

#[test]
fn carrier_flags_cross_a_call_out_both_ways() {
    init();
    let _g = testkit::lock();
    let funcs = chain(
        "adc $0,%rdx",
        "adc $5,%rax; mov $20,%r8d; 3: add %r8,%rax; dec %r8d; jnz 3b; \
         mov %rax,%r9; shr $3,%r9; ret",
    )
    .replace(
        "L6: add $7,%rax;",
        "L6: add $7,%rax; mov %rax,%r9; shr $2,%r9;",
    );
    let b = code(MAIN, &funcs);
    let (want, _) = run(Config::default(), &b);
    for c in [callout(8, 2), exact(callout(8, 2))] {
        let Some(c) = carried(c) else { return };
        let (s0, c0) = (tier2_stats(), conts());
        let (got, log) = run(c, &b);
        let s1 = tier2_stats();
        assert_eq!(got, want, "{log:#?}");
        assert!(s1.func_callouts > s0.func_callouts, "no call-out: {log:#?}");
        assert!(conts() > c0, "no continuation entered: {log:#?}");
    }
}

/// Regression: `L::materialize` for `Fs::Rot` calls `env.helper` via BL, which
/// clobbered `BASE` (x30) before `call_out` computed the return-ring guest address via
/// `guest_addr(X9, ra)` when `carry == false` (NZCV-CARRIER off). Without reloading `BASE`,
/// every return from the callee misses the ring (`conts() == c0`).
#[test]
fn call_out_after_rot_keeps_base_for_return_ring() {
    init();
    let _g = testkit::lock();
    let funcs = chain(
        "adc $0,%rdx",
        "jnz 4f; add $1,%rax; 4: adc $5,%rax; mov $20,%r8d; 3: add %r8,%rax; dec %r8d; jnz 3b; ret",
    )
    .replace("L6: add $7,%rax;", "L6: add $7,%rax; rol $1,%r9;");
    let b = code(MAIN, &funcs);
    let (want, _) = run(Config::default(), &b);
    let c = Config {
        nzcv_carrier: false,
        ..callout(8, 2)
    };
    let (s0, c0) = (tier2_stats(), conts());
    let (got, log) = run(c, &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log:#?}");
    assert!(s1.func_callouts > s0.func_callouts, "no call-out: {log:#?}");
    assert!(
        conts() > c0,
        "call_out after Fs::Rot missed every return-ring continuation (clobbered BASE): {log:#?}"
    );
}

/// A profiled function whose own frame reaches an x87 instruction counts toward
/// x87_cut_root (and its hits), not x87_cut_callee.
#[test]
fn x87_cut_in_head_frame_counts_root_only() {
    init();
    let _g = testkit::lock();
    let b = code(
        "mov $400,%ecx; xor %eax,%eax; xor %edx,%edx; 1: call Lf; dec %ecx; jnz 1b",
        "Lf: lea 3(%rax),%rax; add %rax,%rdx; fld1; fstp %st(0); ret",
    );
    let (want, _) = run(Config::default(), &b);
    let s0 = tier2_stats();
    let (got, log) = run(on(8, 2), &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log:#?}");
    assert!(
        s1.x87_cut_root > s0.x87_cut_root,
        "no root x87 cut: {log:#?}"
    );
    assert!(
        s1.x87_cut_root_hits > s0.x87_cut_root_hits,
        "no root x87 hits: {log:#?}"
    );
    assert_eq!(
        s1.x87_cut_callee, s0.x87_cut_callee,
        "unexpected callee x87 cut: {log:#?}"
    );
    assert_eq!(
        s1.x87_cut_callee_hits, s0.x87_cut_callee_hits,
        "unexpected callee x87 hits: {log:#?}"
    );
}

/// A profiled function calling a callee that reaches x87 after its prologue counts
/// toward x87_cut_callee (and its hits).
#[test]
fn x87_cut_in_callee_counts_callee() {
    init();
    let _g = testkit::lock();
    let b = code(
        "mov $400,%ecx; xor %eax,%eax; xor %edx,%edx; 1: call Lf; dec %ecx; jnz 1b",
        "Lf: lea 3(%rax),%rax; call Lg; add %rax,%rdx; ret; \
         Lg: push %rbp; mov %rsp,%rbp; add $1,%rax; fld1; fstp %st(0); pop %rbp; ret",
    );
    let (want, _) = run(Config::default(), &b);
    let s0 = tier2_stats();
    let (got, log) = run(on(8, 2), &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log:#?}");
    assert!(
        s1.x87_cut_callee > s0.x87_cut_callee,
        "no callee x87 cut: {log:#?}"
    );
    assert!(
        s1.x87_cut_callee_hits > s0.x87_cut_callee_hits,
        "no callee x87 hits: {log:#?}"
    );
}

/// A loop head whose first instruction is x87 is refused before profiling in `t2_wants`
/// and bumps `pre_refused_x87` (and `pre_refused`). The function-head path (`t2_func_wants`) never
/// reaches its pre-refusal for a static x87 entry because `t2f_counts` and `t2f_slot` gate on
/// `t2_head` (which already checks `t2_head_lowered`), and a single-block x87 self-loop stays an
/// in-block branch for the same reason; `pushfq; popfq` ends the first block so `jnz 1b` leaves
/// from a later block through a link slot into `t2_wants`.
#[test]
fn x87_loop_head_is_pre_refused_before_profiling() {
    init();
    let _g = testkit::lock();
    let b = code(
        "mov $40,%ecx; xor %eax,%eax; xor %edx,%edx; \
         1: fld1; fstp %st(0); pushfq; popfq; lea 3(%rax),%rax; dec %ecx; jnz 1b",
        "",
    );
    let (want, _) = run(Config::default(), &b);
    let cfg = Config {
        tier2: 32,
        tier2_heat: 8,
        ..Config::default()
    };
    let s0 = tier2_stats();
    let (got, log) = run(cfg, &b);
    let s1 = tier2_stats();
    assert_eq!(got, want, "{log:#?}");
    assert!(
        s1.pre_refused_x87 > s0.pre_refused_x87,
        "no x87 pre-refusal: {log:#?}"
    );
    assert!(s1.pre_refused > s0.pre_refused, "no pre-refusal: {log:#?}");
    assert_eq!(
        s1.x87_cut_root, s0.x87_cut_root,
        "unexpected root x87 cut: {log:#?}"
    );
    assert_eq!(
        s1.x87_cut_callee, s0.x87_cut_callee,
        "unexpected callee x87 cut: {log:#?}"
    );
}

/// i386 (the window below 4 GiB: Linux, or macOS under the entitled runner): the chain of
/// tests above in 32-bit code (EDI the long callee's count), from the interpreter's end state.
fn run32(cfg: Config, mode: Mode, body: &str, funcs: &str) -> testkit::Snap {
    let src = format!(
        ".code32\n_p:\n{}\n_e:\n",
        format!("{body}; jmp 99f; {funcs}; 99:").replace("; ", "\n")
    );
    let code = testkit::assemble(&src)
        .unwrap_or_else(|e| panic!("assemble {src}: {e}"))
        .func("p")
        .to_vec();
    let w = testkit::window32();
    let mut s = testkit::Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..testkit::Snap::default()
    };
    s.gpr[4] = w.data + 0x8000;
    let case = testkit::Case {
        name: "t2func32",
        code: &code,
        data: &[0u8; 64],
        snap: s,
        flag_mask: 0x8d5,
    };
    testkit::run_emulated32(&case, mode, cfg)
        .unwrap_or_else(|f| panic!("faulted: {f:?}\n{:#?}", tier2_log()))
        .0
}

const MAIN32: &str = "mov $600,%ecx; xor %eax,%eax; xor %edx,%edx; 1: call L0; dec %ecx; jnz 1b";
const LONG32: &str = "mov $20,%edi; 3: add %edi,%eax; dec %edi; jnz 3b; ret";

fn chain32(l6: &str, l7: &str) -> String {
    let mut s = String::new();
    for k in 0..6 {
        s += &format!(
            "L{k}: add \x24{},%eax; call L{}; add %eax,%edx; ret; ",
            k + 1,
            k + 1
        );
    }
    format!("{s}L6: add $7,%eax; call L7; {l6}; ret; L7: {l7}")
}

fn callout32() -> Config {
    Config {
        tier2_i386: true,
        ..callout(8, 2)
    }
}

#[test]
fn i386_a_call_out_to_a_long_callee_comes_back() {
    if testkit::skip_i386() {
        return;
    }
    init();
    let _g = testkit::lock();
    let funcs = chain32("add %eax,%edx", LONG32);
    let want = run32(Config::default(), Mode::Interp, MAIN32, &funcs);
    let (s0, c0) = (tier2_stats(), conts());
    let got = run32(callout32(), Mode::Jit, MAIN32, &funcs);
    let s1 = tier2_stats();
    let diff = testkit::diff(&(want, Vec::new()), &(got, Vec::new()), 0x8d5);
    assert!(diff.is_empty(), "{diff}\n{:#?}", tier2_log());
    assert!(
        s1.func_callouts > s0.func_callouts,
        "no call-out: {:#?}",
        tier2_log()
    );
    assert!(
        s1.func_resumes > s0.func_resumes,
        "no resume: {:#?}",
        tier2_log()
    );
    assert!(conts() > c0, "no continuation entered: {:#?}", tier2_log());
}

#[test]
fn i386_a_callee_returning_elsewhere_abandons_the_invocation() {
    if testkit::skip_i386() {
        return;
    }
    init();
    let _g = testkit::lock();
    let funcs = chain32(
        "add $1,%edx; add %eax,%edx",
        &format!("addl $3,(%esp); {LONG32}"),
    );
    let want = run32(Config::default(), Mode::Interp, MAIN32, &funcs);
    let s0 = tier2_stats();
    let got = run32(callout32(), Mode::Jit, MAIN32, &funcs);
    let s1 = tier2_stats();
    let diff = testkit::diff(&(want, Vec::new()), &(got, Vec::new()), 0x8d5);
    assert!(diff.is_empty(), "{diff}\n{:#?}", tier2_log());
    assert!(
        s1.func_abandoned > s0.func_abandoned,
        "nothing abandoned: {:#?}",
        tier2_log()
    );
}

// ---- stage B+ (docs/designs/x86-t2-func.md §10) ----

/// Call-outs of indirect CALLs too (Config::t2func_icall).
fn icall(hot: u32, k: u32) -> Config {
    Config {
        t2func_icall: true,
        ..callout(hot, k)
    }
}

/// The frame exit's inline RET (Config::t2func_ret).
fn ret_on(c: Config) -> Config {
    Config {
        t2func_ret: true,
        ..c
    }
}

/// The region execution counter called name so far (TIER2_COUNT, every counted region).
fn counted(name: &str) -> u64 {
    let k = TIER2_COUNT_NAMES
        .iter()
        .position(|&n| n == name)
        .unwrap_or_else(|| panic!("no counter {name:?}"));
    tier2_counts(0).0[k]
}

/// L6's call of L7 made indirect: through a register, through the stack slot the call's own
/// push then overwrites, through a pushed pointer.
const ICALLS: [&str; 3] = [
    "lea L7(%rip),%r11; call *%r11;",
    "lea L7(%rip),%r11; mov %r11,-8(%rsp); call *-8(%rsp);",
    "lea L7(%rip),%r11; push %r11; call *(%rsp); add $8,%rsp;",
];

/// An indirect CALL past the profile's depth: without Config::t2func_icall every region run
/// misses its guards there and goes on in tier 1; with it the region makes tier 1's indirect
/// CALL and goes on in its continuation. The results are tier 1's either way, also with the
/// ring counters (Config::count_ind) and exact fault flags.
#[test]
fn an_indirect_call_out_comes_back() {
    init();
    let _g = testkit::lock();
    for how in ICALLS {
        let b = code(MAIN, &chain("add %rax,%rdx", LONG).replace("call L7;", how));
        let (want, _) = run(Config::default(), &b);
        let m0 = counted("guard misses");
        let (off, log0) = run(callout(8, 2), &b);
        let (m1, c1, s1) = (counted("guard misses"), conts(), tier2_stats());
        let i1 = counted("indirect call-outs");
        let (got, log) = run(icall(8, 2), &b);
        let (m2, c2, s2) = (counted("guard misses"), conts(), tier2_stats());
        assert!(
            counted("indirect call-outs") - i1 > 100,
            "{how}: {} indirect call-outs: {log:#?}",
            counted("indirect call-outs") - i1
        );
        assert!(
            region_sizes(&log)
                .iter()
                .any(|r| region_sizes(&log0).iter().all(|o| o != r)),
            "{how}: no region differs from the one without the switch: {log0:#?}\n{log:#?}"
        );
        assert_eq!(off, want, "{how}: {log0:#?}");
        assert_eq!(got, want, "{how}: {log:#?}");
        assert!(
            s2.func_callouts > s1.func_callouts,
            "{how}: no call-out: {log:#?}"
        );
        assert!(c2 > c1, "{how}: no continuation entered: {log:#?}");
        assert!(m1 - m0 > 100, "{how}: off, {} guard misses", m1 - m0);
        assert!(
            (m2 - m1) * 10 < m1 - m0,
            "{how}: {} guard misses on, {} off: {log:#?}",
            m2 - m1,
            m1 - m0
        );
        for c in [
            Config {
                count_ind: true,
                ..icall(8, 2)
            },
            exact(icall(8, 2)),
            ret_on(icall(8, 2)),
        ] {
            let (got, log) = run(c, &b);
            assert_eq!(got, want, "{how}: {log:#?}");
        }
        if let Some(c) = carried(icall(8, 2)) {
            let (got, log) = run(c, &b);
            assert_eq!(got, want, "{how} (carrier): {log:#?}");
        }
    }
}

/// One indirect CALL site (in a loop of Lp, under Config::t2_poll too) to two targets: La, which
/// the profile inlines, and Lb, whose first instruction (CLFLUSH) stops it, which it calls out:
/// the region guards La and calls Lb through tier 1's indirect CALL.
#[test]
fn a_polymorphic_site_inlines_one_target_and_calls_the_other_out() {
    init();
    let _g = testkit::lock();
    let b = code(
        "mov $600,%ecx; xor %eax,%eax; xor %edx,%edx; 1: call Lp; dec %ecx; jnz 1b",
        "Lp: mov $2,%r8d; 6: lea La(%rip),%r11; lea Lb(%rip),%r10; cmp $1,%r8d; \
         cmove %r10,%r11; call *%r11; add %rax,%rdx; dec %r8d; jnz 6b; ret; \
         La: add $3,%rax; ret; \
         Lb: clflush (%rsp); add $5,%rax; ret",
    );
    let (want, _) = run(Config::default(), &b);
    for c in [
        icall(8, 2),
        Config {
            t2_poll: true,
            ..icall(8, 2)
        },
    ] {
        let (s0, c0, m0) = (tier2_stats(), conts(), counted("guard misses"));
        let i0 = counted("indirect call-outs");
        let (got, log) = run(c, &b);
        let s1 = tier2_stats();
        assert_eq!(got, want, "{log:#?}");
        assert!(
            counted("indirect call-outs") > i0,
            "no indirect call-out: {log:#?}"
        );
        assert!(s1.func_callouts > s0.func_callouts, "no call-out: {log:#?}");
        assert!(s1.regions > s0.regions, "no region: {log:#?}");
        assert!(conts() > c0, "no continuation entered: {log:#?}");
        assert!(
            counted("guard misses") - m0 < 50,
            "{} guard misses: {log:#?}",
            counted("guard misses") - m0
        );
    }
}

/// The frame exit as tier 1's RET in the region (Config::t2func_ret): tier 1's results with
/// both ring layouts, exact fault flags, call-outs and the carrier; the inline RETs counted.
#[test]
fn the_frame_exit_returns_inline() {
    init();
    let _g = testkit::lock();
    let b = code(LOOP, FUNCS);
    let (want, _) = run(Config::default(), &b);
    let mut cs = vec![
        on(8, 2),
        Config {
            dispatch2: true,
            ..on(8, 2)
        },
        exact(on(8, 2)),
        callout(8, 2),
    ];
    cs.extend(carried(exact(on(8, 2))));
    for c in cs {
        let r0 = counted("frame returns");
        let (got, log) = run(ret_on(c), &b);
        assert_eq!(got, want, "{log:#?}");
        assert!(counted("frame returns") > r0, "no inline RET: {log:#?}");
    }
}

/// A frame exit with RET 8, its head called and also entered by an indirect JMP after a pushed
/// address (the table holds the region; the ring's top is not its entry, so the ring misses into
/// the indirect stub). (A direct JMP's link stays on the tier-1 block: install re-points the
/// table and CALL links.)
#[test]
fn a_frame_exit_pops_its_bytes_and_misses_the_ring_when_jumped_to() {
    init();
    let _g = testkit::lock();
    let b = code(
        "mov $400,%ecx; xor %eax,%eax; xor %edx,%edx; \
         1: push %rcx; call Ls; push %rcx; lea 2f(%rip),%r11; push %r11; lea Ls(%rip),%r10; jmp *%r10; \
         2: dec %ecx; jnz 1b",
        "Ls: add 8(%rsp),%rax; add %rax,%rdx; ret $8",
    );
    let (want, _) = run(Config::default(), &b);
    let mut cs = vec![on(8, 2), callout(8, 2)];
    cs.extend(carried(callout(8, 2)));
    for c in cs {
        let (r0, x0) = (counted("frame returns"), counted("frame return misses"));
        let (got, log) = run(ret_on(c), &b);
        assert_eq!(got, want, "{log:#?}");
        assert!(counted("frame returns") > r0, "no inline RET: {log:#?}");
        assert!(
            counted("frame return misses") > x0,
            "the JMP entry's RET never missed the ring: {log:#?}"
        );
    }
}

/// A call-out whose callee (L7, or L8 reached from it by a tail JMP) has a function region of
/// its own with an inline RET: that RET takes the profile's resume stub off the ring with x16 =
/// the return address, so the profile resumes there.
#[test]
fn a_call_out_into_a_region_with_an_inline_ret_resumes_the_profile() {
    init();
    let _g = testkit::lock();
    let direct = (MAIN.to_string(), chain("add %rax,%rdx", LONG));
    let tail = (
        MAIN.replace("5: call L0;", "5: call L8; call L0;"),
        format!("{}; L8: {LONG}", chain("add %rax,%rdx", "jmp L8")),
    );
    for (body, funcs) in [direct, tail] {
        let b = code(&body, &funcs);
        let (want, _) = run(Config::default(), &b);
        for k in [2, 3] {
            let (s0, r0) = (tier2_stats(), counted("frame returns"));
            let (got, log) = run(ret_on(callout(8, k)), &b);
            let s1 = tier2_stats();
            assert_eq!(got, want, "{log:#?}");
            assert!(s1.func_resumes > s0.func_resumes, "no resume: {log:#?}");
            assert!(counted("frame returns") > r0, "no inline RET: {log:#?}");
        }
    }
}

/// Config::t2func_icall and Config::t2func_ret change the regions they apply to (so the
/// comparison below can see a change) and, without T2FUNC, nothing. (Off, both take the code
/// paths of 37b9d87b00: root RETs stay stops, indirect() emits its guards and its miss.)
#[test]
fn icall_and_ret_off_are_as_without_them() {
    init();
    let _g = testkit::lock();
    let b = code(
        MAIN,
        &chain("add %rax,%rdx", LONG).replace("call L7;", ICALLS[0]),
    );
    let (_, l0) = run(callout(8, 2), &b);
    let (_, l1) = run(ret_on(icall(8, 2)), &b);
    assert!(!region_sizes(&l0).is_empty(), "no region: {l0:#?}");
    assert_ne!(region_sizes(&l0), region_sizes(&l1), "{l0:#?}\n{l1:#?}");
    let b = code(LOOP, FUNCS);
    let t2 = Config {
        tier2: 32,
        ..Config::default()
    };
    let (_, l2) = run(t2, &b);
    let (_, l3) = run(
        Config {
            t2func_icall: true,
            t2func_ret: true,
            ..t2
        },
        &b,
    );
    assert_eq!(region_sizes(&l2), region_sizes(&l3), "{l2:#?}\n{l3:#?}");
}

/// §6: a guest fault inside a callee a function region inlined (Lf in Lg's region): raised
/// through its deopt record with tier 1's context, with the frame exit's inline RET or without.
#[test]
fn a_fault_in_an_inlined_callee_has_tier_1s_context() {
    init();
    let _g = testkit::lock();
    let b = code(
        &MAIN.replace("call L0", "call Lg"),
        "Lg: push %rbx; mov %rax,%rbx; call Lf; add %rbx,%rdx; pop %rbx; ret; \
         Lf: add (%r12),%r10; lea 3(%rax),%rax; add %rax,%rdx; ret",
    );
    let (e0, want, _) = run_cpu(exact(Config::default()), &b);
    assert!(matches!(e0, Exit::Fault(_)), "{e0:?}");
    for c in [exact(on(8, 2)), exact(ret_on(on(8, 2)))] {
        let s0 = tier2_stats();
        let (e1, got, log) = run_cpu(c, &b);
        assert_eq!(e1, e0, "{log:#?}");
        assert_eq!(
            (got.rip, got.fault_addr, got.gpr, got.rflags() & 0x8d5),
            (want.rip, want.fault_addr, want.gpr, want.rflags() & 0x8d5),
            "{log:#?}"
        );
        assert!(
            tier2_stats().deopts > s0.deopts,
            "not raised by a region: {log:#?}"
        );
    }
}

/// The main loop of the longjmp tests: R13 the stack before each call, R14 the landing after it.
const MAINJ: &str = "mov %rsp,%r13; lea 7f(%rip),%r14; mov $600,%ecx; xor %eax,%eax; \
                     xor %edx,%edx; 1: call L0; 7: dec %ecx; jnz 1b";

/// §6: longjmp out of a profiled frame (every eighth call RSP goes back to the caller's and a
/// JMP lands after the CALL), from an inlined callee and from a called-out one: tier 1's
/// results under every switch.
#[test]
fn longjmp_out_of_a_profiled_frame_keeps_tier_1s_results() {
    init();
    let _g = testkit::lock();
    const JUMP: &str = "test $7,%ecx; jnz 8f; mov %r13,%rsp; jmp *%r14; 8:";
    let inlined =
        format!("L0: add $1,%rax; call Lj; add %rax,%rdx; ret; Lj: {JUMP} add $2,%rdx; ret");
    let called_out = chain("add %rax,%rdx", &format!("{JUMP} {LONG}"));
    for funcs in [inlined, called_out] {
        let b = code(MAINJ, &funcs);
        let (want, _) = run(Config::default(), &b);
        let mut cs = vec![on(8, 2), callout(8, 2), ret_on(icall(8, 2))];
        cs.extend(carried(ret_on(icall(8, 2))));
        for c in cs {
            let s0 = tier2_stats();
            let (got, log) = run(c, &b);
            assert_eq!(got, want, "{log:#?}");
            assert!(tier2_stats().func_asks > s0.func_asks, "no ask: {log:#?}");
        }
    }
}

/// §6: four threads on one JIT run the same hot functions: their counters trip while another
/// thread profiles the head (its ask is re-armed; tier2/func.rs tests the case itself), and
/// every thread ends with tier 1's results.
#[test]
fn threads_at_a_tripped_counter_keep_tier_1s_results() {
    init();
    let _g = testkit::lock();
    let b = code(LOOP, FUNCS);
    let (want, _) = run(Config::default(), &b);
    let w = testkit::window();
    let (code_at, data) = (w.code, w.data);
    let end = code_at + b.len() as u64 - 1;
    let mut cs = vec![on(8, 2), ret_on(callout(8, 2))];
    cs.extend(carried(ret_on(icall(8, 2))));
    for c in cs {
        let j = SharedJit::new(c);
        j.lock().add_exit(end);
        let s0 = tier2_stats();
        let threads: Vec<_> = (0..4u64)
            .map(|k| {
                let j = j.clone();
                std::thread::spawn(move || {
                    let mut th = JitThread::new(j);
                    let mut cpu = Box::new(CpuState::new());
                    cpu.rip = code_at;
                    cpu.gpr[reg::RSP] = data + 0x8000 - k * 0x1000;
                    // SAFETY: the window's code and stacks, ours while the test holds its lock.
                    let e = unsafe { th.run(&mut cpu) };
                    fault::forget_cpu(&mut *cpu);
                    (e, [cpu.gpr[reg::RAX], cpu.gpr[reg::RDX], cpu.gpr[reg::RCX]])
                })
            })
            .collect();
        for t in threads {
            let (e, got) = t.join().expect("a guest thread panicked");
            assert_eq!(e, Exit::Boundary(end), "{:#?}", tier2_log());
            assert_eq!(got, want, "{:#?}", tier2_log());
        }
        assert!(tier2_stats().func_asks > s0.func_asks, "no ask");
    }
}

/// i386: the frame exit's inline RET (stdcall RET 4 too) and an indirect call-out, from the
/// interpreter's end state.
#[test]
fn i386_the_frame_exit_and_an_indirect_call_out() {
    if testkit::skip_i386() {
        return;
    }
    init();
    let _g = testkit::lock();
    let stdcall = (
        "mov $400,%ecx; xor %eax,%eax; xor %edx,%edx; 1: push %ecx; call Ls; dec %ecx; jnz 1b",
        "Ls: add 4(%esp),%eax; add %eax,%edx; ret $4".to_string(),
    );
    let ind = (
        MAIN32,
        chain32("add %eax,%edx", LONG32).replace(
            "call L7;",
            "call 4f; 4: pop %esi; lea L7-4b(%esi),%esi; call *%esi;",
        ),
    );
    let c = ret_on(Config {
        t2func_icall: true,
        ..callout32()
    });
    for (body, funcs) in [stdcall, ind] {
        let want = run32(Config::default(), Mode::Interp, body, &funcs);
        let (r0, c0, i0) = (
            counted("frame returns"),
            conts(),
            counted("indirect call-outs"),
        );
        let got = run32(c, Mode::Jit, body, &funcs);
        let diff = testkit::diff(&(want, Vec::new()), &(got, Vec::new()), 0x8d5);
        assert!(diff.is_empty(), "{diff}\n{:#?}", tier2_log());
        assert!(
            counted("frame returns") > r0,
            "no inline RET: {:#?}",
            tier2_log()
        );
        if body == MAIN32 {
            assert!(conts() > c0, "no continuation entered: {:#?}", tier2_log());
            assert!(
                counted("indirect call-outs") > i0,
                "no indirect call-out: {:#?}",
                tier2_log()
            );
        }
    }
}
