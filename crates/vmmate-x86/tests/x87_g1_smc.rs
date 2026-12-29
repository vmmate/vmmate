//! `Config::x87_g1`: a store into its own block from an integer instruction inside an
//! x87 run's pass (smc_fault's self-write exit). The pass holds the run's x87 state in
//! its registers, so the fault leaves through the run's stub and the per-op code writes again;
//! the block ends as it does without G1.
//!
//! Its own test binary: the guest-fault handlers are process-wide.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, fault, smc};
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
fn x87_g1_self_write_leaves_through_the_stub() {
    smc::enable();
    fault::install_guest_faults();
    let code = code_of(
        "fldcw 32(%rdi); flds (%rdi); fmuls 4(%rdi); movb %bl, 1f+1(%rip); fadds 8(%rdi); \
         fstps 16(%rdi); 1: mov $1, %ecx; nop",
    );
    let t1 = Config::default().with_levers("x87_t1").unwrap();
    let allon = Config {
        native_fpcr: true,
        fault_flags: true,
        x87_f64: true,
        x87_static: true,
        x87_static_arith: true,
        x87_short: true,
        ..t1.with_levers("every").unwrap()
    };
    let mut ends = Vec::new();
    // (the third arm runs the pass outside the x87 zone, under FTZ|DAZ)
    for (g1, zone) in [(false, false), (true, false), (true, true)] {
        let m = map();
        for (i, &c) in code.iter().enumerate() {
            // SAFETY: inside our mapping (written before any translation of it).
            unsafe { std::ptr::write_volatile((m + i as u64) as *mut u8, c) };
        }
        let mut data = [0u32; 16];
        data[0] = 1.5f32.to_bits();
        data[1] = 2.0f32.to_bits();
        data[2] = 0.25f32.to_bits();
        data[8] = 0x27f;
        let mut stack = [0u64; 64];
        let end = m + code.len() as u64;
        let j = SharedJit::new(Config {
            x87_g1: g1,
            x87_range: zone,
            x87_neon: zone,
            x87_neon_zone: zone,
            ..allon
        });
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.rip = m;
        cpu.gpr[reg::RSP] = stack.as_mut_ptr() as u64 + 8 * 56;
        cpu.gpr[reg::RDI] = data.as_mut_ptr() as u64;
        cpu.gpr[reg::RBX] = 0x29;
        cpu.mxcsr = 0x9fc0;
        let (r0, d0, z0) = (
            jit::X87_G1_RUNS.load(Relaxed),
            fault::X87_SMC_DEOPTS.load(Relaxed),
            jit::X87_NEON_ZONE_RUNS.load(Relaxed),
        );
        // SAFETY: the code, data and stack above are ours.
        let exit = unsafe { th.run(&mut cpu) };
        assert_eq!(exit, Exit::Boundary(end), "g1 {g1}");
        if g1 {
            assert!(
                jit::X87_G1_RUNS.load(Relaxed) > r0,
                "no run with the store inside"
            );
            assert!(
                fault::X87_SMC_DEOPTS.load(Relaxed) > d0,
                "the self-write did not leave through the run's stub"
            );
        }
        if zone {
            assert!(
                jit::X87_NEON_ZONE_RUNS.load(Relaxed) > z0,
                "no zone-free run"
            );
        }
        ends.push((cpu.gpr[reg::RCX], f32::from_bits(data[4]), cpu.mxcsr));
    }
    assert_eq!(ends[0], ends[1]);
    assert_eq!(ends[1], ends[2]);
    // the patched immediate, and 1.5 * 2 + 0.25
    assert_eq!((ends[1].0, ends[1].1), (0x29, 3.25));
}
