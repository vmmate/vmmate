//! OPT-NANACC2 (Config::nan_acc2) beside smc_fault: a deferred run whose only NaN is in its
//! second accumulator (v30), followed by a store into its own block. A run writes no memory
//! (defer.rs `class`), so the store comes after the run's check: the check folds v30 in, the
//! rollback gives x86's NaN, and the self-write is resolved outside any run (smc_fault's
//! run-table exit, X87_SMC_DEOPTS, stays an x87 run's; it reads both accumulators for a
//! deferred run's row). The block ends as with one accumulator and as with a check per operation.
//!
//! Its own test binary: the guest-fault handlers and SMC tracking are process-wide.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{Config, DEFER_RUNS, JitThread, SharedJit, fault, smc};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Exit};

fn code_of(body: &str) -> Vec<u8> {
    let o = testkit::assemble(&format!(
        ".globl _t\n_t:\n{}\n.globl _end\n_end:\n",
        body.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{body}: {e}"));
    o.text[o.sym("t")..o.sym("end")].to_vec()
}

fn map() -> u64 {
    let ps = smc::page_size() as usize;
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ps,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

#[test]
fn a_nan_in_the_second_accumulator_then_a_self_write() {
    smc::enable();
    fault::install_guest_faults();
    // (the 2nd checked operation, ACC2's, makes the run's only NaN: 0 * inf in lane 5; the
    // movb patches the mov's immediate)
    let code = code_of(
        "vmulps %ymm1,%ymm2,%ymm3; vmulps %ymm4,%ymm5,%ymm6; vmulps %ymm7,%ymm8,%ymm9; \
         movb %bl, 1f+1(%rip); 1: mov $1, %ecx; nop",
    );
    let one = 0x3f80_0000_3f80_0000u64;
    let mut ends = Vec::new();
    for (name, cfg) in [
        ("one accumulator", Config::default()),
        (
            "nan_acc2",
            Config {
                nan_acc2: true,
                ..Config::default()
            },
        ),
        (
            "no defer",
            Config {
                nan_defer: false,
                ..Config::default()
            },
        ),
    ] {
        let m = map();
        for (i, &c) in code.iter().enumerate() {
            // SAFETY: inside our mapping (written before any translation of it).
            unsafe { std::ptr::write_volatile((m + i as u64) as *mut u8, c) };
        }
        let end = m + code.len() as u64;
        let j = SharedJit::new(cfg);
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.rip = m;
        for k in 1..10 {
            cpu.xmm[k] = [one, one];
            cpu.ymmh[k] = [one, one];
        }
        cpu.ymmh[4][0] = 0x7f80_0000 << 32 | one & 0xffff_ffff;
        cpu.ymmh[5][0] = one & 0xffff_ffff;
        cpu.gpr[reg::RBX] = 0x29;
        let (r0, d0) = (
            DEFER_RUNS.load(Relaxed),
            fault::X87_SMC_DEOPTS.load(Relaxed),
        );
        // SAFETY: the code above is ours; it touches no other memory.
        let exit = unsafe { th.run(&mut cpu) };
        assert_eq!(exit, Exit::Boundary(end), "{name}");
        assert!(
            !cfg.nan_defer || DEFER_RUNS.load(Relaxed) > r0,
            "{name}: no deferred run"
        );
        assert_eq!(
            fault::X87_SMC_DEOPTS.load(Relaxed),
            d0,
            "{name}: a store inside a deferred run"
        );
        ends.push((cpu.gpr[reg::RCX], cpu.xmm, cpu.ymmh, cpu.mxcsr));
    }
    assert_eq!(ends[0], ends[1]);
    assert_eq!(ends[1], ends[2]);
    // the patched immediate, x86's NaN (negative, quiet) in lane 5 of ymm6, its other lanes 1.0
    let (rcx, xmm, ymmh, _) = ends[1];
    assert_eq!(rcx, 0x29);
    assert_eq!(xmm[6], [one, one]);
    assert_eq!(ymmh[6], [0xffc0_0000 << 32 | one & 0xffff_ffff, one]);
}
