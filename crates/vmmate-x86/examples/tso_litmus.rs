//! Message-passing litmus test for the JIT's memory-ordering strategies: one guest thread
//! stores data then a flag, another loads the flag then the data. Under x86 TSO the reader can
//! never see a flag newer than the data; on the weakly ordered host it can unless the
//! translation orders the accesses. Prints violations and time per strategy.
//!
//! `cargo run --release -p vmmate-x86 --example tso_litmus [iterations]`

use std::time::Instant;

use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Mode};

const WRITER: &str = "_w:\n mov $1,%eax\n1:\n mov %rax,(%rdi)\n mov %rax,64(%rdi)\n inc %rax\n cmp %rcx,%rax\n jbe 1b\n_we:\n";
const READER: &str = "_r:\n xor %r8d,%r8d\n1:\n mov 64(%rsi),%rax\n mov (%rsi),%rdx\n cmp %rax,%rdx\n jae 2f\n inc %r8\n2:\n dec %rcx\n jnz 1b\n_re:\n";
/// The same through an RBP-based frame-style slot (RBP is not stack-exempt).
const WRITER_RBP: &str = "_w:\n mov %rdi,%rbp\n mov $1,%eax\n1:\n mov %rax,(%rbp)\n mov %rax,64(%rbp)\n inc %rax\n cmp %rcx,%rax\n jbe 1b\n_we:\n";
const READER_RBP: &str = "_r:\n mov %rsi,%rbp\n xor %r8d,%r8d\n1:\n mov 64(%rbp),%rax\n mov (%rbp),%rdx\n cmp %rax,%rdx\n jae 2f\n inc %r8\n2:\n dec %rcx\n jnz 1b\n_re:\n";
/// The same with the data written and read through 128-bit SSE accesses (the flag stays scalar).
const WRITER_SSE: &str = "_w:\n mov $1,%eax\n1:\n movq %rax,%xmm0\n movdqu %xmm0,(%rdi)\n mov %rax,64(%rdi)\n inc %rax\n cmp %rcx,%rax\n jbe 1b\n_we:\n";
const READER_SSE: &str = "_r:\n xor %r8d,%r8d\n1:\n mov 64(%rsi),%rax\n movdqu (%rsi),%xmm0\n movq %xmm0,%rdx\n cmp %rax,%rdx\n jae 2f\n inc %r8\n2:\n dec %rcx\n jnz 1b\n_re:\n";

fn run(code: &[u8], cfg: Config, setup: impl FnOnce(&mut CpuState)) -> CpuState {
    if cfg.tso == Tso::Hardware && !vmmate_x86::jit::enable_hw_tso() {
        eprintln!(
            "hardware TSO unavailable (needs the cross-architecture entitlement): plain accesses"
        );
    }
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    let base = code.as_ptr() as u64;
    emu.add_exit(base + code.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = base;
    setup(&mut cpu);
    // SAFETY: the code buffer and the shared line outlive the run; nothing else is touched.
    unsafe { emu.run(&mut cpu) };
    cpu
}

fn main() {
    let n: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000_000);
    println!(
        "| data access | strategy | violations (reader saw flag > data) | reader loads | wall ms |"
    );
    println!("|---|---|---|---|---|");
    for (kind, wsrc, rsrc) in [
        ("scalar", WRITER, READER),
        ("scalar via rbp", WRITER_RBP, READER_RBP),
        ("sse", WRITER_SSE, READER_SSE),
    ] {
        let w = testkit::assemble(wsrc).expect("assemble");
        let r = testkit::assemble(rsrc).expect("assemble");
        let wcode = w.func("w").to_vec();
        let rcode = r.func("r").to_vec();
        for (name, tso, vec_fence, vec_plain) in [
            ("none", Tso::None, false, false),
            ("rcpc (LDAPUR/STLUR)", Tso::Rcpc, false, false),
            ("rcpc, vectors plain", Tso::Rcpc, false, true),
            ("rcpc + vector DMB ISHLD/ISHST", Tso::Rcpc, true, false),
            ("acq-rel (LDAR/STLR)", Tso::AcqRel, false, false),
            ("fence (DMB)", Tso::Fence, false, false),
            (
                "hardware TSO (thread_set_x86_64_compat)",
                Tso::Hardware,
                false,
                false,
            ),
        ] {
            let shared = vec![0u64; 32];
            let line = shared.as_ptr() as u64;
            let cfg = Config {
                tso,
                vec_fence,
                vec_plain,
                ..Config::default()
            };
            let t = Instant::now();
            let (wc, rc) = (wcode.clone(), rcode.clone());
            let writer = std::thread::spawn(move || {
                run(&wc, cfg, |c| {
                    c.gpr[7] = line;
                    c.gpr[1] = n;
                })
            });
            let reader = std::thread::spawn(move || {
                run(&rc, cfg, |c| {
                    c.gpr[6] = line;
                    c.gpr[1] = n;
                })
            });
            writer.join().expect("writer");
            let rcpu = reader.join().expect("reader");
            println!(
                "| {kind} | {name} | {} | {n} | {:.1} |",
                rcpu.gpr[8],
                t.elapsed().as_secs_f64() * 1e3
            );
            drop(shared);
        }
    }
}
