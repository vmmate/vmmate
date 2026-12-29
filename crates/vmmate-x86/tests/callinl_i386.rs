//! Tier-1 CALLINL execution tests for i386 guests under the engine's real default-on i386
//! configuration (`testkit::i386_engine_config`, pinned field-for-field against
//! `vmmate_xtajit::i386_config()` by `vmmate-xtajit`'s `callinl_i386_engine` test).
//!
//! Lives in `vmmate-x86` so the train's Linux x86 stream (`scripts/x86-linux-jit-tests.py`,
//! qemu-aarch64) runs these `window32()` execution cases (macOS without the cross-architecture
//! entitlement skips via `testkit::skip_i386()`).
//!
//! Covers:
//! - Direct CALL inlining, word-count/no-BL pin, stdcall `ret imm16`, flags across calls/returns,
//!   rewritten-return-address guard miss (`CALLINL_MISSES`), and SMC invalidation when the callee
//!   changes.
//! - 32-bit frame fault exactness (4-byte CALL push, 4-byte RET pop, faults inside the inlined
//!   leaf) against both the interpreter and the non-inlined `i386_engine_config` path.
//! - Return-ring balance on the i386 `ret_check` path (`ic::STUB_PROBES` and `CALLINL_MISSES`).
//! - Inlined x87 leaf sites (`CALLINL_X87_SITES`) under `i386_engine_config`.

use std::sync::atomic::Ordering::SeqCst;

use vmmate_x86::jit::{
    self, CALLINL_MISSES, CALLINL_SITES, CALLINL_UNIT_MISSES, CALLINL_UNIT_SITES,
    CALLINL_X87_SITES, Config, Jit, fault, ic,
};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const ARITH: u64 = 0x8d5;

fn assemble32(body: &str, funcs: &str) -> Vec<u8> {
    let src = format!(
        ".code32\n_p:\n{}\njmp 9f\n{}\n9:\n_e:\n",
        body.replace("; ", "\n"),
        funcs.replace("; ", "\n")
    );
    testkit::assemble(&src)
        .unwrap_or_else(|e| panic!("assemble: {e}\n{src}"))
        .func("p")
        .to_vec()
}

fn guard32() -> u64 {
    static G32: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *G32.get_or_init(|| {
        let len = 0x30000usize;
        let base = testkit::map_fixed(0x2800_0000, len).expect("i386 guard area at 0x28000000");
        // SAFETY: the middle 64 KiB of the fresh anonymous mapping just created above.
        let rc = unsafe {
            libc::mprotect(
                (base + 0x10000) as *mut libc::c_void,
                0x10000,
                libc::PROT_NONE,
            )
        };
        assert_eq!(rc, 0);
        base + 0x10000
    })
}

fn snap32(rflags: u64) -> Snap {
    let w = testkit::window32();
    let mut s = Snap {
        rflags,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[0] = 0x1234_5678;
    s.gpr[1] = 0x0000_0042;
    s.gpr[2] = 0x0000_0019;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[5] = w.data + 0x4000;
    s.gpr[6] = 0x1234;
    s.gpr[7] = w.data + 0x100;
    s
}

/// `cfg` with function units and CALLINL-U disabled so direct leaf calls take tier-1 CALLINL.
fn units_off(cfg: Config) -> Config {
    Config {
        unit_cap: 0,
        call_inline_unit: false,
        ..cfg
    }
}

/// EAX = 1 + 2 + ... + ECX.
const SUM_TO_N: &str = "Lsum: lea 1(%ecx),%eax; imul %ecx,%eax; shr $1,%eax; ret";

#[test]
fn i386_short_leaf_is_inlined_and_matches_interpreter() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let cfg = testkit::i386_engine_config();
    assert!(
        cfg.call_inline && cfg.call_inline_big == 0,
        "engine i386 Config must have call_inline on and call_inline_big 0: {cfg:?}"
    );

    let cases = [
        // the sum of 1 to ECX, and the flags of its last shift
        (
            "sum_to_n",
            "call Lsum; adc %eax,%edx; sub %ecx,%edx",
            SUM_TO_N,
            false,
        ),
        (
            "flags_across_leaf",
            "add $0xfffffff0,%eax; call Ladc; jc 1f; xor $0x55,%eax; jmp 2f; 1: xor $0xaa,%eax; 2:",
            "Ladc: adc $7,%eax; sub $3,%eax; ret",
            false,
        ),
        (
            "stdcall_ret4",
            "push $0x33; call Lstd; add %eax,%edx",
            "Lstd: mov 4(%esp),%eax; add $11,%eax; ret $4",
            false,
        ),
        (
            "guard_miss_rewritten_ret",
            "call 4f; 4: pop %edx; add $(Lalt-4b),%edx; call Lmod; mov $0xdead,%eax; jmp Ldone; Lalt: mov $0x777,%eax; Ldone:",
            "Lmod: mov %edx,(%esp); add $1,%ecx; ret",
            true,
        ),
        (
            "smc_callee_rewritten",
            "xor %eax,%eax; call Lsmc; mov %eax,%esi; call 3f; 3: pop %ebx; movb $0x09,(Lsmc+2-3b)(%ebx); call Lsmc; add %esi,%eax",
            "Lsmc: add $0x03,%eax; ret",
            false,
        ),
    ];

    let data = vec![0x5au8; 0x9000];
    let mut engine_sites = 0u64;
    let mut tier1_sites = 0u64;
    let cfg_cnt = Config {
        count_ind: true,
        ..cfg
    };
    let cfg_t1 = units_off(cfg);
    let cfg_t1_cnt = Config {
        count_ind: true,
        ..cfg_t1
    };
    for (name, body, funcs, expect_miss) in cases {
        let code = assemble32(body, funcs);
        for rflags in [0x202u64, 0x203] {
            let case = Case {
                name,
                code: &code,
                data: &data,
                snap: snap32(rflags),
                flag_mask: ARITH,
            };
            let want = testkit::run_emulated32(
                &case,
                Mode::Interp,
                Config {
                    bits32: true,
                    ..Config::default()
                },
            )
            .expect("interp");

            // Engine default config: multi-block cases form a function unit and inline via
            // CALLINL-U; verify an inline occurred and state matches the interpreter.
            let s0 = CALLINL_SITES.load(SeqCst);
            let u0 = CALLINL_UNIT_SITES.load(SeqCst);
            let m0 = CALLINL_MISSES.load(SeqCst);
            let um0 = CALLINL_UNIT_MISSES.load(SeqCst);
            let run_cfg = if expect_miss { cfg_cnt } else { cfg };
            let got = testkit::run_emulated32(&case, Mode::Jit, run_cfg).expect("jit");
            let ds = CALLINL_SITES.load(SeqCst) - s0;
            let du = CALLINL_UNIT_SITES.load(SeqCst) - u0;
            assert!(
                ds >= 1,
                "{name} (rflags {rflags:#x}): expected CALLINL/CALLINL-U inline under i386_engine_config, got total={ds} unit={du}"
            );
            if expect_miss {
                let dm = CALLINL_MISSES.load(SeqCst) - m0;
                let dum = CALLINL_UNIT_MISSES.load(SeqCst) - um0;
                assert!(
                    dm + dum > 0,
                    "{name} (rflags {rflags:#x}): expected inlined RET guard miss under i386_engine_config, got tier1={dm} unit={dum}"
                );
            }
            engine_sites += ds;
            let diff = testkit::diff(&want, &got, ARITH);
            assert!(
                diff.is_empty(),
                "{name} (rflags {rflags:#x}) [i386_engine_config]:\n{diff}"
            );

            // Same engine config with function units disabled: isolates tier-1 CALLINL.
            let s1 = CALLINL_SITES.load(SeqCst);
            let u1 = CALLINL_UNIT_SITES.load(SeqCst);
            let m1 = CALLINL_MISSES.load(SeqCst);
            let um1 = CALLINL_UNIT_MISSES.load(SeqCst);
            let run_cfg_t1 = if expect_miss { cfg_t1_cnt } else { cfg_t1 };
            let got_t1 =
                testkit::run_emulated32(&case, Mode::Jit, run_cfg_t1).expect("jit units-off");
            let ds_t1 = CALLINL_SITES.load(SeqCst) - s1;
            let du_t1 = CALLINL_UNIT_SITES.load(SeqCst) - u1;
            assert!(
                ds_t1 > du_t1 && du_t1 == 0,
                "{name} (rflags {rflags:#x}): expected tier-1 CALLINL inline with units off, got total={ds_t1} unit={du_t1}"
            );
            if expect_miss {
                let dm_t1 = CALLINL_MISSES.load(SeqCst) - m1;
                let dum_t1 = CALLINL_UNIT_MISSES.load(SeqCst) - um1;
                assert!(
                    dm_t1 > 0 && dum_t1 == 0,
                    "{name} (rflags {rflags:#x}): expected tier-1 CALLINL RET guard miss with units off, got tier1={dm_t1} unit={dum_t1}"
                );
            }
            tier1_sites += ds_t1 - du_t1;
            let diff_t1 = testkit::diff(&want, &got_t1, ARITH);
            assert!(
                diff_t1.is_empty(),
                "{name} (rflags {rflags:#x}) [units-off]:\n{diff_t1}"
            );
        }
    }
    assert!(
        engine_sites >= 10,
        "engine-config inlined sites {engine_sites} (expected >= 10)"
    );
    assert!(
        tier1_sites >= 10,
        "tier-1 inlined sites with units off {tier1_sites} (expected >= 10)"
    );

    // A block that ends in a direct call: shorter with the function in its place, and without a
    // host call. (The RET keeps the blocks from forming a function unit, which inlines by itself.
    // The function sets no flags: code that saves them for a later reader is not counted.)
    let code = assemble32(
        "lea 3(%edx),%ecx; call Lline; ret",
        "Lline: lea (%ecx,%ecx,2),%eax; lea 7(%eax,%edx,2),%eax; ret",
    );
    let w = testkit::window32();
    // SAFETY: the window's code region, under the lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut called = Jit::new(Config {
        call_inline: false,
        ..cfg
    });
    let mut inlined = Jit::new(cfg);
    let words: Vec<Vec<u32>> =
        jit::codegen_words_in_place(&mut [&mut called, &mut inlined], w.code)
            .into_iter()
            .map(|w| w.expect("translates"))
            .collect();
    let (called, inlined) = (&words[0], &words[1]);
    eprintln!(
        "3 * x + 2 * y + 7: {} -> {} words",
        called.len(),
        inlined.len()
    );
    assert!(
        inlined.len() < called.len(),
        "{} -> {} words",
        called.len(),
        inlined.len()
    );
    assert!(
        !inlined.iter().any(|w| w & 0xfc00_0000 == 0x9400_0000),
        "a BL in the inlined block"
    );
}

fn exec32_fault(code: &[u8], cfg: Config, s: Snap) -> (Exit, CpuState) {
    let w = testkit::window32();
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: window32 is mapped read/write for the process and testkit::lock serializes access.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::write_bytes(w.data as *mut u8, 0, 0x9000);
    }
    let mut c = CpuState::new();
    c.bits32 = 1;
    c.gpr = s.gpr;
    c.set_rflags(s.rflags);
    c.mxcsr = s.mxcsr as u32;
    c.rip = w.code;
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = Box::new(c);
    // SAFETY: code, data and stack reside in window32 (or the mapped guard page).
    let exit = unsafe { emu.run(&mut cpu) };
    (exit, *cpu)
}

#[test]
fn i386_fault_inside_inlined_callee_has_exact_eip_esp_eflags() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let cfg = testkit::i386_engine_config();
    assert!(
        cfg.call_inline && cfg.call_inline_big == 0,
        "engine i386 Config must have call_inline on and call_inline_big 0: {cfg:?}"
    );
    let non_inlined = Config {
        call_inline: false,
        ..cfg
    };
    let oracle = Config {
        bits32: true,
        interp_only: true,
        ..Config::default()
    };
    let g = guard32();

    // (1) Fault inside inlined callee with caller pending flags + pushed register on stack.
    // (2) Fault inside inlined callee right after callee sets pending flags.
    // (3) Fault at inlined CALL 4-byte push (ESP points into PROT_NONE guard).
    // (4) Fault at inlined RET 4-byte pop (callee moves ESP into PROT_NONE guard before RET).
    let cases: [(&str, &str, &str, Option<u64>); 4] = [
        (
            "callee_load_with_caller_flags_and_push",
            "add $5,%eax; call Lf; add $1,%eax",
            "Lf: push %ebx; mov (%edx),%esi; pop %ebx; ret",
            None,
        ),
        (
            "callee_load_after_callee_flags",
            "mov $0x10,%eax; call Lf; add $1,%eax",
            "Lf: sub $0x25,%eax; mov (%edx),%ecx; ret",
            None,
        ),
        (
            "inlined_call_push_fault",
            "sub $0x99,%eax; call Lf; add $1,%eax",
            "Lf: mov %ecx,%eax; ret",
            Some(g + 0x100),
        ),
        (
            "inlined_ret_pop_fault",
            "add $7,%eax; call Lf; add $1,%eax",
            "Lf: add $3,%ecx; mov %edx,%esp; ret",
            None,
        ),
    ];

    for (name, body, funcs, esp_override) in cases {
        let code = assemble32(body, funcs);
        let mut s = snap32(0x202);
        s.gpr[2] = g + 0x10;
        if let Some(esp) = esp_override {
            s.gpr[4] = esp;
        }
        let (ie, i) = exec32_fault(&code, oracle, s);
        assert!(
            matches!(ie, Exit::Fault(_)),
            "{name}: oracle did not fault: {ie:x?}"
        );
        let (ne, n) = exec32_fault(&code, non_inlined, s);
        let s0 = CALLINL_SITES.load(SeqCst);
        let u0 = CALLINL_UNIT_SITES.load(SeqCst);
        let (je, j) = exec32_fault(&code, cfg, s);
        let ds = CALLINL_SITES.load(SeqCst) - s0;
        let du = CALLINL_UNIT_SITES.load(SeqCst) - u0;
        assert!(
            ds > du,
            "{name}: expected tier-1 CALLINL inline under i386_engine_config, got total={ds} unit={du}"
        );
        for (ref_name, re, r) in [("interp", ie, &i), ("non-inlined", ne, &n)] {
            assert_eq!(re, je, "{name} vs {ref_name}: exit mismatch");
            assert_eq!(
                r.rip, j.rip,
                "{name} vs {ref_name}: EIP mismatch {:#x} vs {:#x}",
                r.rip, j.rip
            );
            assert_eq!(
                r.gpr[4], j.gpr[4],
                "{name} vs {ref_name}: ESP mismatch {:#x} vs {:#x}",
                r.gpr[4], j.gpr[4]
            );
            assert_eq!(
                r.rflags() & ARITH,
                j.rflags() & ARITH,
                "{name} vs {ref_name}: EFLAGS mismatch {:#x} vs {:#x}",
                r.rflags(),
                j.rflags()
            );
            assert_eq!(r.gpr[..8], j.gpr[..8], "{name} vs {ref_name}: GPR mismatch");
        }
    }
}

#[test]
fn i386_ring_stays_balanced_under_engine_config() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let cfg = Config {
        count_ind: true,
        ..testkit::i386_engine_config()
    };
    assert!(cfg.call_inline && cfg.call_inline_big == 0);
    let off = Config {
        call_inline: false,
        call_inline_unit: false,
        ..cfg
    };
    let cfg_t1 = units_off(cfg);
    let off_t1 = Config {
        call_inline: false,
        ..cfg_t1
    };
    let code = assemble32(
        "mov $1000,%ecx; 1: call Lb; dec %ecx; jnz 1b",
        "Lb: call Lc; test %eax,%eax; jz 2f; inc %edx; 2: ret; Lc: lea 1(%eax),%eax; ret",
    );
    let data = vec![0u8; 0x9000];
    let case = Case {
        name: "ring32_engine",
        code: &code,
        data: &data,
        snap: snap32(0x202),
        flag_mask: ARITH,
    };
    let want = testkit::run_emulated32(
        &case,
        Mode::Interp,
        Config {
            bits32: true,
            ..Config::default()
        },
    )
    .expect("interp");

    // Engine default config: Lb forms a function unit and inlines Lc via CALLINL-U.
    let p0 = ic::STUB_PROBES.load(SeqCst);
    let got_off = testkit::run_emulated32(&case, Mode::Jit, off).expect("jit off");
    let probes_off = ic::STUB_PROBES.load(SeqCst) - p0;
    let diff_off = testkit::diff(&want, &got_off, ARITH);
    assert!(diff_off.is_empty(), "ring32_engine [off]:\n{diff_off}");

    let p1 = ic::STUB_PROBES.load(SeqCst);
    let s0 = CALLINL_SITES.load(SeqCst);
    let u0 = CALLINL_UNIT_SITES.load(SeqCst);
    let m0 = CALLINL_MISSES.load(SeqCst);
    let um0 = CALLINL_UNIT_MISSES.load(SeqCst);
    let got_on = testkit::run_emulated32(&case, Mode::Jit, cfg).expect("jit on");
    let probes_on = ic::STUB_PROBES.load(SeqCst) - p1;
    let ds = CALLINL_SITES.load(SeqCst) - s0;
    let du = CALLINL_UNIT_SITES.load(SeqCst) - u0;
    let dm = CALLINL_MISSES.load(SeqCst) - m0;
    let dum = CALLINL_UNIT_MISSES.load(SeqCst) - um0;

    let diff = testkit::diff(&want, &got_on, ARITH);
    assert!(
        diff.is_empty(),
        "ring32_engine [i386_engine_config]:\n{diff}"
    );
    assert!(
        ds >= 1,
        "ring32_engine [i386_engine_config]: expected CALLINL/CALLINL-U inline of Lc inside Lb, got total={ds} unit={du}"
    );
    assert_eq!(
        dm + dum,
        0,
        "ring32_engine [i386_engine_config]: unexpected guard misses tier1={dm} unit={dum}"
    );
    assert!(
        probes_on <= probes_off && probes_on < 50,
        "ring32_engine [i386_engine_config]: indirect stub probes off={probes_off} on={probes_on}"
    );

    // Same engine config with function units disabled: isolates tier-1 CALLINL of Lc inside Lb.
    let p2 = ic::STUB_PROBES.load(SeqCst);
    let got_off_t1 = testkit::run_emulated32(&case, Mode::Jit, off_t1).expect("jit off units-off");
    let probes_off_t1 = ic::STUB_PROBES.load(SeqCst) - p2;
    let diff_off_t1 = testkit::diff(&want, &got_off_t1, ARITH);
    assert!(
        diff_off_t1.is_empty(),
        "ring32_engine [off, units-off]:\n{diff_off_t1}"
    );

    let p3 = ic::STUB_PROBES.load(SeqCst);
    let s1 = CALLINL_SITES.load(SeqCst);
    let u1 = CALLINL_UNIT_SITES.load(SeqCst);
    let m1 = CALLINL_MISSES.load(SeqCst);
    let um1 = CALLINL_UNIT_MISSES.load(SeqCst);
    let got_t1 = testkit::run_emulated32(&case, Mode::Jit, cfg_t1).expect("jit units-off");
    let probes_t1 = ic::STUB_PROBES.load(SeqCst) - p3;
    let ds_t1 = CALLINL_SITES.load(SeqCst) - s1;
    let du_t1 = CALLINL_UNIT_SITES.load(SeqCst) - u1;
    let dm_t1 = CALLINL_MISSES.load(SeqCst) - m1;
    let dum_t1 = CALLINL_UNIT_MISSES.load(SeqCst) - um1;

    let diff_t1 = testkit::diff(&want, &got_t1, ARITH);
    assert!(diff_t1.is_empty(), "ring32_engine [units-off]:\n{diff_t1}");
    assert!(
        ds_t1 > du_t1 && du_t1 == 0,
        "ring32_engine [units-off]: expected tier-1 CALLINL inline of Lc inside Lb, got total={ds_t1} unit={du_t1}"
    );
    assert_eq!(
        dm_t1 + dum_t1,
        0,
        "ring32_engine [units-off]: unexpected guard misses tier1={dm_t1} unit={dum_t1}"
    );
    assert!(
        probes_t1 <= probes_off_t1 && probes_t1 < 50,
        "ring32_engine [units-off]: indirect stub probes off={probes_off_t1} on={probes_t1}"
    );
}

#[test]
fn i386_x87_leaf_inlined_and_matches_interpreter() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let cfg = testkit::i386_engine_config();
    assert!(cfg.call_inline && cfg.call_inline_x87 && cfg.call_inline_big == 0);

    let mut data = vec![0u8; 0x9000];
    data[0..8].copy_from_slice(&3.5f64.to_le_bytes());
    data[8..16].copy_from_slice(&2.25f64.to_le_bytes());
    data[16..24].copy_from_slice(&1.125f64.to_le_bytes());

    let cases = [
        (
            "x87_arith_leaf",
            "call Lx; add $1,%eax",
            "Lx: fldl (%ebx); fmull 8(%ebx); faddl 16(%ebx); fstpl 24(%ebx); ret",
        ),
        (
            "x87_zone_across_inlined_leaf",
            "fld1; call Lx; fstpl 32(%ebx)",
            "Lx: fldl (%ebx); faddp %st(0),%st(1); ret",
        ),
    ];

    let mut x87_sites = 0u64;
    for (name, body, funcs) in cases {
        let code = assemble32(body, funcs);
        let case = Case {
            name,
            code: &code,
            data: &data,
            snap: snap32(0x202),
            flag_mask: ARITH,
        };
        let want = testkit::run_emulated32(
            &case,
            Mode::Interp,
            Config {
                bits32: true,
                ..Config::default()
            },
        )
        .expect("interp");
        let s0 = CALLINL_SITES.load(SeqCst);
        let u0 = CALLINL_UNIT_SITES.load(SeqCst);
        let x0 = CALLINL_X87_SITES.load(SeqCst);
        let got = testkit::run_emulated32(&case, Mode::Jit, cfg).expect("jit");
        let ds = CALLINL_SITES.load(SeqCst) - s0;
        let du = CALLINL_UNIT_SITES.load(SeqCst) - u0;
        let dx = CALLINL_X87_SITES.load(SeqCst) - x0;
        assert!(
            ds > du && dx > 0,
            "{name}: expected tier-1 x87 leaf inline under i386_engine_config, got total={ds} unit={du} x87={dx}"
        );
        x87_sites += dx;
        let diff = testkit::diff(&want, &got, ARITH);
        assert!(diff.is_empty(), "{name}:\n{diff}");
    }
    assert!(
        x87_sites >= 2,
        "expected >= 2 x87 leaf sites, got {x87_sites}"
    );
}
