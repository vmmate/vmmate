//! `Config::rmw_pend` places its guest result into `FOP` (`x13`). When a
//! subsequent dead-flags ALU / `INC` / `DEC` / elided compare / dead `CALL` drops the pending
//! `FLAGS2` record — or a 2-step live ALU replaces `self.f2` with a non-`FOP`-naming record —
//! without rewriting `FOP`, exiting the block without resetting `FOP` to `MATERIALIZED` (`0`)
//! leaks guest data in `FOP`.
//!
//! - Debug builds panic in `FlagState::rflags()` / `FlagState::to_nzcv()` (`flags.rs:171` /
//!   `sign_bit(0)` on `FOP = 8`).
//! - Release builds fabricate bogus `CF/PF/AF/ZF/SF/OF` at safe points / suspend / i386
//!   `nzcv_carrier` exits.
//!
//! Own test binary because `SAFE_POINT` and guest fault handlers are process-wide.

use std::sync::Mutex;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::flags::{self, FlagState};
use vmmate_x86::jit::{self, Config, JitThread, SAFE_POINT, SharedJit, fault};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Object};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

fn assemble(body: &str) -> Object {
    let mut src = String::from("_p:\n");
    for line in body.split(';') {
        src.push_str(line.trim());
        src.push('\n');
    }
    src.push_str("_e:\n");
    testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble failed: {e}\nsrc:\n{src}"))
}

fn assemble32(body: &str) -> Object {
    let mut src = String::from(".code32\n_p:\n");
    for line in body.split(';') {
        src.push_str(line.trim());
        src.push('\n');
    }
    src.push_str("_e:\n");
    testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble32 failed: {e}\nsrc:\n{src}"))
}

fn map_code_in(w: testkit::Window, code: &[u8]) -> u64 {
    let base = w.code;
    // SAFETY: `w.code` is an RWX guest window owned by `testkit::lock()`.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len());
    }
    base
}

fn map_code(code: &[u8]) -> u64 {
    map_code_in(testkit::window(), code)
}

fn base_cfg(carrier: bool) -> Config {
    let mut cfg = Config::default()
        .with_levers("every,ic,fault_flags,statemap,flags2,flagx,rmw_pend")
        .expect("levers");
    cfg.nzcv_carrier = carrier && jit::has_flagm();
    cfg
}

/// Shared guest helper ported from B3's `run_fop_dirty_dropped_rmw_pend`:
/// `rmw_pend` writes `8` (`kind = SAR`, `size = 0`) into `FOP` (`x13`), a may-fault load keeps
/// flags live across the RMW, then a dead-flags `xor %eax, %eax` drops `f2` without rewriting
/// `FOP`. `_dead_exit` is `.skip 0x21000` away so jump threading (`WIDE_PAGES/2 = 32`) does not
/// merge it and `jit.live_in(_dead_exit, 2) == 0`.
fn run_dropped_rmw_pend_jmp(direct_exit: bool) {
    let o = if direct_exit {
        assemble(
            "cmp $0, %ecx; \
             je 2f; \
             add $1, %edx; \
             jmp _dead_exit; \
             2: \
             add %esi, %edi; \
             add %eax, (%rbx); \
             mov (%r8), %r9d; \
             xor %eax, %eax; \
             jmp _dead_exit; \
             .skip 0x21000; \
             .globl _dead_exit; _dead_exit: \
             xor %r11d, %r11d; \
             ret",
        )
    } else {
        assemble(
            "cmp $0, %ecx; \
             je 2f; \
             add $1, %edx; \
             jmp 3f; \
             2: \
             add %esi, %edi; \
             add %eax, (%rbx); \
             mov (%r8), %r9d; \
             xor %eax, %eax; \
             jmp 3f; \
             3: \
             xor %r10d, %r10d; \
             jmp _dead_exit; \
             .skip 0x21000; \
             .globl _dead_exit; _dead_exit: \
             xor %r11d, %r11d; \
             ret",
        )
    };
    let p0 = o.sym("p");
    let code = &o.text[p0..o.sym("e")];
    let entry = map_code(code);
    let done = entry + 0x24000;

    let cfg = base_cfg(true);
    let mut mem_rbx = 0u64;
    let mem_r8 = 0x1234_5678u64;
    let mut st = [0u64; 64];
    st[48] = done;

    let mut cpu = CpuState::new();
    cpu.rip = entry;
    cpu.gpr[0] = 8; // eax = 8 -> `*rbx + eax = 8` into FOP (`kind = SAR`, `size = 0`)
    cpu.gpr[1] = 0; // ecx = 0 -> take arm 2
    cpu.gpr[3] = &raw mut mem_rbx as u64;
    cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 48;
    cpu.gpr[6] = 3; // esi
    cpu.gpr[7] = 4; // edi
    cpu.gpr[8] = &raw const mem_r8 as u64;

    let mut j = Emulator::with_config(Mode::Jit, cfg);
    j.add_exit(done);
    // SAFETY: mapped guest code, stack, and live memory operands (`mem_rbx`, `mem_r8`).
    let ex = unsafe { j.run(&mut cpu) };
    assert_eq!(ex, Exit::Boundary(done));
    assert_eq!(mem_rbx, 8);
    assert_eq!(cpu.gpr[0], 0);
    assert_eq!(cpu.gpr[7], 7);
    assert_eq!(cpu.gpr[9], 0x1234_5678);
    assert_eq!(cpu.gpr[11], 0);
    let _ = cpu.flags.rflags();
}

/// Port of `c2_fop_dirty_dropped_rmw_pend_main_baseline` (NON-ignored fail-first test on main).
#[test]
fn c2_fop_dirty_dropped_rmw_pend_main_baseline() {
    let _lock = testkit::lock();
    fault::install_guest_faults();
    run_dropped_rmw_pend_jmp(false);
    run_dropped_rmw_pend_jmp(true);
}

/// Every drop-without-clear site listed in `main-fop-dirty-bug.md` §3 on a plain dead `Jmp` exit
/// (plus 2-step live-f2 replacement into dead `Jmp`), under `nzcv_carrier = true` so the run
/// loop's `FlagState::to_nzcv()` panics immediately if `FOP` leaks guest value `8`.
#[test]
fn fop_dirty_all_drop_sites_plain_jmp() {
    let _lock = testkit::lock();
    fault::install_guest_faults();

    let cases: &[(&str, &str)] = &[
        // 1. Zero idiom 32/64-bit (`live == 0`)
        (
            "zero_idiom_32",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %eax, %eax; jmp _dead_exit",
        ),
        // 2. Zero idiom 8-bit (`live == 0`, `zero_idiom`)
        (
            "zero_idiom_8",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %al, %al; jmp _dead_exit",
        ),
        // 3. Narrow dead-flags immediate ALU (`live == 0`, `narrow_fast`)
        (
            "narrow_fast_imm",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; or $1, %al; jmp _dead_exit",
        ),
        // 4. Narrow dead-flags AH..BH register ALU (`live == 0`, `narrow_fast`)
        (
            "narrow_fast_high8",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; add %ah, %al; jmp _dead_exit",
        ),
        // 5. Dead CMP/TEST (`!writes && live == 0`)
        (
            "dead_cmp",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; cmp %ecx, %edx; jmp _dead_exit",
        ),
        // 6. General dead-flags ALU (`set_flags_body` `live == 0`)
        (
            "general_dead_alu",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; add %ecx, %edx; jmp _dead_exit",
        ),
        // 7. Dead INC/DEC after 2-step replacement (`f2_keeps` lets `inc` through when `!p.names(FOP)`)
        (
            "dead_inc_two_step",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; add %eax, %edx; mov (%r8), %r9d; inc %ecx; jmp _dead_exit",
        ),
        // 8. 2-step live `f2` replacement directly into dead `Jmp` (no drop site; `f2_exit` sees `!p.names(FOP)`)
        (
            "two_step_live_f2_dead_jmp",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; add %eax, %edx; mov (%r8), %r9d; jmp _dead_exit",
        ),
    ];

    let mut cfg = base_cfg(true);
    cfg.zero_idiom = true;
    cfg.narrow_fast = true;

    let mut errs = Vec::new();
    for &(name, body) in cases {
        let src =
            format!("{body}; .skip 0x21000; .globl _dead_exit; _dead_exit: xor %r11d, %r11d; ret");
        let o = assemble(&src);
        let p0 = o.sym("p");
        let code = &o.text[p0..o.sym("e")];
        let entry = map_code(code);
        let done = entry + 0x24000;

        let mut mem_rbx = 0u64;
        let mem_r8 = 0x1234_5678u64;
        let mut st = [0u64; 64];
        st[48] = done;

        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[0] = 8;
        cpu.gpr[1] = 5;
        cpu.gpr[2] = 6;
        cpu.gpr[3] = &raw mut mem_rbx as u64;
        cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 48;
        cpu.gpr[6] = 3;
        cpu.gpr[7] = 4;
        cpu.gpr[8] = &raw const mem_r8 as u64;

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut j = Emulator::with_config(Mode::Jit, cfg);
            j.add_exit(done);
            // SAFETY: mapped guest code, stack, and live memory operands.
            let ex = unsafe { j.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(done), "{name}: exit");
            let _ = cpu.flags.rflags();
        }));
        if res.is_err() {
            errs.push(format!(
                "{name}: panicked (dirty FOP leaked across dead Jmp)"
            ));
        }
    }
    assert!(errs.is_empty(), "drop-site failures:\n{}", errs.join("\n"));
}

/// Dead `Ret`, `CallInd`, and `Call` (`FSCOPE_CALL` and `!x64_flags_calls`) exits after a dirty
/// `rmw_pend` op.
///
/// Note on `Op::JmpInd`: on `main`, `translate.rs:2479` assigns `live_out = fl::ARITH` to
/// `Op::JmpInd`, so a dead-flags ALU op right before `Op::JmpInd` is unreachable on `main` (it is
/// live and canonicalised by `f2_canon()` before `Op::JmpInd`). `Op::CallInd`, `Op::Call`, and
/// `Op::Ret` DO reach dead exits on `main` and are tested here.
#[test]
fn fop_dirty_ret_call_and_callind_exits() {
    let _lock = testkit::lock();
    fault::install_guest_faults();

    let mut errs = Vec::new();

    // 1. Dead `Op::Ret` (`x64_flags_calls = false` -> `live_out == 0` at Ret)
    {
        let o = assemble(
            "add %esi, %edi; \
             add %eax, (%rbx); \
             mov (%r8), %r9d; \
             xor %eax, %eax; \
             ret; \
             .skip 0x21000; \
             .globl _dead_exit; _dead_exit: \
             xor %r11d, %r11d; \
             ret",
        );
        let p0 = o.sym("p");
        let code = &o.text[p0..o.sym("e")];
        let entry = map_code(code);
        let dead_exit = entry + (o.sym("dead_exit") - p0) as u64;
        let done = entry + 0x24000;

        let mut cfg = base_cfg(true);
        cfg.x64_flags_calls = false;

        let mut mem_rbx = 0u64;
        let mem_r8 = 0x1234_5678u64;
        let mut st = [0u64; 64];
        st[47] = dead_exit;
        st[48] = done;

        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[0] = 8;
        cpu.gpr[3] = &raw mut mem_rbx as u64;
        cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 47;
        cpu.gpr[6] = 3;
        cpu.gpr[7] = 4;
        cpu.gpr[8] = &raw const mem_r8 as u64;

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut j = Emulator::with_config(Mode::Jit, cfg);
            j.add_exit(done);
            // SAFETY: mapped code, stack, and memory operands.
            let ex = unsafe { j.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(done));
            let _ = cpu.flags.rflags();
        }));
        if res.is_err() {
            errs.push("dead_ret: panicked (dirty FOP leaked across Op::Ret)".to_string());
        }
    }

    // 2. Dead `Op::CallInd` (`x64_flags_calls = false` -> `live_out == 0` at CallInd)
    {
        let o = assemble(
            "add %esi, %edi; \
             add %eax, (%rbx); \
             mov (%r8), %r9d; \
             xor %eax, %eax; \
             call *%r12; \
             ret; \
             .skip 0x21000; \
             .globl _dead_callee; _dead_callee: \
             xor %r11d, %r11d; \
             ret",
        );
        let p0 = o.sym("p");
        let code = &o.text[p0..o.sym("e")];
        let entry = map_code(code);
        let dead_callee = entry + (o.sym("dead_callee") - p0) as u64;
        let done = entry + 0x24000;

        let mut cfg = base_cfg(true);
        cfg.x64_flags_calls = false;

        let mut mem_rbx = 0u64;
        let mem_r8 = 0x1234_5678u64;
        let mut st = [0u64; 64];
        st[48] = done;

        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[0] = 8;
        cpu.gpr[3] = &raw mut mem_rbx as u64;
        cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 48;
        cpu.gpr[6] = 3;
        cpu.gpr[7] = 4;
        cpu.gpr[8] = &raw const mem_r8 as u64;
        cpu.gpr[12] = dead_callee;

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut j = Emulator::with_config(Mode::Jit, cfg);
            j.add_exit(done);
            // SAFETY: mapped code, stack, and memory operands.
            let ex = unsafe { j.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(done));
            let _ = cpu.flags.rflags();
        }));
        if res.is_err() {
            errs.push("dead_callind: panicked (dirty FOP leaked across Op::CallInd)".to_string());
        }
    }

    // 3. Direct `Op::Call` with `FSCOPE_CALL` (drops 1-step `rmw_pend` directly at `Op::Call`)
    {
        let o = assemble(
            "add %esi, %edi; \
             add %eax, (%rbx); \
             mov (%r8), %r9d; \
             call _dead_callee; \
             ret; \
             .skip 0x21000; \
             .globl _dead_callee; _dead_callee: \
             xor %r11d, %r11d; \
             ret",
        );
        let p0 = o.sym("p");
        let code = &o.text[p0..o.sym("e")];
        let entry = map_code(code);
        let done = entry + 0x24000;

        let mut cfg = base_cfg(true);
        cfg.fscope = jit::FSCOPE_ALL;

        let mut mem_rbx = 0u64;
        let mem_r8 = 0x1234_5678u64;
        let mut st = [0u64; 64];
        st[48] = done;

        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[0] = 8;
        cpu.gpr[3] = &raw mut mem_rbx as u64;
        cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 48;
        cpu.gpr[6] = 3;
        cpu.gpr[7] = 4;
        cpu.gpr[8] = &raw const mem_r8 as u64;

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut j = Emulator::with_config(Mode::Jit, cfg);
            j.add_exit(done);
            // SAFETY: mapped code, stack, and memory operands.
            let ex = unsafe { j.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(done));
            let _ = cpu.flags.rflags();
        }));
        if res.is_err() {
            errs.push("fscope_call: panicked (dirty FOP leaked across Op::Call)".to_string());
        }
    }

    // 4. Plain direct `Op::Call` (`fscope = 0`) after dead `xor %eax, %eax` into dead callee
    {
        let o = assemble(
            "add %esi, %edi; \
             add %eax, (%rbx); \
             mov (%r8), %r9d; \
             xor %eax, %eax; \
             call _dead_callee; \
             ret; \
             .skip 0x21000; \
             .globl _dead_callee; _dead_callee: \
             xor %r11d, %r11d; \
             ret",
        );
        let p0 = o.sym("p");
        let code = &o.text[p0..o.sym("e")];
        let entry = map_code(code);
        let done = entry + 0x24000;

        let mut cfg = base_cfg(true);
        cfg.fscope = 0;
        cfg.call_cont = false;

        let mut mem_rbx = 0u64;
        let mem_r8 = 0x1234_5678u64;
        let mut st = [0u64; 64];
        st[48] = done;

        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[0] = 8;
        cpu.gpr[3] = &raw mut mem_rbx as u64;
        cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 48;
        cpu.gpr[6] = 3;
        cpu.gpr[7] = 4;
        cpu.gpr[8] = &raw const mem_r8 as u64;

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut j = Emulator::with_config(Mode::Jit, cfg);
            j.add_exit(done);
            // SAFETY: mapped code, stack, and memory operands.
            let ex = unsafe { j.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(done));
            let _ = cpu.flags.rflags();
        }));
        if res.is_err() {
            errs.push(
                "plain_call_after_drop: panicked (dirty FOP leaked across Op::Call)".to_string(),
            );
        }
    }

    assert!(errs.is_empty(), "ret/call failures:\n{}", errs.join("\n"));
}

/// Non-`jcc_sink` `Op::Jcc` dead exits:
/// - elided 32-bit `cmp` (`set_flags_body` `self.elide`) with both targets dead;
/// - elided 8-bit `cmp` (`translate.rs:12506`) with both targets dead;
/// - one-dead `Jcc` where `next` is live and `taken` is dead with `p2.names(FOP)`
///   (`translate.rs:13607-13616`);
/// - one-dead `Jcc` where `next` is dead and `taken` is live with 2-step `f2`.
#[test]
fn fop_dirty_non_jcc_sink_jcc() {
    let _lock = testkit::lock();
    fault::install_guest_faults();

    let cases: &[(&str, &str, u64, bool)] = &[
        // Both targets dead, elided 32-bit `cmp` -> `set_flags_body` returns without writing FOP
        (
            "elided_cmp32_both_dead",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; cmp %ecx, %edx; jz _dead_taken; \
             xor %r10d, %r10d; ret; .skip 0x21000; .globl _dead_taken; _dead_taken: xor %r11d, %r11d; ret",
            8,
            false,
        ),
        // Both targets dead, elided 8-bit `cmp` -> line 12506 early return without writing FOP
        (
            "elided_cmp8_both_dead",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; cmp $8, %al; jz _dead_taken; \
             xor %r10d, %r10d; ret; .skip 0x21000; .globl _dead_taken; _dead_taken: xor %r11d, %r11d; ret",
            8,
            false,
        ),
        // `next` live (`setz %dl`), `taken` dead, 1-step `p2.names(FOP)`, block-ending Jcc (`fallsb=false`):
        // hits `translate.rs:13607-13616` which skipped `f2_exit` on the dead taken edge!
        (
            "non_sink_fall_live_taken_dead_1step",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; jnz _dead_taken; \
             setz %dl; ret; .skip 0x21000; .globl _dead_taken; _dead_taken: xor %r11d, %r11d; ret",
            8,
            false,
        ),
        // `next` dead, `taken` live, 2-step `f2` (`!p2.names(FOP)`), block-ending Jcc (`fallsb=false`):
        // hits `translate.rs:13629` where `f2_exit` on dead fall-through skipped FOP clear!
        (
            "non_sink_fall_dead_taken_live_2step",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; add %eax, %edx; jz _live_taken; \
             xor %r10d, %r10d; ret; .skip 0x21000; .globl _live_taken; _live_taken: setz %cl; ret",
            8,
            false,
        ),
        // `fallsb_fork_jcc` (`fallsb=true`): mid-block Jcc with 2-step `f2` taking dead `_dead_taken`
        // (hits `translate.rs:13393` where `f2_exit` skipped FOP clear!)
        (
            "fallsb_fork_taken_dead_2step",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; add %eax, %edx; jnz _dead_taken; \
             setz %cl; ret; .skip 0x21000; .globl _dead_taken; _dead_taken: xor %r11d, %r11d; ret",
            8,
            true,
        ),
    ];

    let mut errs = Vec::new();
    for &(name, src, eax, use_fallsb) in cases {
        let mut cfg = base_cfg(true);
        cfg.jcc_sink = false;
        cfg.v8_codegen = false;
        cfg.xlate_jcc = use_fallsb;
        cfg.nzcv_into_jcc = use_fallsb;
        cfg.fallsb = use_fallsb;
        cfg.fallsb_f2 = use_fallsb;
        let o = assemble(src);
        let p0 = o.sym("p");
        let code = &o.text[p0..o.sym("e")];
        let entry = map_code(code);
        let done = entry + 0x24000;

        let mut mem_rbx = 0u64;
        let mem_r8 = 0x1234_5678u64;
        let mut st = [0u64; 64];
        st[48] = done;

        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[0] = eax;
        cpu.gpr[1] = 5;
        cpu.gpr[2] = 5;
        cpu.gpr[3] = &raw mut mem_rbx as u64;
        cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 48;
        cpu.gpr[6] = 3;
        cpu.gpr[7] = 4;
        cpu.gpr[8] = &raw const mem_r8 as u64;

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut j = Emulator::with_config(Mode::Jit, cfg);
            j.add_exit(done);
            // SAFETY: mapped guest code, stack, and live memory operands.
            let ex = unsafe { j.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(done), "{name}: exit");
            let _ = cpu.flags.rflags();
        }));
        if res.is_err() {
            errs.push(format!(
                "{name}: panicked (dirty FOP leaked across non-jcc_sink Jcc)"
            ));
        }
    }
    assert!(
        errs.is_empty(),
        "non-jcc_sink failures:\n{}",
        errs.join("\n")
    );
}

static SEEN_FLAGS: Mutex<Option<FlagState>> = Mutex::new(None);
static SEEN_HITS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn capture_flags(cpu: *mut CpuState) -> u64 {
    // SAFETY: `cpu` is the live thread's `CpuState` passed by the safe-point hook.
    let c = unsafe { &mut *cpu };
    c.set_pending_byte(0, 0);
    SEEN_HITS.fetch_add(1, SeqCst);
    *SEEN_FLAGS.lock().unwrap_or_else(|e| e.into_inner()) = Some(c.flags);
    0
}

struct SafePointGuard;
impl Drop for SafePointGuard {
    fn drop(&mut self) {
        SAFE_POINT.store(0, SeqCst);
    }
}

/// Run a safe-point capture test (`nzcv_carrier = false`, `movb $1, (%r11)` triggers `SAFE_POINT`
/// at the target block's entry) and return the captured `FlagState`.
fn run_safepoint_capture(src: &str, cfg: Config, eax: u64, ecx: u64, edx: u64) -> FlagState {
    let o = assemble(src);
    let p0 = o.sym("p");
    let code = &o.text[p0..o.sym("e")];
    let entry = map_code(code);
    let done = entry + 0x24000;

    *SEEN_FLAGS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    SEEN_HITS.store(0, SeqCst);

    let mut mem_rbx = 0u64;
    let mem_r8 = 0x1234_5678u64;
    let mut st = [0u64; 64];
    st[48] = done;

    let j = SharedJit::new(cfg);
    j.lock().add_exit(done);
    let mut th = JitThread::new(j);

    let mut cpu = Box::new(CpuState::new());
    cpu.rip = entry;
    cpu.flags.rflags = 0x202;
    cpu.gpr[0] = eax;
    cpu.gpr[1] = ecx;
    cpu.gpr[2] = edx;
    cpu.gpr[3] = &raw mut mem_rbx as u64;
    cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 48;
    cpu.gpr[6] = 3;
    cpu.gpr[7] = 4;
    cpu.gpr[8] = &raw const mem_r8 as u64;
    cpu.gpr[11] = (&raw mut cpu.pending) as u64;

    // SAFETY: mapped guest code, stack, memory operands, and `r11` pointing at `cpu.pending`.
    let ex = unsafe { th.run(&mut cpu) };
    assert_eq!(ex, Exit::Boundary(done));
    assert!(SEEN_HITS.load(SeqCst) > 0, "safe point did not fire");
    SEEN_FLAGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .expect("captured flags")
}

/// Mirrors `jit::levers_forced(cfg).carrier_on()` so assertions know whether
/// `VMMATE_X86_LEVERS_FORCE` activates `nzcv_carrier` on a `cfg` built with `nzcv_carrier = false`.
fn effective_carrier(mut cfg: Config) -> bool {
    if let Ok(v) = std::env::var("VMMATE_X86_LEVERS_FORCE")
        && let Some(c) = cfg.with_levers(&v)
    {
        cfg = c;
    }
    cfg.nzcv_carrier && jit::has_flagm()
}

/// True iff `op` is a valid lazy-flag encoding (`MATERIALIZED`, `NZCV_OP`, or kind `1..=10` with
/// operand size in `{1, 2, 4, 8}`). Rejects stale guest data such as `0x008` (`SAR`, size `0`).
fn is_valid_flag_op(op: u64) -> bool {
    if op == flags::MATERIALIZED || op == flags::NZCV_OP {
        return true;
    }
    let kind = op & 0xff;
    let size = op >> 8;
    (1..=10).contains(&kind) && matches!(size, 1 | 2 | 4 | 8)
}

/// `Config::jcc_sink` (both edges dead and one edge dead) after a dirty `rmw_pend` + dropped `f2`
/// (including `elide`d compare where `p2` is `None`, bypassing `jcc_sink`'s `if let Some(p_rec) = p2`!).
#[test]
fn fop_dirty_jcc_sink_paths() {
    let _lock = testkit::lock();
    fault::install_guest_faults();
    let _sp = SafePointGuard;
    SAFE_POINT.store(capture_flags as *const () as usize, SeqCst);

    let mut cfg = base_cfg(false);
    cfg.jcc_sink = true;
    cfg.v8_codegen = false;
    let carrier = effective_carrier(cfg);

    let cases: &[(&str, &str, u64, u64, bool)] = &[
        // Elided compare (`p2 == None`) with `jcc_sink = true`, both edges dead:
        // `jcc_sink`'s `if let Some(p_rec) = p2` does NOT enter, so `139be19ffe` missed this!
        (
            "jcc_sink_elided_both_dead",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; movb $1, (%r11); \
             cmp %ecx, %edx; jz _dead_taken; xor %r10d, %r10d; ret; \
             .skip 0x21000; .globl _dead_taken; _dead_taken: xor %r12d, %r12d; ret",
            5,
            5,
            true,
        ),
        // Dropped `xor` -> live `cmp` (`p2 = Some`) -> `jcc_sink` both dead
        (
            "jcc_sink_after_drop_both_dead",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %eax, %eax; \
             cmp %ecx, %edx; movb $1, (%r11); jz _dead_taken; xor %r10d, %r10d; ret; \
             .skip 0x21000; .globl _dead_taken; _dead_taken: xor %r12d, %r12d; ret",
            5,
            5,
            false,
        ),
        // Dropped `xor` -> live `cmp` -> `jcc_sink` Layout (a): fall dead, taken live
        (
            "jcc_sink_after_drop_layout_a_dead_fall",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %eax, %eax; \
             cmp %ecx, %edx; movb $1, (%r11); jz _live_taken; xor %r10d, %r10d; ret; \
             .skip 0x21000; .globl _live_taken; _live_taken: setz %cl; ret",
            5,
            6,
            false,
        ),
        // Dropped `xor` -> live `cmp` -> `jcc_sink` Layout (b): taken dead, fall live
        (
            "jcc_sink_after_drop_layout_b_dead_taken",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %eax, %eax; \
             cmp %ecx, %edx; movb $1, (%r11); jnz _dead_taken; setz %cl; ret; \
             .skip 0x21000; .globl _dead_taken; _dead_taken: xor %r12d, %r12d; ret",
            5,
            6,
            false,
        ),
    ];

    let mut errs = Vec::new();
    for &(name, src, ecx, edx, elided) in cases {
        let saved = run_safepoint_capture(src, cfg, 8, ecx, edx);
        let Ok(rf) = std::panic::catch_unwind(|| saved.rflags()) else {
            errs.push(format!(
                "{name}: FlagState::rflags() panicked on FOP={:#x}",
                saved.op
            ));
            continue;
        };
        if !is_valid_flag_op(saved.op) {
            errs.push(format!("{name}: invalid FOP={:#x}", saved.op));
            continue;
        }
        if !carrier || elided {
            if saved.op != flags::MATERIALIZED {
                errs.push(format!(
                    "{name}: expected MATERIALIZED (0) in FOP at dead exit, got {:#x}",
                    saved.op
                ));
            }
        } else {
            // Under forced `nzcv_carrier`, `jcc_sink_jcc` (`!self.carrier`) is off, so `xlate_jcc`
            // canonicalises `cmp %ecx, %edx` (`SUB`, size 4 -> `0x402`) before `jcc`; on an
            // unlinked dead-target cold stub (`EXIT_CODE_DEAD`), the run loop resets
            // `FOP = MATERIALIZED (0)`. Both are valid; stale `0x008` is rejected.
            let sub4 = flags::SUB | (4 << 8);
            if saved.op == flags::SUB | (4 << 8) {
                let mut exp = FlagState::new();
                exp.set(
                    flags::SUB,
                    4,
                    (edx as u32).wrapping_sub(ecx as u32) as u64,
                    edx as u32 as u64,
                    ecx as u32 as u64,
                );
                if (rf & fl::ARITH) != (exp.rflags() & fl::ARITH) {
                    errs.push(format!(
                        "{name}: SUB/4 rflags {:#x} != expected cmp flags {:#x}",
                        rf & fl::ARITH,
                        exp.rflags() & fl::ARITH
                    ));
                }
            } else if saved.op != flags::MATERIALIZED {
                errs.push(format!(
                    "{name}: expected MATERIALIZED (0) or SUB/4 ({sub4:#x}) under forced \
                     nzcv_carrier, got {:#x}",
                    saved.op
                ));
            }
        }
    }
    assert!(errs.is_empty(), "jcc_sink failures:\n{}", errs.join("\n"));
}

/// `Config::v8_codegen` (S3.2 Case A, S3.2 Case B, S3.3 fused TBZ) after dirty `rmw_pend` and
/// after a dead-flags drop (`xor %ecx, %ecx`).
#[test]
fn fop_dirty_v8_codegen_paths() {
    let _lock = testkit::lock();
    fault::install_guest_faults();
    let _sp = SafePointGuard;
    SAFE_POINT.store(capture_flags as *const () as usize, SeqCst);

    let mut cfg = base_cfg(false);
    cfg.jcc_sink = true;
    cfg.v8_codegen = true;
    let carrier = effective_carrier(cfg);

    let cases: &[(&str, &str, bool)] = &[
        // S3.3 fused TBZ after dead `xor` drop
        (
            "v8_s3_3_after_drop",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %ecx, %ecx; \
             movb $1, (%r11); test $1, %al; jnz _dead_taken; xor %r10d, %r10d; ret; \
             .skip 0x21000; .globl _dead_taken; _dead_taken: xor %r12d, %r12d; ret",
            true,
        ),
        // S3.2 Case A (elided `test $1, %al; setz %dl`) after dead `xor` drop
        (
            "v8_s3_2_case_a_after_drop",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %ecx, %ecx; \
             movb $1, (%r11); test $1, %al; setz %dl; jnz _dead_taken; xor %r10d, %r10d; ret; \
             .skip 0x21000; .globl _dead_taken; _dead_taken: xor %r12d, %r12d; ret",
            false,
        ),
        // S3.2 Case B (FLAGX pending `test $1, %al`) after dead `xor` drop
        (
            "v8_s3_2_case_b_after_drop",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %ecx, %ecx; \
             test $1, %al; movb $1, (%r11); jnz _live_taken; xor %r10d, %r10d; ret; \
             .skip 0x21000; .globl _live_taken; _live_taken: setz %dl; ret",
            false,
        ),
    ];

    let mut errs = Vec::new();
    for &(name, src, elided) in cases {
        let saved = run_safepoint_capture(src, cfg, 8, 5, 5);
        let Ok(rf) = std::panic::catch_unwind(|| saved.rflags()) else {
            errs.push(format!(
                "{name}: FlagState::rflags() panicked on FOP={:#x}",
                saved.op
            ));
            continue;
        };
        if !is_valid_flag_op(saved.op) {
            errs.push(format!("{name}: invalid FOP={:#x}", saved.op));
            continue;
        }
        if !carrier || elided {
            if saved.op != flags::MATERIALIZED {
                errs.push(format!(
                    "{name}: expected MATERIALIZED (0) in FOP at dead exit, got {:#x}",
                    saved.op
                ));
            }
        } else {
            // Under forced `nzcv_carrier`, S3.2 (`!self.carrier`) and `jcc_sink_jcc` are off, so
            // `xlate_jcc` canonicalises `test $1, %al` (`LOGIC`, size 1 -> `0x103`, `8 & 1 == 0`);
            // on an unlinked dead-target cold stub (`EXIT_CODE_DEAD`), the run loop
            // resets `FOP = MATERIALIZED (0)`. Both are valid; stale `0x008` is rejected.
            let logic1 = flags::LOGIC | (1 << 8);
            if saved.op == logic1 {
                if (rf & fl::ARITH) != (fl::ZF | fl::PF) {
                    errs.push(format!(
                        "{name}: LOGIC/1 rflags {:#x} != expected test($1, 8) flags {:#x}",
                        rf & fl::ARITH,
                        fl::ZF | fl::PF
                    ));
                }
            } else if saved.op != flags::MATERIALIZED {
                errs.push(format!(
                    "{name}: expected MATERIALIZED (0) or LOGIC/1 ({logic1:#x}) under forced \
                     nzcv_carrier, got {:#x}",
                    saved.op
                ));
            }
        }
    }
    assert!(errs.is_empty(), "v8_codegen failures:\n{}", errs.join("\n"));
}

/// i386 `nzcv_carrier` (32-bit guest, `Config::bits32 = true`, `Config::nzcv_carrier = true`):
/// 1. Unconditionally verifies `bits32 = true, nzcv_carrier = true` codegen via `SharedJit` +
///    `jit::test_translate_code` (so `Jit::live_in` tracks the code page and runs even on
///    unentitled macOS where `testkit::skip_i386()` skips `window32()`): a 4-instruction block
///    whose `rmw_pend` dirties `FOP` (`x13`) and whose dead `xor %eax, %eax` drops `f2` before
///    falling through to `xor %ecx, %ecx` must emit `movz x13, #0` (`0xd280_000d`), whereas the
///    clean control block (where `rmw_pend` picks `FRES`) emits zero.
/// 2. When `window32()` is available (Linux or entitled macOS), executes the full 32-bit guest
///    across `jmp _dead_exit` through the run loop's `FlagState::to_nzcv()`.
#[test]
fn fop_dirty_i386_nzcv_carrier() {
    let _lock = testkit::lock();
    fault::install_guest_faults();

    // `movz x13, #0` (FOP = MATERIALIZED).
    const MOVZ_FOP_MATERIALIZED: u32 = 0xd280_000d;
    let mut cfg32 = base_cfg(true);
    cfg32.bits32 = true;
    cfg32.max_block_insts = 4;
    cfg32.max_block_insts_simd = 0;

    let translate32 = |body: &str| -> Vec<u32> {
        let o = assemble32(body);
        let code = &o.text[o.sym("p")..o.sym("e")];
        let entry = map_code(code);
        let sj = SharedJit::new(cfg32);
        let mut g = sj.lock();
        jit::test_translate_code(&mut g, entry)
            .expect("i386 block translates")
            .0
    };

    let dirty_words = translate32(
        "add %esi, %edi; \
         add %eax, (%ebx); \
         mov (%edx), %ebp; \
         xor %eax, %eax; \
         xor %ecx, %ecx; \
         ret",
    );
    // Word 1 is `cbnz w16, safe_point`; the translator emits one cold `movz x13, #0` at
    // `safe_point` when `carrier && !entry_live` (`add %esi, %edi` kills flags at entry). Exclude
    // the cold safe-point stub so this checks the hot dead-fall-through clear directly.
    assert_eq!(
        dirty_words[1] & 0xff00_001f,
        0x3500_0010,
        "word 1 must be the safe-point cbnz w16"
    );
    let sp_idx = 1 + (((dirty_words[1] >> 5) & 0x7_ffff) as usize);
    let dirty_body_clears = dirty_words[..sp_idx]
        .iter()
        .filter(|&&w| w == MOVZ_FOP_MATERIALIZED)
        .count();

    // Clean control: without the prior `add %esi, %edi`, `rmw_pend` uses FRES (never FOP) and
    // the faulting `add %eax, (%ebx)` keeps `entry_live = true` (no dead-entry safe-point movz).
    let clean_words = translate32(
        "nop; \
         add %eax, (%ebx); \
         mov (%edx), %ebp; \
         xor %eax, %eax; \
         xor %ecx, %ecx; \
         ret",
    );
    let clean_sp_idx = 1 + (((clean_words[1] >> 5) & 0x7_ffff) as usize);
    let clean_body_clears = clean_words[..clean_sp_idx]
        .iter()
        .filter(|&&w| w == MOVZ_FOP_MATERIALIZED)
        .count();
    assert_eq!(
        dirty_body_clears.checked_sub(clean_body_clears),
        Some(1),
        "i386 nzcv_carrier dead fall-through after dropped rmw_pend must emit exactly one more \
         `movz x13, #0` (FOP = MATERIALIZED) in the block body than clean \
         (dirty_body={dirty_body_clears}, clean_body={clean_body_clears})"
    );
    assert_eq!(
        clean_words
            .iter()
            .filter(|&&w| w == MOVZ_FOP_MATERIALIZED)
            .count(),
        0,
        "i386 clean-FOP block must emit zero `movz x13, #0` words"
    );

    if testkit::skip_i386() {
        return;
    }
    let w = testkit::window32();
    let o = assemble32(
        "add %esi, %edi; \
         add %eax, (%ebx); \
         mov (%edx), %ebp; \
         xor %eax, %eax; \
         jmp _dead_exit; \
         .skip 0x21000; \
         .globl _dead_exit; _dead_exit: \
         xor %ecx, %ecx; \
         ret",
    );
    let p0 = o.sym("p");
    let code = &o.text[p0..o.sym("e")];
    let entry = map_code_in(w, code);
    let done = entry + 0x24000;

    let mut cfg = base_cfg(true);
    cfg.bits32 = true;

    let mem_ebx = w.data;
    let mem_edx = w.data + 0x100;
    let stk = w.data + 0x4000;
    // SAFETY: `w.data` is RW guest memory below 4 GiB owned under `testkit::lock()`.
    unsafe {
        *(mem_ebx as *mut u32) = 0;
        *(mem_edx as *mut u32) = 0x1234_5678;
        *(stk as *mut u32) = done as u32;
    }

    let mut cpu = CpuState::new();
    cpu.bits32 = 1;
    cpu.rip = entry;
    cpu.gpr[0] = 8; // eax = 8 -> `*ebx + eax = 8` in FOP
    cpu.gpr[1] = 1; // ecx
    cpu.gpr[2] = mem_edx; // edx
    cpu.gpr[3] = mem_ebx; // ebx
    cpu.gpr[4] = stk; // esp
    cpu.gpr[6] = 3; // esi
    cpu.gpr[7] = 4; // edi

    let mut j = Emulator::with_config(Mode::Jit, cfg);
    j.add_exit(done);
    // SAFETY: mapped 32-bit guest code and data in `w`.
    let ex = unsafe { j.run(&mut cpu) };
    assert_eq!(ex, Exit::Boundary(done));
    // SAFETY: `mem_ebx` is aligned RW guest memory in `w.data`, owned under `testkit::lock()`.
    assert_eq!(unsafe { *(mem_ebx as *const u32) }, 8);
    assert_eq!(cpu.gpr[0], 0);
    assert_eq!(cpu.gpr[1], 0);
    assert_eq!(cpu.gpr[5], 0x1234_5678);
    assert_eq!(cpu.gpr[7], 7);
    let _ = cpu.flags.rflags();
}

static PARK_CPU: AtomicUsize = AtomicUsize::new(0);
static PARKED: AtomicBool = AtomicBool::new(false);
static RESUME: AtomicBool = AtomicBool::new(false);

extern "C" fn park_hook(cpu: *mut CpuState) -> u64 {
    // SAFETY: `cpu` is the live guest thread's `CpuState`.
    unsafe { (*cpu).set_pending_byte(0, 0) };
    if cpu as usize == PARK_CPU.load(SeqCst) {
        PARKED.store(true, SeqCst);
        let t0 = Instant::now();
        while !RESUME.swap(false, SeqCst) && t0.elapsed() < Duration::from_secs(30) {
            std::thread::yield_now();
        }
        PARKED.store(false, SeqCst);
    }
    0
}

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(
            t0.elapsed() < Duration::from_secs(30),
            "timed out waiting for {what}"
        );
        std::thread::yield_now();
    }
}

/// Safe-point `rflags()` read after a suspend (both deterministic safe point at `_dead_exit`
/// entry AND multi-threaded suspend in a loop like `tests/doa_suspend.rs`):
/// - At `_dead_exit` entry (`live_in == 0`, x64 default `nzcv_carrier = false`): `FOP` must be
///   `MATERIALIZED (0)`, `rflags()` must not panic or fabricate bogus flags.
/// - After `_dead_exit`'s `xor %r11d, %r11d` (live into `_after`): delivered EFLAGS arithmetic
///   bits must equal `ZF | PF` (`ZF=1, PF=1, CF=OF=SF=0`) and match the interpreter.
#[test]
fn fop_dirty_safepoint_suspend_rflags() {
    let _lock = testkit::lock();
    fault::install_guest_faults();
    let _sp = SafePointGuard;

    let cfg = base_cfg(false); // x64 default: `nzcv_carrier = false`
    let carrier = effective_carrier(cfg);

    // Part A: deterministic safe point right at `_dead_exit` entry (before `xor %r11d, %r11d`).
    SAFE_POINT.store(capture_flags as *const () as usize, SeqCst);
    let saved = run_safepoint_capture(
        "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %eax, %eax; \
         movb $1, (%r11); jmp _dead_exit; \
         .skip 0x21000; .globl _dead_exit; _dead_exit: xor %r11d, %r11d; ret",
        cfg,
        8,
        0,
        0,
    );
    assert_eq!(
        saved.op, 0,
        "expected MATERIALIZED (0) in FOP at _dead_exit safe point, got {:#x}",
        saved.op
    );
    assert_eq!(
        saved.rflags() & fl::ARITH,
        0,
        "clean materialized rflags (0x202) must not be corrupted by dirty FOP"
    );

    // Part B: multi-threaded suspend across a loop with `_loop` -> `_dead_exit` -> `_after` ->
    // `_loop`. Placing `_after` < `_dead_exit` < `_loop` makes both `_loop -> _dead_exit` and
    // `_dead_exit -> _after` backward links so neither skips its entry safe-point check.
    SAFE_POINT.store(park_hook as *const () as usize, SeqCst);
    let o = assemble(
        ".globl _after; _after: \
         pushfq; \
         pop %r12; \
         addq $1, (%r14); \
         mov (%r13), %ecx; \
         test %ecx, %ecx; \
         jz _loop; \
         ret; \
         .skip 0x21000; \
         .globl _dead_exit; _dead_exit: \
         xor %r11d, %r11d; \
         jmp _after; \
         .skip 0x21000; \
         .globl _loop; _loop: \
         movl $0, (%rbx); \
         mov $8, %eax; \
         add %esi, %edi; \
         add %eax, (%rbx); \
         mov (%r8), %r9d; \
         xor %eax, %eax; \
         jmp _dead_exit",
    );
    let p0 = o.sym("p");
    let code = &o.text[p0..o.sym("e")];
    let base = map_code(code);
    let entry = base + (o.sym("loop") - p0) as u64;
    let dead_exit_rip = base + (o.sym("dead_exit") - p0) as u64;
    let after_rip = base + (o.sym("after") - p0) as u64;
    let done = base + 0x45000;

    // First verify `_after`'s architectural EFLAGS against the interpreter (1 iteration).
    let mut mem_rbx_i = 0u64;
    let mut laps_i = 0u64;
    let mem_r8 = 0x1234_5678u64;
    let stop_one = 1u32;
    let mut st_i = [0u64; 64];
    st_i[48] = done;
    let mut cpu_i = CpuState::new();
    cpu_i.rip = entry;
    cpu_i.gpr[3] = &raw mut mem_rbx_i as u64;
    cpu_i.gpr[4] = st_i.as_mut_ptr() as u64 + 8 * 48;
    cpu_i.gpr[6] = 3;
    cpu_i.gpr[7] = 4;
    cpu_i.gpr[8] = &raw const mem_r8 as u64;
    cpu_i.gpr[13] = &raw const stop_one as u64;
    cpu_i.gpr[14] = &raw mut laps_i as u64;
    let mut emu = Emulator::new(Mode::Interp);
    emu.add_exit(done);
    // SAFETY: mapped guest code, stack, and operands.
    assert_eq!(unsafe { emu.run(&mut cpu_i) }, Exit::Boundary(done));
    let expected_after_arith = cpu_i.gpr[12] & fl::ARITH;
    assert_eq!(expected_after_arith, fl::ZF | fl::PF);

    // Multi-threaded suspend loop.
    let mem_rbx = Box::new(0u64);
    let laps = Box::new(std::sync::atomic::AtomicU64::new(0));
    let stop = Box::new(std::sync::atomic::AtomicU32::new(0));
    let mut st = Box::new([0u64; 64]);
    st[48] = done;

    let mut cpu = Box::new(CpuState::new());
    cpu.rip = entry;
    cpu.flags.rflags = 0x202;
    cpu.gpr[3] = &*mem_rbx as *const u64 as u64;
    cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 48;
    cpu.gpr[6] = 3;
    cpu.gpr[7] = 4;
    cpu.gpr[8] = &raw const mem_r8 as u64;
    cpu.gpr[13] = &*stop as *const std::sync::atomic::AtomicU32 as u64;
    cpu.gpr[14] = &*laps as *const std::sync::atomic::AtomicU64 as u64;

    let cpu_ptr = (&raw mut *cpu) as usize;
    let stop_ptr = (&*stop as *const std::sync::atomic::AtomicU32) as usize;
    let laps_ptr = (&*laps as *const std::sync::atomic::AtomicU64) as usize;
    let jit = SharedJit::new(cfg);
    jit.lock().add_exit(done);

    PARKED.store(false, SeqCst);
    RESUME.store(false, SeqCst);
    PARK_CPU.store(cpu_ptr, SeqCst);
    let started = std::sync::Arc::new(AtomicBool::new(false));
    let started2 = started.clone();

    let guest = std::thread::spawn(move || {
        let mut th = JitThread::new(jit);
        started2.store(true, SeqCst);
        // SAFETY: mapped guest code, stack, and live heap boxes outlive this thread.
        let ex = unsafe { th.run(&mut cpu) };
        fault::forget_cpu(&mut *cpu);
        (ex, cpu)
    });

    let read_laps = || {
        // SAFETY: `laps_ptr` points to the live boxed `AtomicU64` until `guest.join()`.
        unsafe { (*(laps_ptr as *const std::sync::atomic::AtomicU64)).load(SeqCst) }
    };
    wait_for("guest start", || started.load(SeqCst));
    wait_for("warmup laps", || read_laps() >= 2);
    let mut saw_dead = 0usize;
    let mut saw_after = 0usize;
    let mut seen_offs = Vec::new();
    for _ in 0..30 {
        let before = read_laps();
        wait_for("lap advance", || read_laps() > before);
        // SAFETY: `cpu_ptr` points to the live boxed `CpuState` until `guest.join()`.
        unsafe { (*(cpu_ptr as *mut CpuState)).set_pending_byte(0, 1) };
        wait_for("guest park", || PARKED.load(SeqCst));
        let cp = cpu_ptr as *const CpuState;
        // SAFETY: guest thread is parked in `park_hook` until `RESUME` is set.
        let (rip, fl_state, rf) = unsafe {
            let c = &*cp;
            (c.rip, c.flags, c.rflags())
        };
        if seen_offs.len() < 8 {
            seen_offs.push(rip.wrapping_sub(base));
        }
        if rip == dead_exit_rip {
            saw_dead += 1;
            assert!(
                is_valid_flag_op(fl_state.op),
                "invalid/dirty FOP leaked at _dead_exit suspend safe point: {:#x}",
                fl_state.op
            );
            if carrier {
                // Linked block-entry safe point under `nzcv_carrier` saves the carrier record
                // (`exit_into_rust(true)` -> `NZCV_OP = 0x80b`); an unlinked dispatch keeps `0`.
                assert!(
                    fl_state.op == flags::NZCV_OP || fl_state.op == flags::MATERIALIZED,
                    "unexpected FOP at _dead_exit suspend under nzcv_carrier: {:#x}",
                    fl_state.op
                );
            } else {
                assert_eq!(
                    fl_state.op,
                    flags::MATERIALIZED,
                    "dirty FOP leaked at _dead_exit suspend safe point: {:#x}",
                    fl_state.op
                );
            }
        } else if rip == after_rip {
            saw_after += 1;
            assert_eq!(
                rf & fl::ARITH,
                expected_after_arith,
                "EFLAGS at _after suspend must match architectural xor (ZF=1, PF=1, CF=OF=SF=0)"
            );
        }
        RESUME.store(true, SeqCst);
        wait_for("guest resume", || !PARKED.load(SeqCst));
    }

    // SAFETY: `stop_ptr` points to `stop`, valid until `guest.join()`.
    unsafe { (*(stop_ptr as *const std::sync::atomic::AtomicU32)).store(1, SeqCst) };
    let (ex, final_cpu) = guest.join().expect("guest thread panicked");
    assert_eq!(ex, Exit::Boundary(done));
    assert_eq!(final_cpu.gpr[12] & fl::ARITH, expected_after_arith);
    assert!(
        saw_dead + saw_after > 0,
        "expected safe-point stops in loop (dead={saw_dead}, after={saw_after}, \
         dead_off={:#x}, after_off={:#x}, loop_off={:#x}, seen={seen_offs:#x?})",
        dead_exit_rip - base,
        after_rip - base,
        entry - base,
    );
}

/// Adversarial edge cases found in review:
/// - `Op::Jrcxz` taken arm after dropped `rmw_pend` (`slot(next)` must not clear `fop_stale` for `slot(target)`);
/// - `cvttsd2si` (`slow_tail`/`escape`) fast-path diamond after dropped `rmw_pend`;
/// - `paddd` (`Tr::mmx`) fast-path diamond after dropped `rmw_pend`;
/// - self-loop `Op::Jcc` with `p2.names(FOP)` and both exits dead (must not trip `debug_assert!`).
#[test]
fn fop_dirty_jrcxz_and_fastpath_diamonds() {
    let _lock = testkit::lock();
    fault::install_guest_faults();

    let cases: &[(&str, &str, u64)] = &[
        // `jrcxz` taken arm (`rcx == 0`) after dead `xor %eax, %eax` drop (`jrcxz` is rel8)
        (
            "jrcxz_taken_dead",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %eax, %eax; \
             jrcxz 1f; xor %r10d, %r10d; ret; 1: xor %r11d, %r11d; ret",
            0,
        ),
        // `cvttsd2si` fast path skips `slow_tail`/`escape` helper, then dead `jmp`
        (
            "cvttsd2si_fast_diamond",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %eax, %eax; \
             cvttsd2si %xmm0, %edx; jmp _dead_exit; \
             .skip 0x21000; .globl _dead_exit; _dead_exit: xor %r11d, %r11d; ret",
            0,
        ),
        // `paddd %mm1, %mm0` fast path skips `mmx` helper, then dead `jmp`
        (
            "mmx_fast_diamond",
            "add %esi, %edi; add %eax, (%rbx); mov (%r8), %r9d; xor %eax, %eax; \
             paddd %mm1, %mm0; jmp _dead_exit; \
             .skip 0x21000; .globl _dead_exit; _dead_exit: xor %r11d, %r11d; ret",
            0,
        ),
        // Self-loop `Op::Jcc` where `p2.names(FOP)` and both exits are dead
        (
            "self_loop_jcc_both_dead_fop",
            ".globl _lp; _lp: xor %r10d, %r10d; add %esi, %edi; add %eax, (%rbx); \
             mov (%r8), %r9d; jz _lp; xor %r11d, %r11d; ret",
            0,
        ),
    ];

    let cfg = base_cfg(true);
    for &(name, src, rcx) in cases {
        let o = assemble(src);
        let p0 = o.sym("p");
        let code = &o.text[p0..o.sym("e")];
        let entry = map_code(code);
        let done = entry + 0x24000;

        let mut mem_rbx = 0u64;
        let mem_r8 = 0x1234_5678u64;
        let mut st = [0u64; 64];
        st[48] = done;

        let mut cpu = CpuState::new();
        cpu.rip = entry;
        cpu.gpr[0] = 8;
        cpu.gpr[1] = rcx;
        cpu.gpr[3] = &raw mut mem_rbx as u64;
        cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 48;
        cpu.gpr[6] = 3;
        cpu.gpr[7] = 4;
        cpu.gpr[8] = &raw const mem_r8 as u64;

        let mut j = Emulator::with_config(Mode::Jit, cfg);
        j.add_exit(done);
        // SAFETY: mapped guest code, stack, and live memory operands.
        let ex = unsafe { j.run(&mut cpu) };
        assert_eq!(ex, Exit::Boundary(done), "{name}: exit");
        let _ = cpu.flags.rflags();
    }
}

/// Precision regression test:
/// An unknown-kind valid record (`shl %cl, %rdx`, which leaves `self.known == None` while `FOP`
/// holds a VALID record: `SUB` if `cl == 0`, `SHL` if `cl != 0`) after a dirty `rmw_pend` op,
/// with flags LIVE at the return target (`x64_flags_calls = true`).
///
/// An imprecise gate like `if self.fop_dirty && self.known.is_none()` overwrites the live valid
/// `FOP` with `MATERIALIZED`, clobbering `CF` and `ZF` at the target.
#[test]
fn fop_dirty_precision_shift_cl_live_flags() {
    let _lock = testkit::lock();
    fault::install_guest_faults();

    let o = assemble(
        "call _worker; \
         setc %r10b; \
         setz %r11b; \
         pushfq; \
         pop %r12; \
         ret; \
         .skip 0x21000; \
         .globl _worker; _worker: \
         add %esi, %edi; \
         add %eax, (%rbx); \
         mov (%r8), %r9d; \
         sub $1, %rcx; \
         shl %cl, %rdx; \
         ret",
    );
    let p0 = o.sym("p");
    let code = &o.text[p0..o.sym("e")];
    let entry = map_code(code);
    let done = entry + 0x24000;

    // Test (rcx_init, rdx_init) covering:
    // - rcx_init = 1 -> `sub $1, %rcx` makes cl = 0 (ZF=1, CF=0 from SUB; shift skipped)
    // - rcx_init = 2 -> cl = 1, rdx = 0x8000_0000_0000_0000 -> SHL sets CF=1, ZF=1
    // - rcx_init = 2 -> cl = 1, rdx = 0x8000_0000_0000_0001 -> SHL sets CF=1, ZF=0
    // - rcx_init = 2 -> cl = 1, rdx = 0x0000_0000_0000_0001 -> SHL sets CF=0, ZF=0
    let inputs: &[(u64, u64)] = &[
        (1, 0x1234_5678),
        (2, 0x8000_0000_0000_0000),
        (2, 0x8000_0000_0000_0001),
        (2, 0x0000_0000_0000_0001),
    ];

    for carrier in [false, true] {
        let mut cfg = base_cfg(carrier);
        cfg.x64_flags_calls = true;

        for &(rcx_init, rdx_init) in inputs {
            let run = |mode: Mode| {
                let mut mem_rbx = 0u64;
                let mem_r8 = 0x1234_5678u64;
                let mut st = [0u64; 64];
                st[48] = done;

                let mut cpu = CpuState::new();
                cpu.rip = entry;
                cpu.flags.rflags = 0x202; // initial CF=0, ZF=0
                cpu.gpr[0] = 8; // eax = 8 -> dirty FOP value
                cpu.gpr[1] = rcx_init;
                cpu.gpr[2] = rdx_init;
                cpu.gpr[3] = &raw mut mem_rbx as u64;
                cpu.gpr[4] = st.as_mut_ptr() as u64 + 8 * 48;
                cpu.gpr[6] = 3;
                cpu.gpr[7] = 4;
                cpu.gpr[8] = &raw const mem_r8 as u64;

                let mut emu = match mode {
                    Mode::Interp => Emulator::new(Mode::Interp),
                    Mode::Jit => Emulator::with_config(Mode::Jit, cfg),
                };
                emu.add_exit(done);
                // SAFETY: mapped guest code, stack, and live memory operands.
                let ex = unsafe { emu.run(&mut cpu) };
                assert_eq!(ex, Exit::Boundary(done));
                (
                    mem_rbx,
                    cpu.gpr[2],
                    cpu.gpr[10] & 0xff,
                    cpu.gpr[11] & 0xff,
                    cpu.gpr[12] & (fl::CF | fl::ZF | fl::SF | fl::PF),
                )
            };

            let interp = run(Mode::Interp);
            let jit_res = run(Mode::Jit);
            assert_eq!(
                jit_res,
                interp,
                "shift-by-CL live flags mismatch (carrier={carrier}, rcx={rcx_init}, rdx={rdx_init:#x}): \
                 got (mem={:#x}, rdx={:#x}, cf={}, zf={}, fl={:#x}), \
                 expected (mem={:#x}, rdx={:#x}, cf={}, zf={}, fl={:#x})",
                jit_res.0,
                jit_res.1,
                jit_res.2,
                jit_res.3,
                jit_res.4,
                interp.0,
                interp.1,
                interp.2,
                interp.3,
                interp.4,
            );
        }
    }
}
