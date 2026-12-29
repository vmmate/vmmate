//! Flags at an async suspend (SuspendThread, GetThreadContext) delivered at a block entry's safe
//! point after an edge into code that writes every flag before it reads one. Those flags are
//! dead there, and the translator does not write them out (elided producers, a pending FLAGS2
//! record dropped at the edge), so the state handed over may be an earlier producer's flags,
//! but it is always some producer's: never a torn record (an older record's kind in FOP over
//! the dropped record's FS1/FS2/FRES), which also overflowed FlagState::cf.

mod common;

use std::collections::BTreeSet;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::SeqCst;
use vmmate_x86::jit::{Config, SAFE_POINT, fault, smc};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Mode, interp};

const ARITH: u64 = fl::CF | fl::PF | fl::AF | fl::ZF | fl::SF | fl::OF;

static HITS: AtomicU64 = AtomicU64::new(0);
static RIP: AtomicU64 = AtomicU64::new(0);
static RFLAGS: AtomicU64 = AtomicU64::new(0);

extern "C" fn safe_point(cpu: *mut CpuState) -> u64 {
    // SAFETY: called by the run loop with the running thread's state.
    unsafe {
        (*cpu).set_pending_byte(0, 0);
        RIP.store((*cpu).rip, SeqCst);
        RFLAGS.store((*cpu).rflags(), SeqCst);
    }
    HITS.fetch_add(1, SeqCst);
    0
}

fn window(code: &[u8]) -> Window {
    let w = testkit::window();
    // SAFETY: testkit::lock held by the caller.
    unsafe {
        libc::mprotect(
            w.code as *mut libc::c_void,
            testkit::CODE_REGION,
            libc::PROT_READ | libc::PROT_WRITE,
        );
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::write_bytes((w.data + 0x100) as *mut u8, 0, 128);
    }
    w
}

fn assemble(src: &str) -> Vec<u8> {
    let o = testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n"))).unwrap();
    o.text[o.sym("p")..o.sym("e")].to_vec()
}

fn start(w: &Window, cpu: &mut CpuState) {
    cpu.rip = w.code;
    cpu.gpr[0] = 0x8000_0001;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.gpr[6] = w.data + 0x100;
    cpu.gpr[9] = 3000;
    cpu.gpr[12] = 0x1234_5678;
    cpu.gpr[13] = 7;
    cpu.gpr[15] = &raw mut cpu.pending as u64;
    cpu.mxcsr = 0x1f80;
    cpu.set_rflags(0x202);
}

/// The arithmetic flags after every instruction of a run of `code` in the interpreter, the
/// initial ones included.
fn producers(code: &[u8]) -> BTreeSet<u64> {
    let w = window(code);
    let mut cpu = Box::new(CpuState::new());
    start(&w, &mut cpu);
    let end = w.code + code.len() as u64;
    // SAFETY: window memory and cpu.pending stay live for the stepped run.
    unsafe { common::producers(&mut cpu, end) }
}

/// Runs `src` (its last pass sets the suspend request) under each lever set; the flags at the
/// one suspend must be a producer's.
fn check(srcs: &[String], levers: &[&str]) {
    check_with(srcs, levers, None);
}

/// [`check`], and with `exact` (the source's producer before the edge) the flags at the
/// suspend must be that producer's, all of them: the code there reads every flag.
fn check_with(srcs: &[String], levers: &[&str], exact: Option<&[&str]>) {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let prev = SAFE_POINT.swap(safe_point as *const () as usize, SeqCst);
    let mut bad = Vec::new();
    for (n, src) in srcs.iter().enumerate() {
        let code = assemble(src);
        let valid = producers(&code);
        let want = exact.map(|ops| flags_of(ops[n]));
        for &lv in levers {
            let w = window(&code);
            let mut cpu = Box::new(CpuState::new());
            start(&w, &mut cpu);
            HITS.store(0, SeqCst);
            let cfg = Config::default().with_levers(lv).unwrap();
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            let end = w.code + code.len() as u64;
            emu.add_exit(end);
            // SAFETY: window memory and cpu.pending.
            let ex = unsafe { emu.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(end), "{src} [{lv}]");
            assert_eq!(HITS.load(SeqCst), 1, "{src} [{lv}]: one suspend");
            let got = RFLAGS.load(SeqCst) & ARITH;
            if let Some(want) = want
                && got != want
            {
                bad.push(format!("{src} [{lv}]: live flags {got:#x}, want {want:#x}"));
            }
            if !valid.contains(&got) {
                let at = RIP.load(SeqCst) - w.code;
                bad.push(format!(
                    "{src} [{lv}] at +{at:#x}: {got:#x}, none of {valid:x?}"
                ));
            }
        }
    }
    SAFE_POINT.store(prev, SeqCst);
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The arithmetic flags of `op` alone, from the interpreter, with the registers [`start`]
/// sets.
fn flags_of(op: &str) -> u64 {
    let code = assemble(op);
    let w = window(&code);
    let mut cpu = Box::new(CpuState::new());
    start(&w, &mut cpu);
    let end = w.code + code.len() as u64;
    while cpu.rip != end {
        // SAFETY: window memory.
        unsafe { interp::step(&mut cpu) }.expect("interpreter step");
    }
    cpu.rflags() & ARITH
}

/// The pending producers FLAGS2 keeps: from memory (its operand in FS2), ADD/SUB of registers
/// (the old destination saved in FS1), LOGIC over guest registers, CMP from memory.
const OPS: [&str; 5] = [
    "add (%rsi), %eax",
    "add %edx, %eax",
    "sub %edx, %eax",
    "xor %edx, %eax",
    "cmp (%rsi), %eax",
];

/// A direct CALL whose callee writes every flag before it reads one (I386-FSCOPE): the record
/// pending across the push is dropped there, and the callee (behind the caller, so its link
/// passes the safe point) takes the suspend. `shr` leaves an older record (FOP = SHR) under
/// the pending one.
#[test]
fn dropped_record_at_a_call_is_never_torn() {
    let srcs: Vec<String> = OPS
        .iter()
        .map(|op| {
            format!(
                "jmp Ls; Lf: cmp %ebx, %ebx; ret; \
                 Ls: cmp $1, %r9d; jne Ln; movb $1, (%r15); \
                 Ln: shr $4, %r12d; {op}; call Lf; dec %r9d; jnz Ls; nop"
            )
        })
        .collect();
    check(
        &srcs,
        &[
            "every,ic,fault_flags,statemap,flags2,fscope",
            "every,ic,fault_flags,statemap,flags2,flagx,fscope",
            "every,ic,fault_flags,statemap,flags2,rmw_pend,fscope",
            "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,fscope",
        ],
    );
}

/// A loop whose back edge (JS, taken: every op here leaves 0x8000_0001) and exit both go to
/// code that writes every flag first, so the producer before it writes nothing at all.
#[test]
fn dead_flags_at_a_suspend_are_a_producers() {
    let srcs: Vec<String> = OPS
        .iter()
        .map(|op| {
            format!(
                "jmp Ls; Lt: cmp %ebx, %ebx; dec %r9d; jz Ld; \
                 Ls: cmp $1, %r9d; jne Ln; movb $1, (%r15); \
                 Ln: shr $4, %r12d; {op}; js Lt; Ld: cmp %ecx, %ecx; nop"
            )
        })
        .collect();
    check(
        &srcs,
        &[
            "every,ic,fault_flags,statemap,flags2",
            "every,ic,fault_flags,dispatch2,region,statemap,flags2,flagx",
            "every,ic,fault_flags,statemap,flags2,nzcv_carrier",
        ],
    );
}

/// A pending record replaced without being written: a later full flag writer whose own flags
/// are dead (a zero idiom, rmw_pend's INC, a CMP), then an exit that reads no flag (JRCXZ, rcx
/// = 0) into code that writes every flag first.
#[test]
fn record_replaced_by_a_dead_writer_is_never_torn() {
    let mut srcs = Vec::new();
    for op in ["add (%rsi), %eax", "add %edx, %eax", "sub %edx, %eax"] {
        for dead in [
            "xor %ebx, %ebx",
            "inc %ebx",
            "cmp %ebx, %edx",
            "sub %ebx, %ebx",
        ] {
            srcs.push(format!(
                "jmp Ls; Lt: cmp %ebx, %ebx; dec %r9d; jz Ld; \
                 Ls: cmp $1, %r9d; jne Ln; movb $1, (%r15); \
                 Ln: shr $4, %r12d; {op}; {dead}; jrcxz Lt; Ld: cmp %ecx, %ecx; nop"
            ));
        }
    }
    check(
        &srcs,
        &[
            "every,ic,fault_flags,statemap,flags2",
            "every,ic,fault_flags,statemap,flags2,flagx",
            "every,ic,fault_flags,statemap,flags2,rmw_pend",
            "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend",
        ],
    );
}

/// The same loop, but the code at the suspend reads every flag first (PUSHFQ): live flags at
/// an async suspend are exact, the producer's before the edge, under every lever set.
#[test]
fn live_flags_at_a_suspend_are_exact() {
    let srcs: Vec<String> = OPS
        .iter()
        .map(|op| {
            format!(
                "jmp Ls; Lt: pushfq; popq %rbx; cmp %ebx, %ebx; dec %r9d; jz Ld; \
                 Ls: cmp $1, %r9d; jne Ln; movb $1, (%r15); \
                 Ln: shr $4, %r12d; {op}; js Lt; Ld: cmp %ecx, %ecx; nop"
            )
        })
        .collect();
    check_with(
        &srcs,
        &[
            "every,ic,fault_flags,statemap,flags2",
            "every,ic,fault_flags,dispatch2,region,statemap,flags2,flagx",
            "every,ic,fault_flags,statemap,flags2,rmw_pend,fscope",
            "every,ic,fault_flags,statemap,flags2,nzcv_carrier",
            "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend",
        ],
        Some(&OPS),
    );
}

/// An older stored record (ADD, its operands in FS1/FS2, written for a later load's fault), then
/// a pending ADD/SUB that saves its destination into FS1 under that record's FOP, replaced bare
/// by a dead full writer (zero idiom, rmw_pend's INC), then an exit into dead code: the record at
/// the suspend must still be one instruction's complete flags.
#[test]
fn pending_save_then_bare_replace_is_never_torn() {
    let mut srcs = Vec::new();
    for op in ["add $5, %ebx", "sub $5, %ebx", "add %r13d, %ebx"] {
        for dead in ["xor %eax, %eax", "mov $-1, %ecx; inc %ecx"] {
            srcs.push(format!(
                "jmp Ls; Lt: cmp %r11d, %r11d; dec %r9d; jz Ld; \
                 Ls: cmp $1, %r9d; jne Ln; movb $1, (%r15); \
                 Ln: mov $0x7fffffff, %r12d; add $1, %r12d; mov (%rsi), %r10d; \
                 mov $0x80000003, %ebx; {op}; seto %dl; {dead}; jrcxz Lt; \
                 Ld: cmp %r11d, %r11d; nop"
            ));
        }
    }
    check(
        &srcs,
        &[
            "every,ic,fault_flags,statemap,flags2",
            "every,ic,fault_flags,statemap,flags2,flagx",
            "every,ic,fault_flags,statemap,flags2,rmw_pend",
            "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend",
        ],
    );
}

/// Review Finding 1 guard: a pending record that names FS1, bare-replaced, then `BZHI` writing a
/// live `LOGIC`/`SHR` record into `FOP` before a live exit (`pushfq`). The flags at the suspend
/// (both `CF = 0` and `CF = 1`) must equal `BZHI`'s exact flags from the interpreter.
#[test]
fn bzhi_live_flags_after_bare_replace_are_exact() {
    let cases = [
        // index = 7 < 32 -> CF = 0 (FOP = LOGIC)
        (
            "mov $7, %r13d; mov $0x12345678, %r12d; bzhi %r13d, %r12d, %edx",
            "jmp Ls; Lt: pushfq; popq %rbx; cmp %r11d, %r11d; dec %r9d; jz Ld; \
             Ls: cmp $1, %r9d; jne Ln; movb $1, (%r15); \
             Ln: mov $0x7fffffff, %r12d; add $1, %r12d; mov (%rsi), %r10d; \
             mov $0x80000003, %ebx; add $5, %ebx; seto %dl; xor %eax, %eax; \
             mov $7, %r13d; mov $0x12345678, %r12d; bzhi %r13d, %r12d, %edx; jrcxz Lt; \
             Ld: cmp %r11d, %r11d; nop",
        ),
        // index = 40 >= 32 -> CF = 1 (FOP = SHR)
        (
            "mov $40, %r13d; mov $0x12345678, %r12d; bzhi %r13d, %r12d, %edx",
            "jmp Ls; Lt: pushfq; popq %rbx; cmp %r11d, %r11d; dec %r9d; jz Ld; \
             Ls: cmp $1, %r9d; jne Ln; movb $1, (%r15); \
             Ln: mov $0x7fffffff, %r12d; add $1, %r12d; mov (%rsi), %r10d; \
             mov $0x80000003, %ebx; add $5, %ebx; seto %dl; xor %eax, %eax; \
             mov $40, %r13d; mov $0x12345678, %r12d; bzhi %r13d, %r12d, %edx; jrcxz Lt; \
             Ld: cmp %r11d, %r11d; nop",
        ),
    ];
    let ops: Vec<&str> = cases.iter().map(|c| c.0).collect();
    let srcs: Vec<String> = cases.iter().map(|c| c.1.to_string()).collect();
    check_with(
        &srcs,
        &[
            "every,ic,fault_flags,statemap,flags2",
            "every,ic,fault_flags,statemap,flags2,flagx",
            "every,ic,fault_flags,statemap,flags2,nzcv_carrier",
            "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend",
        ],
        Some(&ops),
    );
}

/// Review Finding 2: a pending save bare-replaced, followed by a register-only SSE/AVX/MMX op
/// whose fast path skips a cold `helper_inst` (`slow_tail`, `escape`, `mmx`), then a dead exit.
#[test]
fn cold_helper_fast_path_then_dead_exit_is_never_torn() {
    let ops = [
        "cvtsd2si %xmm0, %edx",
        "paddd %mm1, %mm0",
        "vroundss $0, %xmm0, %xmm0, %xmm1",
    ];
    let srcs: Vec<String> = ops
        .iter()
        .map(|op| {
            format!(
                "jmp Ls; Lt: cmp %r11d, %r11d; dec %r9d; jz Ld; \
                 Ls: cmp $1, %r9d; jne Ln; movb $1, (%r15); \
                 Ln: mov $0x7fffffff, %r12d; add $1, %r12d; mov (%rsi), %r10d; \
                 mov $0x80000003, %ebx; add $5, %ebx; seto %dl; xor %eax, %eax; \
                 {op}; jrcxz Lt; Ld: cmp %r11d, %r11d; nop"
            )
        })
        .collect();
    check(
        &srcs,
        &[
            "every,ic,fault_flags,statemap,flags2",
            "every,ic,fault_flags,statemap,flags2,flagx",
            "every,ic,fault_flags,statemap,flags2,mmxv,mmxwb",
            "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend",
        ],
    );
}

/// Review Finding 3 / C1 review 5: under `fp_exceptions = Off`, `Op::X87(FCOMIP)` has
/// `flag_rw_faults = (0, ARITH)` (`flags_dead_in = true`). `rmw_pend` tears `FOP = 8` (SAR,
/// size 0), bare-replaced by `xor %eax, %eax`, followed by `fcomip %st(1), %st(0)` on an empty
/// x87 stack so it takes `x87_tail` -> `helper_inst` -> `x87::exec` -> `c.flags.set_bits(...)`
/// (which calls `rflags()` inside the helper!). Without `x87::Tail::dead` + `helper_inst_body`'s
/// `FOP = MATERIALIZED`, `rflags()` panics on `sign_bit(0)` inside the x87 tail.
#[test]
fn x87_tail_then_dead_exit_is_never_torn() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let prev = SAFE_POINT.swap(safe_point as *const () as usize, SeqCst);

    let src = "jmp Ls; Lt: cmp %r11d, %r11d; dec %r9d; jz Ld; \
               Ls: cmp $1, %r9d; jne Ln; movb $1, (%r15); \
               Ln: mov $8, %r13d; movl $0, 4(%rsi); addl %edx, (%rsi); addl %r13d, 4(%rsi); \
               mov (%rsi), %r10d; xor %eax, %eax; fcomip %st(1), %st(0); \
               jrcxz Lt; Ld: cmp %r11d, %r11d; nop";
    let code = assemble(src);
    let valid = producers(&code);
    let mut bad = Vec::new();
    for lv in [
        "fault_flags,statemap,flags2,rmw_pend",
        "fault_flags,statemap,flags2,flagx,rmw_pend",
        "every,ic,fault_flags,statemap,flags2,rmw_pend",
        "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend",
    ] {
        let w = window(&code);
        let mut cpu = Box::new(CpuState::new());
        start(&w, &mut cpu);
        HITS.store(0, SeqCst);
        let mut cfg = Config::default().with_levers(lv).unwrap();
        cfg.fp_exceptions = vmmate_x86::fpx::Switch::Off;
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        let end = w.code + code.len() as u64;
        emu.add_exit(end);
        // SAFETY: window memory and cpu.pending.
        let ex = unsafe { emu.run(&mut cpu) };
        assert_eq!(ex, Exit::Boundary(end), "[{lv}]");
        assert_eq!(HITS.load(SeqCst), 1, "[{lv}] expected one suspend");
        let got = RFLAGS.load(SeqCst) & ARITH;
        if !valid.contains(&got) {
            bad.push(format!("[{lv}] got {got:#x}, none of {valid:x?}"));
        }
    }
    SAFE_POINT.store(prev, SeqCst);
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Review Finding 4 / C1 review 5: single-block self-loop that compiles a `loop_steady` steady
/// copy (verified via `LOOP_STEADY` counter): enters the steady copy with non-record `Pend(LOGIC)`
/// (`and %edx, %edx`), tears `FOP = 8` (`rmw_pend`) or `FS1 = 0x7fffffff` (`add`), and exits from
/// the steady copy's fall-through into dead `Ld` with `PENDING = 1`.
#[test]
fn steady_copy_with_non_record_pend_is_never_torn() {
    use std::sync::atomic::Ordering::Relaxed;
    use vmmate_x86::jit::LOOP_STEADY;
    // Pointer table at 32(%rsi): entry 1 is &cpu.pending (%r15) (arms PENDING on the final iter
    // inside the steady copy), entries 0, 2, 3 are dummy scratch.
    let srcs = vec![
        "lea 64(%rsi), %r8; mov %r8, 32(%rsi); mov %r15, 40(%rsi); \
         mov %r8, 48(%rsi); mov %r8, 56(%rsi); lea 32(%rsi), %r8; \
         mov $3, %edx; mov $1, %r9d; cmp $1, %r9d; jmp L; \
         L: mov (%r8,%rdx,8), %r14; movb $1, (%r14); \
         mov $0x7fffffff, %r12d; add $1, %r12d; mov (%rsi), %r11d; \
         lea -1(%rdx), %edx; and %edx, %edx; jnz L; \
         Ld: cmp %r11d, %r11d; nop"
            .to_string(),
        "lea 64(%rsi), %r8; mov %r8, 32(%rsi); mov %r15, 40(%rsi); \
         mov %r8, 48(%rsi); mov %r8, 56(%rsi); lea 32(%rsi), %r8; \
         mov $3, %edx; mov $8, %r13d; jmp L; \
         L: mov (%r8,%rdx,8), %r14; movb $1, (%r14); movl $0, 4(%rsi); \
         addl %edx, (%rsi); addl %r13d, 4(%rsi); mov (%rsi), %r10d; \
         lea -1(%rdx), %edx; and %edx, %edx; jnz L; \
         Ld: cmp %r11d, %r11d; nop"
            .to_string(),
    ];
    let s0 = LOOP_STEADY.load(Relaxed);
    check(
        &srcs,
        &[
            "every,ic,fault_flags,statemap,flags2,flagx,rmw_pend,loop_steady",
            "every,ic,fault_flags,statemap,flags2,flagx,rmw_pend,nzcv_carrier,loop_steady",
        ],
    );
    assert!(
        LOOP_STEADY.load(Relaxed) > s0,
        "loop_steady must compile a steady copy for this test"
    );
}

/// C1 review Finding 1: reg-only SSE op (`addss %xmm1, %xmm0`) has `may_fault=false` under
/// `fault_flags` with `fp_exceptions=Off`, so a torn `FOP` can reach it; under `MXCSR = 0x9f80`
/// (`FTZ=1, DAZ=0`), a subnormal input triggers `FPCR.IDE` -> `try_fp_trap` -> `FP_STEP`.
/// The run loop must clean dead flags on `FP_STEP` before `SAFE_POINT` / `interp::step` /
/// `FlagState::to_nzcv()`.
#[test]
fn fp_step_denormal_trap_with_torn_fop_is_never_torn() {
    use std::sync::atomic::Ordering::Relaxed;
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let prev = SAFE_POINT.swap(safe_point as *const () as usize, SeqCst);

    // Case A: rmw_pend FOP = 8 (SAR, size 0) + bare replace + denormal addss -> FP_STEP -> SAFE_POINT / to_nzcv()
    // Case B: stored FOP=SUB from previous block + FS1 tear + bare replace + denormal addss -> FP_STEP -> SAFE_POINT
    let cases: &[(&str, bool)] = &[
        (
            "movb $1, (%r15); mov $8, %r13d; movl $0, 4(%rsi); addl %edx, (%rsi); \
             addl %r13d, 4(%rsi); mov (%rsi), %r10d; xor %eax, %eax; \
             addss %xmm1, %xmm0; xor %ecx, %ecx; nop",
            true,
        ),
        (
            "mov $1, %r9d; cmp $1, %r9d; jz Ln; nop; \
             Ln: movb $1, (%r15); mov $0x7fffffff, %r12d; add $1, %r12d; \
             mov (%rsi), %r10d; mov $0x80000003, %ebx; add $5, %ebx; seto %dl; xor %eax, %eax; \
             addss %xmm1, %xmm0; xor %ecx, %ecx; nop",
            true,
        ),
    ];
    let levers = [
        "fault_flags,statemap,flags2,rmw_pend",
        "fault_flags,statemap,flags2,rmw_pend,nzcv_carrier",
        "every,ic,fault_flags,statemap,flags2,rmw_pend",
        "every,ic,fault_flags,statemap,flags2,rmw_pend,nzcv_carrier",
    ];
    let fp0 = fault::FP_TRAPS.load(Relaxed);
    let mut bad = Vec::new();
    for (src, expect_hit) in cases {
        let code = assemble(src);
        let valid = producers(&code);
        for lv in levers {
            let w = window(&code);
            let mut cpu = Box::new(CpuState::new());
            start(&w, &mut cpu);
            cpu.mxcsr = 0x9f80; // FTZ=1, DAZ=0 -> arms FPCR.IDE
            cpu.xmm[0] = [0x0000_0001, 0]; // 32-bit subnormal 1.4e-45f
            cpu.xmm[1] = [0x3f80_0000, 0]; // 1.0f
            HITS.store(0, SeqCst);
            let mut cfg = Config::default().with_levers(lv).unwrap();
            cfg.fp_exceptions = vmmate_x86::fpx::Switch::Off;
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            let end = w.code + code.len() as u64;
            emu.add_exit(end);
            // SAFETY: window memory and cpu.pending.
            let ex = unsafe { emu.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(end), "[{lv}] {src}");
            if *expect_hit {
                assert_eq!(HITS.load(SeqCst), 1, "[{lv}] expected suspend: {src}");
                let got = RFLAGS.load(SeqCst) & ARITH;
                if !valid.contains(&got) {
                    bad.push(format!(
                        "[{lv}] FP_STEP suspend got {got:#x}, none of {valid:x?} ({src})"
                    ));
                }
            }
        }
    }
    SAFE_POINT.store(prev, SeqCst);
    assert!(
        fault::FP_TRAPS.load(Relaxed) > fp0,
        "expected FP_TRAPS to increment on denormal addss"
    );
    assert!(bad.is_empty(), "{bad:#?}");
}

/// C1 review Finding 2: `nzcv_carrier,carrier_rec` WITHOUT `flags2` — `carrier_known` mutates
/// `FS1` (`eor FS1, FS1, FS2`) without updating `FOP`, leaving a torn `ADD` record (`0x45` vs
/// real `0x55`) across `carried_entry` -> elided `xor` -> unlinked dead exit `jrcxz Lc`.
#[test]
fn carrier_rec_without_flags2_unlinked_dead_exit_is_never_torn() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let prev = SAFE_POINT.swap(safe_point as *const () as usize, SeqCst);

    // Iter 1 runs entry -> Lb -> La; iter 2 links La -> Lb; iter 3 jumps directly from La's
    // carrier_known (`eor FS1, FS1, FS2`, mutating FS1 in place over FOP = ADD) into Lb's
    // carried_entry without going through Rust's carrier_save/to_nzcv; iter 3 arms PENDING = 1,
    // drops flags via elided xor, and exits via the unlinked dead slot `jrcxz Lc`.
    let src = "lea 64(%rsi), %r8; mov %r8, 32(%rsi); mov %r15, 40(%rsi); \
               mov %r8, 48(%rsi); mov %r8, 56(%rsi); lea 32(%rsi), %r8; mov $3, %r9d; \
               La: mov $0x80000001, %eax; add $0x7fffffff, %eax; jmp Lb; \
               Lb: mov (%r8,%r9,8), %r14; movb $1, (%r14); xor %edx, %edx; \
               lea -1(%r9d), %r9d; mov %r9d, %ecx; jrcxz Lc; jmp La; \
               Lc: cmp %r11d, %r11d; nop";
    let code = assemble(src);
    let valid = producers(&code);
    let mut cfg = Config::default()
        .with_levers("fault_flags,statemap,nzcv_carrier,carrier_rec")
        .unwrap();
    cfg.flags2 = false;
    cfg.thread_jumps = false;
    let w = window(&code);
    let mut cpu = Box::new(CpuState::new());
    start(&w, &mut cpu);
    HITS.store(0, SeqCst);
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    // SAFETY: window memory and cpu.pending.
    let ex = unsafe { emu.run(&mut cpu) };
    SAFE_POINT.store(prev, SeqCst);
    assert_eq!(ex, Exit::Boundary(end));
    assert_eq!(HITS.load(SeqCst), 1, "expected one suspend");
    let got = RFLAGS.load(SeqCst) & ARITH;
    assert!(
        valid.contains(&got),
        "carrier_rec without flags2 left torn flags {got:#x}, none of {valid:x?}"
    );
}

/// Unlinked forward dead exit: `PENDING = 1` is set on the very first (unlinked) pass before a
/// forward `jrcxz Lt` into dead code, exercising the cold unlinked slot stub (`EXIT_LINK`).
#[test]
fn unlinked_forward_dead_exit_is_never_torn() {
    let srcs = vec![
        "movb $1, (%r15); cmp $1, %r9d; \
         mov $0x7fffffff, %r12d; add $1, %r12d; mov (%rsi), %r10d; \
         mov $0x80000003, %ebx; add $5, %ebx; seto %dl; xor %eax, %eax; \
         jrcxz Lt; nop; \
         Lt: cmp %r11d, %r11d; nop"
            .to_string(),
    ];
    check(
        &srcs,
        &[
            "every,ic,fault_flags,statemap,flags2",
            "every,ic,fault_flags,statemap,flags2,flagx",
            "every,ic,fault_flags,statemap,flags2,rmw_pend",
            "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend",
        ],
    );
}

/// `rmw_pend` with `p.names(FOP)` (`addl %edx, (%rsi); addl %r13d, 4(%rsi)` storing `8` = SAR
/// size 0 into `FOP`), then bare-replaced by `xor %eax, %eax` before both linked and unlinked
/// dead exits: must neither panic on `sign_bit(0)` nor report a torn record.
#[test]
fn rmw_pend_fop_then_bare_replace_is_never_torn() {
    let srcs = vec![
        // Unlinked forward dead exit with FOP = 8 (SAR, size 0)
        "movb $1, (%r15); mov $8, %r13d; movl $0, 4(%rsi); \
         addl %edx, (%rsi); addl %r13d, 4(%rsi); mov (%rsi), %r10d; \
         xor %eax, %eax; jrcxz Lt; nop; \
         Lt: cmp %r11d, %r11d; nop"
            .to_string(),
        // Linked backward dead exit with FOP = 8 (SAR, size 0)
        "jmp Ls; Lt: cmp %r11d, %r11d; dec %r9d; jz Ld; \
         Ls: cmp $1, %r9d; jne Ln; movb $1, (%r15); \
         Ln: mov $8, %r13d; movl $0, 4(%rsi); \
         addl %edx, (%rsi); addl %r13d, 4(%rsi); mov (%rsi), %r10d; \
         xor %eax, %eax; jrcxz Lt; Ld: cmp %r11d, %r11d; nop"
            .to_string(),
    ];
    check(
        &srcs,
        &[
            "every,ic,fault_flags,statemap,flags2,rmw_pend",
            "every,ic,fault_flags,statemap,flags2,flagx,rmw_pend",
            "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend",
        ],
    );
}

/// Deterministic fuzz matrix: samples combinations of
/// (older stored producer) x (pending producer naming FS1/FS2/FRES/FOP) x
/// (replacing writer / intervening op: dead full writer, elided NZCV+SETcc/CMOVcc, BZHI, SSE/MMX
/// fast-path op, INC/DEC, rmw_pend memory op) x (suspend point: unlinked dead forward exit,
/// linked dead backward exit, dead self-loop back edge, dead loop exit, call to dead callee,
/// helper fallback, live exit) across 5 lever sets.
#[test]
fn producer_pairs_at_every_suspend_point_are_never_torn() {
    const OLDERS: &[&str] = &["shr $4, %r12d", "add %r13d, %r12d", "sub %r13d, %r12d"];
    const PENDS: &[&str] = &[
        "mov $0x7fffffff, %r12d; add $1, %r12d; mov (%rsi), %r10d",
        "mov $0x80000001, %r12d; sub $3, %r12d; mov (%rsi), %r10d",
        "add (%rsi), %eax; mov (%rsi), %r10d",
        "cmp (%rsi), %eax; mov (%rsi), %r10d",
        "mov $8, %r13d; movl $0, 4(%rsi); addl %edx, (%rsi); addl %r13d, 4(%rsi); mov (%rsi), %r10d",
    ];
    const REPLACERS: &[&str] = &[
        "xor %eax, %eax",
        "sub %ebx, %ebx",
        "mov $0x80000003, %ebx; add $5, %ebx; seto %dl; xor %eax, %eax",
        "mov $0x80000003, %ebx; add $5, %ebx; cmovo %r12d, %edx; xor %eax, %eax",
        "xor %eax, %eax; mov $7, %r13d; bzhi %r13d, %r12d, %edx",
        "xor %eax, %eax; cvtsd2si %xmm0, %edx",
        "xor %eax, %eax; paddd %mm1, %mm0",
        "mov $-1, %ebx; inc %ebx",
        "mov $1, %ebx; dec %ebx",
        "addl $1, 8(%rsi); xor %eax, %eax",
    ];
    const LEVERS: &[&str] = &[
        "every,ic,fault_flags,statemap,flags2",
        "every,ic,fault_flags,statemap,flags2,flagx",
        "every,ic,fault_flags,statemap,flags2,rmw_pend",
        "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend",
        "every,ic,fault_flags,statemap,flags2,flagx,rmw_pend,loop_steady",
        "every,ic,fault_flags,statemap,flags2,flagx,rmw_pend,unit,fscope",
    ];

    // Deterministic xorshift64 to pick a diverse, bounded set of (older, pend, replacer, shape).
    let mut rng: u64 = 0x574c_1028_dead_beef;
    let mut next = || -> usize {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng as usize
    };

    // 7 shapes:
    // 0: unlinked dead forward exit
    // 1: linked dead backward exit
    // 2: dead self-loop back edge (single block, no mid-loop split)
    // 3: dead loop fall-through exit (steady-eligible, PENDING armed on final iter inside loop)
    // 4: unit loop-head dead safe point (unit_exits) + fscope
    // 5: helper fallback (pcmpestrm -> helper_inst -> set_bits reads rflags!) -> dead exit
    // 6: live target (BZHI exactness check, pushfq at Lt)
    let mut specs: Vec<(String, bool, Option<&'static str>)> = Vec::new();
    for shape in 0..7 {
        let count = if shape == 6 { 12 } else { 20 };
        for k in 0..count {
            let id = specs.len();
            let older = OLDERS[(k + next()) % OLDERS.len()];
            let pend = PENDS[(k + next()) % PENDS.len()];
            let rep = REPLACERS[(k + next()) % REPLACERS.len()];
            let forced_lv = match shape {
                3 => Some("every,ic,fault_flags,statemap,flags2,flagx,rmw_pend,loop_steady"),
                4 => Some("every,ic,fault_flags,statemap,flags2,flagx,rmw_pend,unit,fscope"),
                5 => Some("every,ic,fault_flags,statemap,flags2,flagx,rmw_pend"),
                _ => None,
            };
            let src = match shape {
                0 => format!(
                    "movb $1, (%r15); {older}; {pend}; {rep}; jrcxz Lt_{id}; nop; \
                     Lt_{id}: cmp %r11d, %r11d; nop"
                ),
                1 => format!(
                    "mov $4, %r9d; jmp Ls_{id}; Lt_{id}: cmp %r11d, %r11d; dec %r9d; jz Ld_{id}; \
                     Ls_{id}: cmp $1, %r9d; jne Ln_{id}; movb $1, (%r15); \
                     Ln_{id}: {older}; {pend}; {rep}; jrcxz Lt_{id}; Ld_{id}: cmp %r11d, %r11d; nop"
                ),
                2 => format!(
                    "lea 64(%rsi), %r8; mov %r8, 32(%rsi); mov %r8, 40(%rsi); \
                     mov %r15, 48(%rsi); mov %r8, 56(%rsi); lea 32(%rsi), %r8; mov $3, %r9d; \
                     L_{id}: cmp %r11d, %r11d; mov (%r8,%r9,8), %r14; movb $1, (%r14); \
                     {older}; {pend}; {rep}; lea -1(%r9d), %r9d; test %r9d, %r9d; jnz L_{id}; \
                     cmp %r11d, %r11d; nop"
                ),
                3 => format!(
                    "lea 64(%rsi), %r8; mov %r8, 32(%rsi); mov %r15, 40(%rsi); \
                     mov %r8, 48(%rsi); mov %r8, 56(%rsi); lea 32(%rsi), %r8; mov $3, %r9d; \
                     L_{id}: mov (%r8,%r9,8), %r14; movb $1, (%r14); \
                     {older}; {pend}; {rep}; lea -1(%r9d), %r9d; test %r9d, %r9d; jnz L_{id}; \
                     cmp %r11d, %r11d; nop"
                ),
                4 => format!(
                    "lea 64(%rsi), %r8; mov %r8, 32(%rsi); mov %r8, 40(%rsi); \
                     mov %r15, 48(%rsi); mov %r8, 56(%rsi); lea 32(%rsi), %r8; \
                     mov $3, %r9d; jmp L_{id}; \
                     L_{id}: cmp %r11d, %r11d; mov (%r8,%r9,8), %r14; movb $1, (%r14); \
                     {older}; {pend}; {rep}; lea -1(%r9d), %r9d; test %r9d, %r9d; jnz L_{id}; \
                     cmp %r11d, %r11d; nop"
                ),
                5 => format!(
                    "movb $1, (%r15); {older}; {pend}; {rep}; pcmpestrm $0, %xmm1, %xmm0; \
                     jrcxz Lt_{id}; nop; \
                     Lt_{id}: cmp %r11d, %r11d; nop"
                ),
                _ => format!(
                    "mov $4, %r9d; jmp Ls_{id}; Lt_{id}: pushfq; popq %rbx; cmp %r11d, %r11d; dec %r9d; jz Ld_{id}; \
                     Ls_{id}: cmp $1, %r9d; jne Ln_{id}; movb $1, (%r15); \
                     Ln_{id}: {older}; {pend}; {rep}; mov $40, %r13d; mov $0x12345678, %r12d; \
                     bzhi %r13d, %r12d, %edx; jrcxz Lt_{id}; Ld_{id}: cmp %r11d, %r11d; nop"
                ),
            };
            specs.push((src, shape == 6, forced_lv));
        }
    }

    // Assemble all cases in one clang invocation so the whole matrix stays fast in debug builds.
    let mut asm_src = String::new();
    for (n, (s, _, _)) in specs.iter().enumerate() {
        asm_src += &format!("_p{n}:\n{}\n", s.replace("; ", "\n"));
    }
    asm_src += "_e:\n";
    let obj = testkit::assemble(&asm_src).expect("assemble fuzz matrix");
    let codes: Vec<Vec<u8>> = (0..specs.len())
        .map(|n| obj.func(&format!("p{n}")).to_vec())
        .collect();
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();
    let bzhi_want = flags_of("mov $40, %r13d; mov $0x12345678, %r12d; bzhi %r13d, %r12d, %edx");
    let prev = SAFE_POINT.swap(safe_point as *const () as usize, SeqCst);
    let mut bad = Vec::new();
    for (n, ((src, is_live, forced_lv), code)) in specs.iter().zip(codes.iter()).enumerate() {
        let valid = producers(code);
        let lv = forced_lv.unwrap_or(LEVERS[n % LEVERS.len()]);
        let w = window(code);
        let mut cpu = Box::new(CpuState::new());
        start(&w, &mut cpu);
        HITS.store(0, SeqCst);
        let cfg = Config::default().with_levers(lv).unwrap();
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        let end = w.code + code.len() as u64;
        emu.add_exit(end);
        // SAFETY: window memory and cpu.pending.
        let ex = unsafe { emu.run(&mut cpu) };
        assert_eq!(ex, Exit::Boundary(end), "case {n} [{lv}] {src}");
        assert_eq!(
            HITS.load(SeqCst),
            1,
            "case {n} [{lv}]: expected one suspend: {src}"
        );
        let got = RFLAGS.load(SeqCst) & ARITH;
        if *is_live && got != bzhi_want {
            bad.push(format!(
                "case {n} [{lv}] live BZHI: got {got:#x}, want {bzhi_want:#x} ({src})"
            ));
        }
        if !valid.contains(&got) {
            let at = RIP.load(SeqCst) - w.code;
            bad.push(format!(
                "case {n} [{lv}] at +{at:#x}: {got:#x}, none of {valid:x?} ({src})"
            ));
        }
    }
    SAFE_POINT.store(prev, SeqCst);
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Regression: `Jit::live_in_readonly` must not return early on `live != 0`
/// inside a recursive branch walk, or a child reading only parent-written flags (e.g. `jl` / `setz`
/// after `dec`) masks to 0 in the parent and hides a later read of an unwritten flag (`CF` in
/// `adc`).
#[cfg(feature = "test-hooks")]
#[test]
fn live_in_readonly_matches_live_in_across_recursive_branches() {
    use vmmate_x86::jit::SharedJit;

    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    let cases: &[(&str, &str, u64)] = &[
        (
            "jcc_child_reads_sf_of_then_cf",
            "dec %ecx; jnz Lx; xor %eax, %eax; nop; \
             Lx: jl Ly; adc %ebx, %eax; Ly: xor %edx, %edx; nop",
            fl::CF,
        ),
        (
            "jmp_child_reads_zf_then_cf",
            "dec %ecx; jmp Lx; \
             Lx: setz %al; adc %ebx, %eax; xor %edx, %edx; nop",
            fl::CF,
        ),
        (
            "call_child_reads_zf_then_cf",
            "dec %ecx; call Lx; xor %eax, %eax; nop; \
             Lx: setz %al; adc %ebx, %eax; xor %edx, %edx; ret",
            fl::CF,
        ),
    ];

    for &(name, src, want) in cases {
        let code = assemble(src);
        let w = window(&code);
        let mut cfg = Config::default().with_levers("flags_calls").unwrap();
        cfg.x64_flags_calls = true;
        // Note: `call` pushes to the stack, so keep fault_flags off for the `call` case to test
        // pure flag liveness through the followed callee (fault_flags treats `call` as reading ARITH).
        cfg.fault_flags = name != "call_child_reads_zf_then_cf";
        let sj = SharedJit::new(cfg);
        let mut jit = sj.lock();
        jit.add_exit(w.code + code.len() as u64);
        let exact = jit.test_live_in(w.code, 2);
        let ro = jit.test_live_in_readonly(w.code, 2);
        assert_eq!(exact, want, "{name}: live_in mismatch");
        assert_eq!(
            ro, exact,
            "{name}: live_in_readonly ({ro:#x}) under-reported live_in ({exact:#x})"
        );
    }
}

/// End-to-end regression through `JitThread::clean_if_dead` on `FP_STEP`:
/// `add $0xffffffff, %r12d` sets lazy `CF = 1` (while `CpuState::rflags` still has `CF = 0`), then
/// a denormal `addss` redirects with `FP_STEP` right before `dec %ecx; jnz Lx` where `Lx` starts
/// with `jl Ly` followed by `adc $0, %eax`. `clean_if_dead` must see `CF` as live and preserve it.
#[test]
fn clean_if_dead_fp_step_preserves_live_cf_across_recursive_branch() {
    use std::sync::atomic::Ordering::Relaxed;

    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    let src = "mov $1, %r12d; add $0xffffffff, %r12d; addss %xmm1, %xmm0; \
               dec %ecx; jnz Lx; xor %eax, %eax; jmp Lend; \
               Lx: jl Ly; adc $0, %eax; \
               Ly: xor %edx, %edx; Lend: nop";
    let code = assemble(src);
    let levers = [
        "fault_flags,statemap,flags2",
        "fault_flags,statemap,flags2,nzcv_carrier",
        "every,ic,fault_flags,statemap,flags2",
        "every,ic,fault_flags,statemap,flags2,nzcv_carrier",
    ];
    let fp0 = fault::FP_TRAPS.load(Relaxed);
    for lv in levers {
        let w = window(&code);
        let mut cpu = Box::new(CpuState::new());
        start(&w, &mut cpu);
        cpu.gpr[0] = 0; // EAX = 0
        cpu.gpr[1] = 2; // ECX = 2 -> dec gives 1 (ZF=0, SF=0, OF=0)
        cpu.mxcsr = 0x9f80; // FTZ=1, DAZ=0 -> arms FPCR.IDE
        cpu.xmm[0] = [0x0000_0001, 0]; // 32-bit subnormal 1.4e-45f
        cpu.xmm[1] = [0x3f80_0000, 0]; // 1.0f
        let mut cfg = Config::default().with_levers(lv).unwrap();
        cfg.fp_exceptions = vmmate_x86::fpx::Switch::Off;
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        let end = w.code + code.len() as u64;
        emu.add_exit(end);
        // SAFETY: window memory is mapped and owned under testkit::lock().
        let ex = unsafe { emu.run(&mut cpu) };
        assert_eq!(ex, Exit::Boundary(end), "[{lv}] unexpected exit");
        assert_eq!(
            cpu.gpr[0], 1,
            "[{lv}] clean_if_dead dropped live CF across FP_STEP (adc produced 0 instead of 1)"
        );
    }
    assert!(
        fault::FP_TRAPS.load(Relaxed) > fp0,
        "expected FP_TRAPS to increment on denormal addss"
    );
}
