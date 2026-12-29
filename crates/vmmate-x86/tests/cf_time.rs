//! F3 cost on this host (X86-ABI-3; the macOS stand-in for scripts/x86-linux-jit-tests.py
//! --cf-bench, whose qemu plugin counts exist on Linux only): the vector, x87 and integer loop
//! kernels of tests/xcodegen.rs that the F3 cost table named, in x64 form, each timed with
//! Config::fault_flags and Config::fp_exceptions off and on (the engine's levers on in every
//! arm), and the host words of the loop's own block up to its back edge (what one iteration
//! executes when the loop is one block). Ignored: a benchmark. CF_TIME_ITERS (default 2,000,000), CF_TIME_LEVERS (default the
//! engine's: every,ic), CF_TIME_REPS (default 5).

#![cfg(target_arch = "aarch64")]

use std::time::Instant;
use vmmate_x86::fpx::Switch;
use vmmate_x86::jit::{self, Config, SharedJit, fault};
use vmmate_x86::{CpuState, Emulator, Exit, testkit};

/// (name, loop body; RBX = data with floats at 0x400.., the loop counter is RCX)
const KERNELS: &[(&str, &str)] = &[
    (
        "slab",
        "mov %ecx,%eax; and $7,%eax; shl $6,%eax; lea 0x400(%rbx,%rax),%rsi; \
         vmovups (%rsi),%ymm0; vmovups 32(%rsi),%ymm1; vsubps %ymm8,%ymm0,%ymm0; \
         vsubps %ymm8,%ymm1,%ymm1; vmulps %ymm9,%ymm0,%ymm0; vmulps %ymm9,%ymm1,%ymm1; \
         vminps %ymm1,%ymm0,%ymm2; vmaxps %ymm1,%ymm0,%ymm3; vmaxps %ymm2,%ymm10,%ymm10; \
         vminps %ymm3,%ymm11,%ymm11; lea 1(%rdx),%rdx",
    ),
    (
        "xform",
        "mov %ecx,%eax; and $15,%eax; shl $4,%eax; vbroadcastss 0x400(%rbx,%rax),%ymm0; \
         vbroadcastss 0x404(%rbx,%rax),%ymm1; vbroadcastss 0x408(%rbx,%rax),%ymm2; \
         vmulps %ymm12,%ymm0,%ymm0; vmulps %ymm13,%ymm1,%ymm1; vmulps %ymm14,%ymm2,%ymm2; \
         vaddps %ymm1,%ymm0,%ymm0; vaddps %ymm2,%ymm0,%ymm0; vaddps %ymm15,%ymm0,%ymm0; \
         mov %ecx,%eax; and $7,%eax; shl $5,%eax; vmovups %ymm0,0xc00(%rbx,%rax); \
         add %eax,%edx",
    ),
    (
        "dot",
        "mov %ecx,%eax; and $7,%eax; shl $5,%eax; vmovups 0x400(%rbx,%rax),%ymm0; \
         vmulps 0x500(%rbx,%rax),%ymm0,%ymm0; vaddps %ymm0,%ymm10,%ymm10; \
         vmulps %ymm0,%ymm9,%ymm1; vaddps %ymm1,%ymm11,%ymm11; inc %edx",
    ),
    (
        "slab_sel",
        "mov %ecx,%eax; and $7,%eax; shl $6,%eax; lea 0x400(%rbx,%rax),%rsi; \
         vmovups (%rsi),%ymm0; vsubps %ymm8,%ymm0,%ymm0; vmulps %ymm9,%ymm0,%ymm0; \
         cmp $0x80,%eax; cmovb %ecx,%edx; setb %r8b; \
         vmaxps %ymm0,%ymm10,%ymm10; vminps %ymm0,%ymm11,%ymm11; \
         movzx %r8b,%eax; add %eax,%edi; lea 1(%rdx),%rdx",
    ),
    (
        "avxbr",
        "vcvtsi2ss %ecx,%xmm4,%xmm4; vbroadcastss %xmm4,%ymm4; vaddps %ymm1,%ymm4,%ymm0; \
         test $1,%cl; jz 2f; vmulps %ymm2,%ymm0,%ymm0; 2: vaddps %ymm0,%ymm3,%ymm3; lea 1(%edx),%edx",
    ),
    (
        "x87lp",
        "fildl 0x400(%rbx); fmul %st(1),%st; fcomi %st(2),%st; jb 2f; fsub %st(2),%st; \
         2: faddp %st,%st(3); fld %st(2); fstpl 0x410(%rbx); lea 1(%edx),%edx; \
         lea -1(%ecx),%eax; mov %eax,0x400(%rbx)",
    ),
    (
        "x87sw",
        "fildl 0x400(%rbx); fcom %st(2); fnstsw %ax; test $1,%ah; jnz 2f; fsub %st(2),%st; \
         2: faddp %st,%st(3); fld %st(2); fstpl 0x410(%rbx); lea 1(%edx),%edx; \
         lea -1(%ecx),%eax; mov %eax,0x400(%rbx)",
    ),
    (
        "cmp3",
        "mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jb 4f; ja 5f; lea 1(%edx),%edx; jmp 2f; \
         4: adc $1,%edx; jmp 2f; 5: lea 3(%edx),%edx; 2:",
    ),
    (
        "tree",
        "mov %ecx,%eax; and $7,%eax; cmp $3,%eax; je 4f; jl 5f; cmp $5,%eax; je 6f; jg 3f; \
         lea 5(%edx),%edx; jmp 2f; 4: lea 1(%edx),%edx; jmp 2f; 5: lea 2(%edx),%edx; jmp 2f; \
         6: lea 3(%edx),%edx; jmp 2f; 3: lea 4(%edx),%edx; 2:",
    ),
    ("cnt", "add %ecx,%edx; mov %edx,0x600(%rbx)"),
];

fn source(body: &str) -> String {
    let mut s = String::from(".globl _p\n_p:\n");
    if body.contains("fild") {
        s.push_str("fninit\nfld1\nfld1\nfld1\n");
    }
    for k in 0..16 {
        s.push_str(&format!("vmovups {:#x}(%rbx),%ymm{k}\n", 0x400 + 32 * k));
    }
    s.push_str("xor %edx,%edx\n.globl _l\n_l:\n");
    s.push_str(&body.replace("; ", "\n"));
    s.push_str("\ndec %rcx\njnz _l\n");
    for k in 0..16 {
        s.push_str(&format!("vmovups %ymm{k},{:#x}(%rbx)\n", 0xe00 + 32 * k));
    }
    s.push_str("xor %eax,%eax\n.globl _e\n_e:\n");
    s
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

/// One run of iters iterations in a fresh JIT: (seconds, RDX, the loop block's words up to and
/// with its back edge, 0 when the loop is not one block).
fn once(
    code: u64,
    len: u64,
    lp: u64,
    data: u64,
    cfg: Config,
    iters: u64,
    dump: Option<String>,
) -> (f64, u64, usize) {
    for k in 0..0x400 / 4 {
        let v = 1.0f32 + ((k * 7 + k / 8) % 61) as f32 / 64.0;
        // SAFETY: inside the data mapping.
        unsafe { ((data + 0x400 + 4 * k) as *mut u32).write(v.to_bits()) };
    }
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
    let stats = emu.jit_stats().unwrap_or_default();
    drop(emu);
    let g = shared.lock();
    if let Some(path) = dump {
        let mut bin = Vec::new();
        let mut map = format!("{stats:?}\n");
        for (rip, end, w) in jit::test_block_code(&g) {
            map += &format!(
                "block {:#x}..{:#x} at byte {:#x}, {} words\n",
                rip - code,
                end - code,
                bin.len(),
                w.len()
            );
            bin.extend(w.iter().flat_map(|x| x.to_le_bytes()));
        }
        std::fs::write(format!("{path}.bin"), bin).expect("dump");
        std::fs::write(format!("{path}.txt"), map).expect("dump");
    }
    let hot = jit::test_block_code(&g)
        .into_iter()
        .find(|b| b.0 == lp)
        .and_then(|(_, _, w)| {
            // the back edge: a B.cond with a negative offset
            w.iter().enumerate().find_map(|(i, &x)| {
                let back = x & 0xff00_0010 == 0x5400_0000 && (x >> 23) & 1 == 1;
                back.then_some(i + 1)
            })
        })
        .unwrap_or(0);
    (dt, cpu.gpr[2], hot)
}

#[test]
#[ignore = "a benchmark (X86-ABI-3 F3 cost on this host)"]
fn cf_time() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let iters: u64 = env("CF_TIME_ITERS", "2000000")
        .parse()
        .expect("CF_TIME_ITERS");
    let reps: usize = env("CF_TIME_REPS", "5").parse().expect("CF_TIME_REPS");
    let levers = env("CF_TIME_LEVERS", "every,ic");
    let base = Config::default().with_levers(&levers).expect("levers");
    // (both off; fp_exceptions alone; fault_flags alone; both on, the engine's default)
    let arms = [
        ("off", false, Switch::Off),
        ("fpx", false, Switch::On),
        ("ff", true, Switch::Off),
        ("on", true, Switch::On),
    ]
    .map(|(n, ff, fpx)| {
        (
            n,
            Config {
                fault_flags: ff,
                fp_exceptions: fpx,
                ..base
            },
        )
    });
    let data = mapping();
    for &(name, body) in KERNELS {
        let obj = testkit::assemble(&source(body)).expect("assemble");
        let (p, l, e) = (obj.sym("p"), obj.sym("l"), obj.sym("e"));
        let bytes = obj.text[p..e].to_vec();
        let code = mapping();
        // SAFETY: the fresh mapping.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), code as *mut u8, bytes.len()) };
        let len = bytes.len() as u64;
        let lp = code + (l - p) as u64;
        let mut best = [f64::MAX; 4];
        let mut hot = [0usize; 4];
        let mut res = [0u64; 4];
        for _ in 0..reps {
            for (k, &(arm, cfg)) in arms.iter().enumerate() {
                let dump = std::env::var("CF_TIME_DUMP")
                    .ok()
                    .map(|d| format!("{d}/{name}-{arm}"));
                let (t1, _, h) = once(code, len, lp, data, cfg, iters, dump);
                let (t2, r, _) = once(code, len, lp, data, cfg, 2 * iters, None);
                best[k] = best[k].min((t2 - t1) / iters as f64 * 1e9);
                hot[k] = h;
                res[k] = r;
            }
        }
        assert!(
            res.iter().all(|&r| r == res[0]),
            "{name}: the result differs between the arms: {res:?}"
        );
        let mut line = format!("cf_time {name:<9}");
        for (k, (arm, _)) in arms.iter().enumerate() {
            line += &format!("  {arm} {:7.3} ns {:4} w", best[k], hot[k]);
        }
        eprintln!("{line}  (ns/iter; loop-block words to the back edge)");
    }
}
