//! OPT-X64 LOOPSTEADY with the x64 Config the engine runs (`x64_config`, an
//! unset environment: every switch on by default, NZCV-CARRIER, STATEMAP, FLAGS2, YWB, FLAGX,
//! the MMX levers and LOOPSTEADY together), as process_jit builds it, hardware-TSO fallback
//! included. The kernel, fault and suspend tests are vmmate-x86's (loop_steady/common.rs).

#[path = "../../vmmate-x86/tests/loop_steady/common.rs"]
#[allow(
    dead_code,
    reason = "the lever list is vmmate-x86's; this test runs the engine Config alone"
)]
mod common;

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{Config, SharedJit, Tso, UNITS_FORMED, fault};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// The engine's x64 Config alone.
fn configs() -> Vec<(String, Config)> {
    let mut c = vmmate_xtajit::x64_config();
    if c.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        c.tso = Tso::Rcpc;
    }
    assert!(
        c.loop_steady && c.flags2 && c.statemap && c.fault_flags,
        "the engine's Config runs LOOPSTEADY: {c:?}"
    );
    vec![("engine".to_string(), c)]
}

/// Under `x64_config()` with units enabled: a multi-block `entry_live` unit
/// loop takes its `Join(0)` back-edge carrier from host NZCV (0 compares/adcs/sbcs on the back
/// edge) and matches the interpreter when the loop head reads CF first and when it faults on
/// iteration 2 right after `Join(0)`.
#[test]
fn unit_loop_under_x64_config_keeps_carrier_from_nzcv() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let mut cfg = vmmate_xtajit::x64_config();
    if cfg.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        cfg.tso = Tso::Rcpc;
    }
    cfg.unit_cap = 64;
    // (x64_config() sets unit_heat = 16: form the unit on the first translation / 5-6 iteration runs)
    cfg.unit_heat = 0;
    // (x64's carrier is off by default since 37829ef028: pin the engine config with it turned on)
    cfg.nzcv_carrier = true;

    let re_cmp = |x: u32| {
        x & 0x1f == 0x1f
            && (matches!(x & 0x7f20_0000, 0x6b00_0000 | 0x2b00_0000)
                || matches!(x & 0x7f80_0000, 0x7100_0000 | 0x3100_0000)
                || (x & 0x3fe0_fc00) == 0x3a00_0000)
    };
    let bcond_target = |w: &[u32], k: usize| -> Option<usize> {
        let x = w[k];
        if x & 0xff00_0010 != 0x5400_0000 {
            return None;
        }
        let off = ((x as i32) << 8 >> 13) as isize;
        usize::try_from(k as isize + off).ok()
    };

    // Word-count check via SharedJit translation for both head-reads-CF and faulting-head units
    let w = testkit::window();
    for unit_src in [
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: dec %ecx; jne 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: sbb $1,%ecx; jg 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: adc $-2,%ecx; jg 1b; adc $0,%ebx; ret",
        "1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: add $-1,%ecx; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: sbb $1,%ecx; jg 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: dec %ecx; jne 1b; adc $0,%ebx; ret",
        "1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: adc $-2,%ecx; jg 1b; adc $0,%ebx; ret",
    ] {
        let obj = testkit::assemble(&format!("_p:\n{}\n_e:\n", unit_src.replace("; ", "\n")))
            .expect("assemble");
        let code = obj.func("p");
        // SAFETY: the window is mapped RW for the process and serialized by testkit::lock().
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let u0 = UNITS_FORMED.load(Relaxed);
        let sj = SharedJit::new(cfg);
        let mut g = sj.lock();
        let ws = vmmate_x86::jit::test_translate_code(&mut g, w.code)
            .expect("unit")
            .0;
        drop(g);
        assert!(
            UNITS_FORMED.load(Relaxed) > u0,
            "x64_config(unit_cap=64) formed no unit for {unit_src}"
        );
        let b0 = (0..ws.len())
            .find(|&k| ws[k] >> 26 == 0b000101 && ((ws[k] as i32) << 6 >> 6) == -(k as i32))
            .unwrap_or_else(|| panic!("no B 0 in unit {unit_src}: {ws:08x?}"));
        let skip = (0..b0)
            .rev()
            .find(|&k| bcond_target(&ws, k) == Some(b0 + 1))
            .unwrap_or_else(|| panic!("no skip B.cond before B 0 in unit {unit_src}: {ws:08x?}"));
        let n = ws[skip + 1..b0].iter().filter(|&&x| re_cmp(x)).count();
        assert_eq!(
            n, 0,
            "Join(0) back edge emitted {n} compares for {unit_src}: {ws:08x?}"
        );
    }

    // Interpreter comparison: indirect jump enters the unit at `1:` so `1:` is segment 0
    // (`Join(0)`), loop head reads CF first (`adc $0,%r10d`), and fault runs fault on iteration 1
    // right after `Join(0)`.
    for (fault_head, body) in [
        (
            false,
            "stc; mov $6,%ecx; mov $0x80000000,%eax; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: dec %ecx; jne 1b; adc $0,%ebx; pushf; pop %r13",
        ),
        (
            false,
            "mov $6,%ecx; mov $0x80000000,%eax; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: sbb $1,%ecx; jg 1b; adc $0,%ebx; pushf; pop %r13",
        ),
        (
            false,
            "mov $6,%ecx; mov $0x80000000,%eax; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: adc $-2,%ecx; jg 1b; adc $0,%ebx; pushf; pop %r13",
        ),
        (
            false,
            "mov $6,%ecx; mov %rbp,%rdi; lea 1f(%rip),%r15; jmp *%r15; 1: adc $0,%r10d; mov (%rdi),%edx; test $1,%cl; jz 2f; add $3,%eax; 2: add $-1,%ecx; jne 1b; adc $0,%ebx; pushf; pop %r13",
        ),
        (
            true,
            "mov $5,%ecx; mov $0x80000000,%eax; mov %rbp,%rdi; mov $0x10,%r11; lea 1f(%rip),%r15; jmp *%r15; 1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: sbb $1,%ecx; jg 1b; adc $0,%ebx",
        ),
        (
            true,
            "mov $5,%ecx; mov $0x80000000,%eax; mov %rbp,%rdi; mov $0x10,%r11; lea 1f(%rip),%r15; jmp *%r15; 1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: dec %ecx; jne 1b; adc $0,%ebx",
        ),
        (
            true,
            "mov $5,%ecx; mov $0x80000000,%eax; mov %rbp,%rdi; mov $0x10,%r11; lea 1f(%rip),%r15; jmp *%r15; 1: mov (%rdi),%edx; mov %r11,%rdi; test $1,%cl; jz 2f; add $0x80000000,%eax; 2: adc $-2,%ecx; jg 1b; adc $0,%ebx",
        ),
    ] {
        let obj = testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
            .expect("assemble");
        let code = obj.func("p");
        let mut init = CpuState::new();
        init.rip = w.code;
        init.gpr[4] = w.data + 0x8000;
        init.gpr[5] = w.data + 0x4000;
        init.set_rflags(0x202);
        init.mxcsr = 0x1f80;
        let run = |mode: Mode, c: Config| -> (Exit, CpuState) {
            // SAFETY: window is RW and locked by testkit::lock().
            unsafe {
                std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
                std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
                std::ptr::write_bytes(w.data as *mut u8, 0x5a, 0x10000);
            }
            let mut emu = Emulator::with_config(mode, c);
            emu.add_exit(w.code + code.len() as u64);
            let mut cpu = Box::new(init.clone());
            // SAFETY: guest code and data reside in the locked test window.
            let exit = unsafe { emu.run(&mut cpu) };
            (exit, *cpu)
        };
        let (o_mode, o_cfg) = if fault_head {
            (
                Mode::Jit,
                Config {
                    interp_only: true,
                    ..Config::default()
                },
            )
        } else {
            (Mode::Interp, Config::default())
        };
        let (oe, oc) = run(o_mode, o_cfg);
        if fault_head {
            assert!(
                matches!(oe, Exit::Fault(_)),
                "{body}: expected fault, got {oe:x?}"
            );
        }
        let u0 = UNITS_FORMED.load(Relaxed);
        let (je, jc) = run(Mode::Jit, cfg);
        assert!(
            UNITS_FORMED.load(Relaxed) > u0,
            "{body}: formed no unit during run"
        );
        assert_eq!(je, oe, "fault_head={fault_head} {body}");
        assert_eq!(jc.rip, oc.rip, "rip fault_head={fault_head} {body}");
        assert_eq!(jc.gpr, oc.gpr, "gpr fault_head={fault_head} {body}");
        assert_eq!(
            jc.rflags(),
            oc.rflags(),
            "rflags fault_head={fault_head} {body}: jit={:#x} oracle={:#x}",
            jc.rflags(),
            oc.rflags()
        );
    }
}
