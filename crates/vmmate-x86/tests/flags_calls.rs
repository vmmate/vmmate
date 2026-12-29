//! x64 flags cross CALL and RET. Hand-written assembly passes results in flags, which
//! the Windows x64 ABI rule (flags dead at calls and returns) lost: mORMot 2's reference-count
//! helper (github.com/synopse/mORMot2, Arnaud Bouchez; MPL/GPL/LGPL)
//! `lock dec dword [rcx]; setbe al; ret` reads the CF its caller's `cmp` left, and with a stale
//! CF it reported a refcount of 3 going to 2 as "free it" (a double free). Each case enters with
//! the opposite CF in the state, so a skipped lazy-flags store shows; the interpreter is the
//! oracle.

use vmmate_x86::jit::{Config, fault, tier2_log};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

fn code_of(body: &str) -> Vec<u8> {
    let obj =
        testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"))).expect("assemble");
    obj.func("p").to_vec()
}

/// Run `body` from the window with `rflags` and a refcount of 3 at rcx; returns the state
/// and the refcount after, and the translator's flags_call_blocks.
/// Every Jit runs with Config::fault_flags (`VMMATE_X86_LEVERS_FORCE` names it), which refuses
/// the x64 ABI rule (`x64_flags_calls` stays on): the code after a call or return may fault
/// before it writes a flag. (It refused tier 2 too until the XPERF flips.)
fn fault_flags_forced() -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|n| n.trim() == "fault_flags"))
}

/// `VMMATE_X86_LEVERS_FORCE=callinl`: a direct call and its return are translated
/// inline, so no block ends there and the ABI rule has no block end to change.
fn callinl_forced() -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|n| n.trim() == "callinl"))
}

fn run(body: &str, mode: Mode, cfg: Config, rflags: u64) -> (CpuState, u32, u64) {
    let code = code_of(body);
    let w = testkit::window();
    let cell = w.data + 0x100;
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        *(cell as *mut u32) = 3;
    }
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.gpr[1] = cell;
    cpu.gpr[0] = 0xff;
    cpu.set_rflags(rflags);
    // SAFETY: code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    assert_eq!(exit, Exit::Boundary(w.code + code.len() as u64), "{body}");
    // SAFETY: as above.
    let rc = unsafe { *(cell as *const u32) };
    let fc = emu.jit_stats().map_or(0, |s| s.flags_call_blocks);
    (cpu, rc, fc)
}

/// The caller's CF reaches a callee that reads it: `setbe` after a locked DEC of 3 is 0.
const INTO: [(&str, &str); 4] = [
    (
        "direct call",
        "cmpl $0,(%rcx); call 2f; jmp 9f; 2: lock decl (%rcx); setbe %al; ret; 9:",
    ),
    (
        "indirect call",
        "lea 2f(%rip),%rdx; cmpl $0,(%rcx); call *%rdx; jmp 9f; 2: lock decl (%rcx); setbe %al; ret; 9:",
    ),
    (
        "tail jump",
        "call 3f; jmp 9f; 2: lock decl (%rcx); setbe %al; ret; 3: cmpl $0,(%rcx); jmp 2b; 9:",
    ),
    (
        "indirect tail jump",
        "lea 2f(%rip),%rdx; call 3f; jmp 9f; 2: lock decl (%rcx); setbe %al; ret; 3: cmpl $0,(%rcx); jmp *%rdx; 9:",
    ),
];

/// The callee's CF reaches its caller through RET: `setc`, `jc` and `adc` after the call see 3 < 5.
const OUT_OF: [(&str, &str); 2] = [
    (
        "direct call",
        "mov $3,%eax; call 2f; setc %bl; jc 1f; mov $7,%esi; 1: adc $0,%edi; jmp 9f; 2: cmp $5,%eax; ret; 9:",
    ),
    (
        "indirect call",
        "lea 2f(%rip),%rdx; mov $3,%eax; call *%rdx; setc %bl; jc 1f; mov $7,%esi; 1: adc $0,%edi; jmp 9f; 2: cmp $5,%eax; ret; 9:",
    ),
];

#[test]
fn a_callee_reads_its_callers_carry() {
    let _g = testkit::lock();
    for (name, body) in INTO {
        for mode in [Mode::Interp, Mode::Jit] {
            // entered with CF set: the caller's cmp (3 vs 0) clears it
            let (cpu, rc, _) = run(body, mode, Config::default(), 0x203);
            assert_eq!(rc, 2, "{name} {mode:?}: refcount");
            assert_eq!(cpu.gpr[0] & 0xff, 0, "{name} {mode:?}: setbe after 3 -> 2");
        }
    }
}

#[test]
fn a_caller_reads_its_callees_carry() {
    let _g = testkit::lock();
    for (name, body) in OUT_OF {
        for mode in [Mode::Interp, Mode::Jit] {
            // entered with CF clear: the callee's cmp (3 vs 5) sets it
            let (cpu, _, _) = run(body, mode, Config::default(), 0x202);
            assert_eq!(cpu.gpr[3] & 0xff, 1, "{name} {mode:?}: setc");
            assert_eq!(cpu.gpr[6], 0, "{name} {mode:?}: jc not taken");
            assert_eq!(cpu.gpr[7], 1, "{name} {mode:?}: adc");
        }
    }
}

/// VMMATE_X86_X64_FLAGS_CALLS=0 (the A/B lever): the ABI rule's blocks keep no flags at their
/// call; the counter shows the blocks the fix keeps them in.
#[test]
fn the_counter_shows_the_blocks_the_rule_changes() {
    let _g = testkit::lock();
    let body = if callinl_forced() {
        INTO[1].1
    } else {
        INTO[0].1
    };
    let (_, _, on) = run(body, Mode::Jit, Config::default(), 0x203);
    assert!(on >= 1, "flags_call_blocks {on}");
    let off = Config {
        x64_flags_calls: false,
        ..Config::default()
    };
    let (_, _, n) = run(body, Mode::Jit, off, 0x203);
    if fault_flags_forced() {
        assert_eq!(n, on, "fault_flags keeps x64_flags_calls on");
    } else {
        assert_eq!(n, 0);
    }
}

/// A caller translated while its callee (or jump target, on another page) began
/// with a full flag writer (`sub $0x28,%rsp`: the caller's CF is dead there, its store skipped).
/// The callee is then rewritten to read CF (mORMot 2's `lock decl (%rcx); setbe %al; ret`) and the
/// change announced for the callee's bytes only: the caller's translation must go with it.
#[test]
fn a_callee_rewritten_after_its_caller_was_translated() {
    let _g = testkit::lock();
    const OLD: [u8; 4] = [0x48, 0x83, 0xec, 0x28];
    let new = code_of("lock decl (%rcx); setbe %al; ret");
    let pad = ".fill 0x1000,1,0xcc; 2: sub $0x28,%rsp; add $0x28,%rsp; ret; 9:";
    let mut stale = Vec::new();
    for (name, head) in [
        ("direct call", "cmpl $0,(%rcx); call 2f; jmp 9f;"),
        ("tail jump", "call 3f; jmp 9f; 3: cmpl $0,(%rcx); jmp 2f;"),
        (
            "jcc target",
            "call 3f; jmp 9f; 3: cmpl $0,(%rcx); jne 2f; sub $8,%rsp; add $8,%rsp; jmp 2f;",
        ),
    ] {
        let code = code_of(&format!("{head} {pad}"));
        let t = code.windows(4).position(|b| b == OLD).expect("callee");
        let w = testkit::window();
        let cell = w.data + 0x100;
        let exit = w.code + code.len() as u64;
        // SAFETY: the window is ours while the testkit lock is held.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
            *(cell as *mut u32) = 3;
        }
        let mut emu = Emulator::with_config(Mode::Jit, Config::default());
        emu.add_exit(exit);
        let go = |emu: &mut Emulator| {
            let mut cpu = CpuState::new();
            cpu.rip = w.code;
            cpu.gpr[4] = w.data + 0x8000;
            cpu.gpr[1] = cell;
            cpu.gpr[0] = 0xff;
            cpu.set_rflags(0x203);
            // SAFETY: code, data and stack live in the window.
            assert_eq!(unsafe { emu.run(&mut cpu) }, Exit::Boundary(exit), "{name}");
            cpu
        };
        go(&mut emu);
        // SAFETY: as above (the callee's bytes only).
        unsafe {
            std::ptr::copy_nonoverlapping(new.as_ptr(), (w.code + t as u64) as *mut u8, new.len())
        };
        emu.invalidate(w.code + t as u64, new.len() as u64);
        let cpu = go(&mut emu);
        // SAFETY: as above.
        assert_eq!(unsafe { *(cell as *const u32) }, 2, "{name}: refcount");
        if cpu.gpr[0] & 0xff != 0 {
            stale.push(name);
        }
    }
    // setbe saw the entry CF: the caller's translation outlived the callee's bytes
    assert!(stale.is_empty(), "stale callers: {stale:?}");
}

/// The shapes the first tests missed. The caller ends its producer's block in
/// a Jcc (`cmp; jl; mov; call`), so its flags are kept by the look-ahead through the call, not
/// by the call's own block; a callee that ends its block in a Jcc before its RET; `ret $8`; a
/// reader of other flags (`lahf`); a partial writer (`inc`) between the producer and the call.
/// Each case's taken branch writes every flag, so only the path through the call keeps them.
/// (name, body, entry rflags, register, shift, expected byte)
const SHAPES: [(&str, &str, u64, usize, u32, u64); 7] = [
    (
        "jcc, then a direct call",
        "cmpl $0,(%rcx); jl 8f; mov %rcx,%r8; call 2f; jmp 9f; 8: xor %eax,%eax; jmp 9f; 2: lock decl (%r8); setbe %al; ret; 9:",
        0x203,
        0,
        0,
        0,
    ),
    (
        "jcc, then an indirect call",
        "lea 2f(%rip),%rdx; cmpl $0,(%rcx); jl 8f; mov %rcx,%r8; call *%rdx; jmp 9f; 8: xor %eax,%eax; jmp 9f; 2: lock decl (%r8); setbe %al; ret; 9:",
        0x203,
        0,
        0,
        0,
    ),
    (
        "inc between the cmp and the call",
        "cmpl $0,(%rcx); inc %r9; call 2f; jmp 9f; 2: lock decl (%rcx); setbe %al; ret; 9:",
        0x203,
        0,
        0,
        0,
    ),
    (
        "lahf in the callee",
        "cmpl $0,(%rcx); call 2f; jmp 9f; 2: lahf; ret; 9:",
        0x2d7,
        0,
        8,
        0x06,
    ),
    (
        "a callee whose block ends in a jcc",
        "mov $3,%eax; call 2f; setc %bl; jmp 9f; 2: cmp $5,%eax; jne 1f; nop; 1: ret; 9:",
        0x202,
        3,
        0,
        1,
    ),
    (
        "ret $8",
        "mov $3,%eax; push $0; call 2f; setc %bl; jmp 9f; 2: cmp $5,%eax; ret $8; 9:",
        0x202,
        3,
        0,
        1,
    ),
    (
        "ret $8 through an indirect call",
        "lea 2f(%rip),%rdx; mov $3,%eax; push $0; call *%rdx; setc %bl; jmp 9f; 2: cmp $5,%eax; ret $8; 9:",
        0x202,
        3,
        0,
        1,
    ),
];

#[test]
fn the_shapes_that_broke_reference_counts() {
    let _g = testkit::lock();
    let mut wrong = Vec::new();
    for (name, body, rflags, reg, shift, want) in SHAPES {
        for mode in [Mode::Interp, Mode::Jit] {
            let (cpu, _, _) = run(body, mode, Config::default(), rflags);
            let got = (cpu.gpr[reg] >> shift) & 0xff;
            if got != want {
                wrong.push(format!("{name} {mode:?}: {got:#x}, want {want:#x}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The ABI audit's x64_flags_cross_calls_and_returns, written again here: every
/// site that took the flags as dead at an x64 CALL or RET. Caller to callee and callee to
/// caller, with the CALL or RET at the block end, behind a JRCXZ (the look-ahead's arm), through
/// an indirect CALL, and PUSH target; RET used as a jump (protector dispatch). `cmp %rbx,%rax`
/// (0xff against 0) clears CF; the entry state has it set, so a skipped store shows in `setb`.
const AUDIT: [(&str, &str); 7] = [
    (
        "call at the block end",
        "cmp %rbx,%rax; call 2f; jmp 9f; 2: setb %dl; ret; 9:",
    ),
    (
        "call behind a jrcxz",
        "cmp %rbx,%rax; jrcxz 1f; nop; 1: call 2f; jmp 9f; 2: setb %dl; ret; 9:",
    ),
    (
        "indirect call",
        "lea 2f(%rip),%rsi; cmp %rbx,%rax; call *%rsi; jmp 9f; 2: setb %dl; ret; 9:",
    ),
    (
        "push target; ret as a jump",
        "lea 2f(%rip),%rsi; cmp %rbx,%rax; push %rsi; ret; 2: setb %dl; 9:",
    ),
    (
        "ret at the block end",
        "call 2f; setb %dl; jmp 9f; 2: cmp %rbx,%rax; ret; 9:",
    ),
    (
        "ret behind a jrcxz",
        "call 2f; setb %dl; jmp 9f; 2: cmp %rbx,%rax; jrcxz 1f; nop; 1: ret; 9:",
    ),
    (
        "push target; ret in the callee",
        "lea 3f(%rip),%rsi; call 2f; jmp 9f; 2: cmp %rbx,%rax; push %rsi; ret; 3: setb %dl; 9:",
    ),
];

#[test]
fn every_site_keeps_flags_across_x64_calls_and_returns() {
    let _g = testkit::lock();
    let mut wrong = Vec::new();
    for (name, body) in AUDIT {
        for mode in [Mode::Interp, Mode::Jit] {
            let (cpu, _, _) = run(body, mode, Config::default(), 0x203);
            if cpu.gpr[2] & 0xff != 0 {
                wrong.push(format!("{name} {mode:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "setb saw the entry CF: {wrong:?}");
}

/// Tier 2 (a lever, off by default) takes its exit liveness from the same look-ahead: a loop that
/// passes CF into a callee and out of one, run as a region, adds the 31 carries the interpreter
/// adds (r10 from 200 down: CF while r10 < 32); the tier-2 arm must install a region.
#[test]
fn a_tier2_region_keeps_flags_across_calls_and_returns() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let bodies = [
        (
            "into the callee",
            "mov $200,%r10d; xor %r11d,%r11d; 1: cmp $32,%r10; call 2f; dec %r10d; jnz 1b; jmp 9f; 2: adc $0,%r11; ret; 9:",
        ),
        (
            "out of the callee",
            "mov $200,%r10d; xor %r11d,%r11d; 1: call 2f; adc $0,%r11; dec %r10d; jnz 1b; jmp 9f; 2: cmp $32,%r10; ret; 9:",
        ),
    ];
    let t2 = Config {
        tier2: 4,
        ..Config::default()
    };
    for (name, body) in bodies {
        for (mode, cfg) in [
            (Mode::Interp, Config::default()),
            (Mode::Jit, Config::default()),
            (Mode::Jit, t2),
        ] {
            let before = tier2_log()
                .iter()
                .filter(|l| l.contains("installed"))
                .count();
            let (cpu, _, _) = run(body, mode, cfg, 0x203);
            assert_eq!(cpu.gpr[11], 31, "{name} {mode:?} tier2 {}", cfg.tier2);
            let after = tier2_log()
                .iter()
                .filter(|l| l.contains("installed"))
                .count();
            assert!(
                cfg.tier2 == 0 || after > before,
                "{name}: no region installed, the case does not test tier 2: {:#?}",
                tier2_log()
            );
        }
    }
}
