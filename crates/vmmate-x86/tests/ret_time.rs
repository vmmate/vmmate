//! XLAT-LINK ret cost on this host: what a guest CALL and RET cost in generated code,
//! against the same loop without the call, for a return the ring predicts (hit), one it does
//! not (a RET to an address pushed by hand: the ring's pop mismatches and the indirect lookup
//! runs), and an indirect JMP for scale. Each kernel is timed as (2n - n) iterations in a fresh
//! JIT, best of RET_TIME_REPS. Ignored: a benchmark. RET_TIME_ITERS (default 5,000,000),
//! RET_TIME_LEVERS (default every,ic,dispatch2,call_cont), RET_TIME_REPS (default 5).

#![cfg(target_arch = "aarch64")]

use std::time::Instant;
use vmmate_x86::jit::{Config, SharedJit, fault};
use vmmate_x86::{CpuState, Emulator, Exit, testkit};

/// (name, loop body, functions after the loop; RBX = data, the loop counter is RCX)
const KERNELS: &[(&str, &str, &str)] = &[
    ("none", "lea 1(%rdx),%rdx", ""),
    ("hit", "call Lf", "Lf: lea 1(%rdx),%rdx; ret"),
    (
        "hit_load",
        "call Lg",
        "Lg: mov (%rbx),%eax; add %eax,%edx; ret",
    ),
    (
        "hit_deep4",
        "call L1",
        "L1: call L2; ret; L2: call L3; ret; L3: call L4; ret; L4: lea 1(%rdx),%rdx; ret",
    ),
    (
        "miss",
        "lea 8f(%rip),%rsi; push %rsi; ret; 8: lea 1(%rdx),%rdx",
        "",
    ),
    (
        "jmp_ind",
        "lea 8f(%rip),%rsi; jmp *%rsi; 8: lea 1(%rdx),%rdx",
        "",
    ),
];

fn source(body: &str, funcs: &str) -> String {
    format!(
        ".globl _p\n_p:\nxor %edx,%edx\nmovl $1,(%rbx)\n1:\n{}\ndec %rcx\njnz 1b\njmp 7f\n{}\n7:\nxor %eax,%eax\n.globl _e\n_e:\n",
        body.replace("; ", "\n"),
        funcs.replace("; ", "\n")
    )
}

/// A fresh 64 KiB read/write mapping (data at +0, stack below +0xc000; left mapped).
fn mapping() -> u64 {
    // SAFETY: a fresh anonymous mapping.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x10000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    p as u64
}

/// One run of iters iterations in a fresh JIT: (seconds, RDX).
fn once(code: u64, len: u64, data: u64, cfg: Config, iters: u64) -> (f64, u64) {
    let shared = SharedJit::new(cfg);
    let mut emu = Emulator::with_shared(shared.clone());
    emu.add_exit(code + len);
    let mut cpu = CpuState::new();
    cpu.rip = code;
    cpu.gpr[1] = iters;
    cpu.gpr[3] = data;
    cpu.gpr[4] = data + 0xc000;
    cpu.mxcsr = 0x1f80;
    let t = Instant::now();
    // SAFETY: the code touches the data mapping alone.
    let e = unsafe { emu.run(&mut cpu) };
    let dt = t.elapsed().as_secs_f64();
    assert!(matches!(e, Exit::Boundary(_)), "{e:?}");
    (dt, cpu.gpr[2])
}

#[test]
#[ignore = "a benchmark (XLAT-LINK ret cost on this host)"]
fn ret_time() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let iters: u64 = env("RET_TIME_ITERS", "5000000")
        .parse()
        .expect("RET_TIME_ITERS");
    let reps: usize = env("RET_TIME_REPS", "5").parse().expect("RET_TIME_REPS");
    let levers = env("RET_TIME_LEVERS", "every,ic,dispatch2,call_cont");
    let base = Config::default().with_levers(&levers).expect("levers");
    let arms = [
        ("base", base),
        (
            "ringfault",
            Config {
                ring_fault: true,
                ..base
            },
        ),
    ];
    let data = mapping();
    for &(name, body, funcs) in KERNELS {
        let obj = testkit::assemble(&source(body, funcs)).expect("assemble");
        let (p, e) = (obj.sym("p"), obj.sym("e"));
        let bytes = obj.text[p..e].to_vec();
        let code = mapping();
        // SAFETY: the fresh mapping.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), code as *mut u8, bytes.len()) };
        let len = bytes.len() as u64;
        let mut line = format!("ret_time {name:<10}");
        for &(arm, cfg) in &arms {
            let mut best = f64::MAX;
            for _ in 0..reps {
                let (t1, r1) = once(code, len, data, cfg, iters);
                let (t2, r2) = once(code, len, data, cfg, 2 * iters);
                assert_eq!(
                    (r1, r2),
                    (iters, 2 * iters),
                    "{name} [{arm}]: the kernel's count"
                );
                best = best.min((t2 - t1) / iters as f64 * 1e9);
            }
            line += &format!("  {arm} {best:7.3} ns");
        }
        eprintln!("{line}  (ns/iter, levers {levers})");
    }
}
