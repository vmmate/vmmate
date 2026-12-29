//! TGAP kernels (x64 forms) in the x64 translator with the engine's
//! configuration (`vmmate_xtajit::x64_config`, so `VMMATE_X86_*` switches apply): ns per
//! guest instruction of each kernel's loop, and the host words of the loop's translation (the
//! block entered at the loop head). The words do not move with host load; the times do, so
//! compare times only at low load and within one build (A/Bs of a
//! switch off against on).
//!
//!   cargo run --release -p vmmate-xtajit --example gapbench -- [filter]
//!
//! `VMMATE_X86_JIT_DUMP=1` prints each translation to stderr, as in the engine.

use std::time::Instant;

use vmmate_x86::jit::Tso;
use vmmate_x86::testkit::{self, Snap};
use vmmate_x86::{Emulator, Exit, Mode};

const ITERS: u64 = 1_000_000;

/// (name, guest instructions in the body, body). RSI points at zeroed data, RSP at a stack
/// inside it; the loop counter is R15.
const KERNELS: &[(&str, u64, &str)] = &[
    (
        "rmw_mem_alu",
        8,
        "addl %ecx,64(%rsi); incl 68(%rsi); orl $1,72(%rsi); xorl %edx,76(%rsi); addl %ecx,64(%rsi); incl 68(%rsi); orl $1,72(%rsi); xorl %edx,76(%rsi)",
    ),
    (
        "global_var_inc_call",
        8,
        "call 21f; jmp 22f; 21: incl 64(%rsi); ret; 22: call 23f; jmp 24f; 23: incl 68(%rsi); ret; 24:",
    ),
    (
        "rmw_add_sub",
        8,
        "addl %ecx,64(%rsi); subl %edx,68(%rsi); addl $3,72(%rsi); subq %rcx,80(%rsi); addl %ecx,64(%rsi); subl %edx,68(%rsi); addl $3,72(%rsi); subq %rcx,80(%rsi)",
    ),
    (
        "rmw_logic",
        8,
        "orl %ecx,64(%rsi); andl $-2,68(%rsi); xorl %edx,72(%rsi); orq $1,80(%rsi); orl %ecx,64(%rsi); andl $-2,68(%rsi); xorl %edx,72(%rsi); orq $1,80(%rsi)",
    ),
    (
        "incdec_mem",
        8,
        "incl 64(%rsi); decl 68(%rsi); incq 72(%rsi); decl 80(%rsi); incl 64(%rsi); decl 68(%rsi); incq 72(%rsi); decl 80(%rsi)",
    ),
    (
        "pushf_popf",
        8,
        "pushfq; popfq; pushfq; popfq; pushfq; popfq; pushfq; popfq",
    ),
    (
        "lahf_sahf",
        20,
        "cmpl %ecx,%edx; lahf; incl %ebx; sahf; adcl $0,%ebx; cmpl %ecx,%edx; lahf; incl %ebx; sahf; adcl $0,%ebx; cmpl %ecx,%edx; lahf; incl %ebx; sahf; adcl $0,%ebx; cmpl %ecx,%edx; lahf; incl %ebx; sahf; adcl $0,%ebx",
    ),
    (
        "cmp_setcc_cmov",
        16,
        "cmpl %ecx,%eax; setb %dl; cmovbl %ecx,%ebx; addl %edx,%eax; cmpl %ecx,%eax; setb %dl; cmovbl %ecx,%ebx; addl %edx,%eax; cmpl %ecx,%eax; setb %dl; cmovbl %ecx,%ebx; addl %edx,%eax; cmpl %ecx,%eax; setb %dl; cmovbl %ecx,%ebx; addl %edx,%eax",
    ),
    (
        "partial_reg_8_16",
        10,
        "movb %al,%ah; addb %cl,%al; movw %ax,%dx; addw %dx,%bx; movzbl %ah,%ecx; movb %al,%ah; addb %cl,%al; movw %ax,%dx; addw %dx,%bx; movzbl %ah,%ecx",
    ),
    (
        "shld_shrd",
        12,
        "shrdl $5,%edx,%eax; shldl $3,%edx,%ebx; shrdl %cl,%ebx,%eax; shrdl $5,%edx,%eax; shldl $3,%edx,%ebx; shrdl %cl,%ebx,%eax; shrdl $5,%edx,%eax; shldl $3,%edx,%ebx; shrdl %cl,%ebx,%eax; shrdl $5,%edx,%eax; shldl $3,%edx,%ebx; shrdl %cl,%ebx,%eax",
    ),
    (
        "bsf_bsr_bt_bswap",
        10,
        "bsfl %ebx,%ecx; bsrl %ebx,%edx; btl %ecx,%eax; adcl $0,%edx; bswap %eax; bsfl %ebx,%ecx; bsrl %ebx,%edx; btl %ecx,%eax; adcl $0,%edx; bswap %eax",
    ),
    (
        "cmp_test_jcc",
        20,
        "cmpl %ecx,%eax; jne 5f; incl %ebx; 5: testl %edx,%ebx; jz 6f; addl $3,%eax; 6: cmpl %ecx,%eax; jne 7f; incl %ebx; 7: testl %edx,%ebx; jz 8f; addl $3,%eax; 8: cmpl %ecx,%eax; jne 9f; incl %ebx; 9: testl %edx,%ebx; jz 10f; addl $3,%eax; 10: cmpl %ecx,%eax; jne 11f; incl %ebx; 11: testl %edx,%ebx; jz 12f; addl $3,%eax; 12:",
    ),
    (
        "spill_reload_stlf",
        20,
        "movl %eax,8(%rsi); movl 8(%rsi),%ecx; addl %ecx,%eax; movl %eax,12(%rsi); movl 12(%rsi),%eax; movl %eax,8(%rsi); movl 8(%rsi),%ecx; addl %ecx,%eax; movl %eax,12(%rsi); movl 12(%rsi),%eax; movl %eax,8(%rsi); movl 8(%rsi),%ecx; addl %ecx,%eax; movl %eax,12(%rsi); movl 12(%rsi),%eax; movl %eax,8(%rsi); movl 8(%rsi),%ecx; addl %ecx,%eax; movl %eax,12(%rsi); movl 12(%rsi),%eax",
    ),
];

fn main() {
    let filter = std::env::args().nth(1).unwrap_or_default();
    let mut cfg = vmmate_xtajit::x64_config();
    if cfg.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        cfg.tso = Tso::Rcpc;
    }
    vmmate_xtajit::nan_hw_env(&mut cfg);
    let _g = testkit::lock();
    let w = testkit::window();
    println!("{:<20} {:>10} {:>11}", "kernel", "ns/instr", "loop words");
    for &(name, n, body) in KERNELS {
        if !name.contains(filter.as_str()) {
            continue;
        }
        let src = format!(
            ".globl _k\n_k:\nmov ${ITERS},%r15d\n.p2align 4\n1:\n{}\nsub $1,%r15d\njne 1b\nnop\n",
            body.replace("; ", "\n")
        );
        let obj = testkit::assemble(&src).expect("assemble");
        let code = obj.func("k").to_vec();
        let head = w.code + 16;
        let mut best = u128::MAX;
        let mut words = 0;
        for _ in 0..5 {
            // SAFETY: the test window is mapped read/write for the process; we hold
            // testkit::lock(), and the previous run's emulator is gone.
            let (c, d) = unsafe {
                (
                    std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION),
                    std::slice::from_raw_parts_mut(w.data as *mut u8, 0x10000),
                )
            };
            c.fill(0xcc);
            c[..code.len()].copy_from_slice(&code);
            d.fill(0);
            let mut snap = Snap::default();
            snap.gpr[..8].copy_from_slice(&[
                3,
                7,
                9,
                0x77,
                w.data + 0x8000,
                0,
                w.data,
                w.data + 0x400,
            ]);
            snap.rflags = 0x202;
            snap.mxcsr = 0x1f80;
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            let end = w.code + code.len() as u64 - 1;
            emu.add_exit(end);
            let mut cpu = snap.to_cpu(w.code);
            let t = Instant::now();
            // SAFETY: the kernel touches only the window's code and data.
            let exit = unsafe { emu.run(&mut cpu) };
            best = best.min(t.elapsed().as_nanos());
            assert!(
                matches!(exit, Exit::Boundary(a) if a == end),
                "{name}: {exit:?}"
            );
            words = emu
                .jit_block_hosts()
                .iter()
                .filter(|b| b.0 == head)
                .map(|b| b.2 / 4)
                .max()
                .unwrap_or(0);
        }
        let ns = best as f64 / (ITERS * n) as f64;
        println!("{name:<20} {ns:>10.3} {words:>11}");
    }
}
