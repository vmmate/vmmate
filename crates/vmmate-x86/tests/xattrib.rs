//! Cause tags of generated code (x86-emulator.md 10.46, VMMATE_X86_WALLPROF_TAGS): every block
//! is translated with the tags off and on (VMMATE_X86_TAGS_CHECK), the two codes must be the
//! same word for word (the check panics otherwise), and the tagged words carry the causes and
//! opcode classes their snippets imply. Also: helper counts made on four threads at once sum to
//! four times one thread's (the per-thread tables lose nothing). Its own test binary: the
//! check mode and the helper profile are process-wide.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use vmmate_x86::jit::profile::{self as prof, cause, class};
use vmmate_x86::jit::{Config, HELPER_PROFILE, SharedJit, Tso, helper_profile};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

type Words = HashMap<(u8, u8), u64>;

fn words() -> Words {
    prof::tags_check_words()
        .into_iter()
        .map(|(c, k, n)| ((c, k), n))
        .collect()
}

fn delta(before: &Words) -> Words {
    let mut d = words();
    for (k, n) in before {
        if let Some(v) = d.get_mut(k) {
            *v -= n;
        }
    }
    d.retain(|_, v| *v != 0);
    d
}

fn of_cause(w: &Words, c: u8) -> u64 {
    w.iter().filter(|e| e.0.0 == c).map(|e| e.1).sum()
}

fn of(w: &Words, c: u8, k: u8) -> u64 {
    w.get(&(c, k)).copied().unwrap_or(0)
}

fn code64(body: &str) -> Vec<u8> {
    testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
        .expect("assemble")
        .func("p")
        .to_vec()
}

/// Run a 64-bit snippet in the JIT under the check mode (the testkit lock held); the words its
/// translations added, by (cause, class).
fn run64(name: &str, body: &str, cfg: Config) -> Words {
    let code = code64(body);
    let w = testkit::window();
    let before = words();
    let n0 = prof::TAGS_CHECKED.load(Ordering::Relaxed);
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.gpr[3] = w.data;
    cpu.gpr[6] = w.data + 0x100;
    cpu.gpr[7] = w.data + 0x400;
    cpu.gpr[1] = 16;
    // SAFETY: code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    assert_eq!(
        exit,
        Exit::Boundary(end),
        "{name}: stopped at {:#x}",
        cpu.rip
    );
    let blocks = emu.jit_stats().unwrap().blocks;
    let checked = prof::TAGS_CHECKED.load(Ordering::Relaxed) - n0;
    assert!(
        checked >= blocks && blocks > 0,
        "{name}: {checked} blocks checked, {blocks} translated"
    );
    let d = delta(&before);
    assert!(
        of_cause(&d, cause::ENTRY) > 0,
        "{name}: no entry words: {d:?}"
    );
    assert_eq!(
        of_cause(&d, cause::UNTAGGED),
        0,
        "{name}: untagged words: {d:?}"
    );
    d
}

fn check_on() -> std::sync::MutexGuard<'static, ()> {
    let g = testkit::lock();
    prof::set_tags_check(Some(true));
    g
}

#[test]
fn tags_leave_64_bit_code_unchanged_and_name_their_causes() {
    let _g = check_on();
    let all = words();
    let int =
        "mov $100,%ecx; xor %eax,%eax; 1: add %rcx,%rax; inc %rdx; adc $1,%rsi; dec %rcx; jnz 1b";
    let d = run64("int", int, Config::default());
    assert!(of(&d, cause::BODY, class::INT) > 0, "int: {d:?}");
    assert!(of_cause(&d, cause::FLAGS) > 0, "int: no flag words: {d:?}");
    assert!(of_cause(&d, cause::LINK) > 0, "int: {d:?}");
    let d = run64(
        "call-ret",
        "mov $10,%ebx; xor %eax,%eax; 1: call 2f; dec %ebx; jnz 1b; jmp 3f; 2: inc %rax; ret; 3:",
        Config::default(),
    );
    assert!(of_cause(&d, cause::RET_CHECK) > 0, "call-ret: {d:?}");
    assert!(of_cause(&d, cause::CALL_RING) > 0, "call-ret: {d:?}");
    assert!(of(&d, cause::BODY, class::BRANCH) > 0, "call-ret: {d:?}");
    let d = run64(
        "indirect",
        "lea 2f(%rip),%rax; call *%rax; lea 3f(%rip),%rcx; jmp *%rcx; 2: ret; 3:",
        Config::default(),
    );
    assert!(of_cause(&d, cause::INDIRECT) > 0, "indirect: {d:?}");
    let sse = "movups (%rbx),%xmm1; addps %xmm1,%xmm0; mulps %xmm2,%xmm0; subps %xmm3,%xmm0; \
               addss %xmm4,%xmm5; sqrtsd %xmm6,%xmm7; movups %xmm0,0x20(%rbx)";
    let d = run64("sse", sse, Config::default());
    assert!(of(&d, cause::BODY, class::SSE) > 0, "sse: {d:?}");
    assert!(
        of_cause(&d, cause::NAN_CHECK) + of_cause(&d, cause::NAN_RUN) > 0,
        "sse: {d:?}"
    );
    let d = run64(
        "sse-no-defer",
        sse,
        Config {
            nan_defer: false,
            ..Config::default()
        },
    );
    assert!(of_cause(&d, cause::NAN_CHECK) > 0, "sse-no-defer: {d:?}");
    let d = run64(
        "sse-exact-de",
        sse,
        Config {
            exact_de: true,
            ..Config::default()
        },
    );
    assert!(of_cause(&d, cause::NAN_CHECK) > 0, "sse-exact-de: {d:?}");
    let d = run64(
        "sse-tso",
        sse,
        Config {
            tso: Tso::Rcpc,
            vec_fence: true,
            ..Config::default()
        },
    );
    assert!(of_cause(&d, cause::TSO) > 0, "sse-tso: {d:?}");
    let d = run64(
        "avx",
        "vmovups (%rbx),%ymm1; vaddps %ymm1,%ymm2,%ymm0; vmulps %ymm0,%ymm3,%ymm4; \
         vfmadd231ps %ymm1,%ymm2,%ymm3; vmovups %ymm4,0x40(%rbx); vzeroupper",
        Config::default(),
    );
    assert!(of(&d, cause::BODY, class::AVX) > 0, "avx: {d:?}");
    let d = run64("string", "cld; rep movsb; lodsb; stosb", Config::default());
    assert!(of(&d, cause::BODY, class::STRING) > 0, "string: {d:?}");
    run64(
        "mxcsr",
        "stmxcsr (%rbx); ldmxcsr (%rbx); addps %xmm1,%xmm0",
        Config::default(),
    );
    let d = run64(
        "helper",
        int,
        Config {
            interp_only: true,
            ..Config::default()
        },
    );
    assert!(of_cause(&d, cause::HELPER) > 0, "helper: {d:?}");
    let d = run64(
        "flags",
        "add %rax,%rbx; pushf; pop %rax; sahf; lahf; bt $3,%rax; setc %cl",
        Config::default(),
    );
    assert!(of_cause(&d, cause::FLAGS) > 0, "flags: {d:?}");
    // the whole corpus: block-level body words (no cause more specific than "body", no class)
    // stay a small share
    let d = delta(&all);
    let total: u64 = d.values().sum();
    let loose = of(&d, cause::BODY, class::NONE);
    let mut rows: Vec<_> = d.iter().collect();
    rows.sort_by_key(|e| std::cmp::Reverse(*e.1));
    for ((c, k), n) in rows {
        eprintln!(
            "xattrib corpus: {}/{} {n} words",
            prof::cause_name(*c),
            prof::class_name(*k)
        );
    }
    assert!(total > 0);
    assert!(
        loose * 100 < total * 2,
        "{loose} of {total} words are block-level body words: {d:?}"
    );
    prof::set_tags_check(None);
}

mod i386 {
    use super::*;
    use vmmate_x86::jit::fault;
    use vmmate_x86::testkit::{Case, Rng, Snap};

    fn run32(name: &str, body: &str, cfg: Config) -> Words {
        fault::install_guest_faults();
        let src = format!(".code32\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
        let code = testkit::assemble(&src)
            .expect("assemble")
            .func("p")
            .to_vec();
        let w = testkit::window32();
        let mut rng = Rng(0x1386_7777);
        let mut s = Snap::default();
        for r in &mut s.gpr {
            *r = rng.u64() & 0xffff;
        }
        s.gpr[4] = w.data + 0x8000;
        s.gpr[3] = w.data;
        s.gpr[6] = w.data + 0x400;
        s.gpr[7] = w.data + 0x800;
        s.rflags = 0x202;
        s.mxcsr = 0x1f80;
        let mut data = vec![0u8; 0x1000];
        for k in 0..32 {
            data[8 * k..8 * k + 8].copy_from_slice(&(1.5 + k as f64).to_le_bytes());
        }
        let case = Case {
            name,
            code: &code,
            data: &data,
            snap: s,
            flag_mask: 0,
        };
        let before = words();
        let n0 = prof::TAGS_CHECKED.load(Ordering::Relaxed);
        testkit::run_emulated32(&case, Mode::Jit, cfg).unwrap_or_else(|f| panic!("{name}: {f:?}"));
        assert!(
            prof::TAGS_CHECKED.load(Ordering::Relaxed) > n0,
            "{name}: nothing checked"
        );
        let d = delta(&before);
        assert_eq!(
            of_cause(&d, cause::UNTAGGED),
            0,
            "{name}: untagged words: {d:?}"
        );
        d
    }

    #[test]
    fn tags_leave_i386_code_unchanged_and_name_their_causes() {
        if testkit::skip_i386() {
            return;
        }
        let _g = check_on();
        let x87 = "fldl (%ebx); faddl 8(%ebx); fmull 16(%ebx); fld %st(0); fsubl 24(%ebx); \
                   fdivl 32(%ebx); fstpl 40(%ebx); fstpl 48(%ebx); fnstsw %ax; sahf";
        for (n, cfg) in [
            ("x87", Config::default()),
            (
                "x87-carry",
                Config {
                    x87_carry: true,
                    x87_pe_sticky: true,
                    x87_vcache: true,
                    ..Config::default()
                },
            ),
            (
                "x87-screen",
                Config {
                    x87_carry: true,
                    x87_screen_run: true,
                    ..Config::default()
                },
            ),
        ] {
            let d = run32(n, x87, cfg);
            assert!(of(&d, cause::BODY, class::X87) > 0, "{n}: {d:?}");
            assert!(of_cause(&d, cause::FPCR) > 0, "{n}: no x87 zone: {d:?}");
        }
        let d = run32(
            "mmx",
            "movq (%ebx),%mm0; movq 8(%ebx),%mm1; paddw %mm1,%mm0; pmullw %mm0,%mm1; \
             movq %mm1,64(%ebx); emms",
            Config::default(),
        );
        assert!(of(&d, cause::BODY, class::MMX) > 0, "mmx: {d:?}");
        let d = run32(
            "i386-int",
            "mov $20,%ecx; 1: add %ecx,%eax; adc $0,%edx; call 2f; dec %ecx; jnz 1b; jmp 3f; \
             2: ret; 3:",
            Config::default(),
        );
        assert!(of_cause(&d, cause::RET_CHECK) > 0, "i386-int: {d:?}");
        assert!(of(&d, cause::BODY, class::INT) > 0, "i386-int: {d:?}");
        prof::set_tags_check(None);
    }
}

/// The wall sampler's lookup (Jit::wall_tag): every word of every block has its run's cause and
/// class, a pc in the stubs before the first block is a stub, and with tags off there is nothing.
#[test]
fn the_sampler_finds_each_words_cause() {
    let _g = testkit::lock();
    let code = code64(
        "mov $50,%ebx; 1: call 2f; addps %xmm1,%xmm0; mulps %xmm2,%xmm0; dec %ebx; jnz 1b; \
         jmp 3f; 2: inc %rax; ret; 3:",
    );
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let end = w.code + code.len() as u64;
    let run = |tags: bool| {
        prof::set_wall_tags(Some(tags));
        let shared = SharedJit::new(Config::default());
        let mut emu = Emulator::with_shared(shared.clone());
        emu.add_exit(end);
        let mut cpu = CpuState::new();
        cpu.rip = w.code;
        cpu.gpr[4] = w.data + 0x8000;
        // SAFETY: code and stack live in the window.
        let exit = unsafe { emu.run(&mut cpu) };
        assert_eq!(exit, Exit::Boundary(end));
        prof::set_wall_tags(None);
        drop(emu);
        shared
    };
    let shared = run(true);
    let g = shared.lock();
    let blocks = g.block_hosts();
    assert!(blocks.len() >= 3, "{blocks:x?}");
    let mut seen: Words = HashMap::new();
    for &(rip, host, len) in &blocks {
        let runs = g.block_tags(rip).expect("a tagged block");
        assert_eq!(
            runs[0],
            (0, cause::ENTRY, class::NONE),
            "{rip:#x}: {runs:?}"
        );
        for k in 0..len / 4 {
            let t = g.wall_tag(host + 4 * k).expect("a tagged word");
            assert_eq!(t, prof::tag_at(runs, k as u32), "{rip:#x} word {k}");
            *seen.entry(t).or_default() += 1;
        }
    }
    assert!(of_cause(&seen, cause::RET_CHECK) > 0, "{seen:?}");
    assert!(of(&seen, cause::BODY, class::SSE) > 0, "{seen:?}");
    let lo = blocks.iter().map(|b| b.1).min().unwrap();
    let stub = g
        .wall_tag(lo - 4)
        .expect("the stubs end where the blocks start");
    assert!(stub.0 >= cause::STUB, "{stub:?}");
    // the dump's tables over one sample per word sum to the words
    let samples: Vec<(u8, u8, u64)> = seen.iter().map(|(&(c, k), &n)| (c, k, n)).collect();
    let total: u64 = samples.iter().map(|s| s.2).sum();
    let lines = prof::cause_lines(&samples, 0);
    let sum = |p: &str| -> u64 {
        lines
            .iter()
            .filter(|l| l.starts_with(p))
            .map(|l| l.split(' ').nth(3).unwrap().parse::<u64>().unwrap())
            .sum()
    };
    assert_eq!(sum("vmmate-x86: wallprof-cause "), total);
    assert_eq!(sum("vmmate-x86: wallprof-class "), total);
    drop(g);
    let off = run(false);
    let g = off.lock();
    for &(rip, host, _) in &g.block_hosts() {
        assert!(g.block_tags(rip).is_none());
        assert_eq!(g.wall_tag(host), None);
    }
}

#[test]
fn helper_counts_on_four_threads_sum_exactly() {
    let _g = testkit::lock();
    // every non-branch instruction through the interpreter helper (Config::interp_only)
    let code = code64("mov $5000,%ecx; 1: add %rcx,%rax; imul %rax,%rdx; dec %rcx; jnz 1b");
    let region = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(region.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), region.code as *mut u8, code.len());
    }
    let (start, end) = (region.code, region.code + code.len() as u64);
    let shared = SharedJit::new(Config {
        interp_only: true,
        ..Config::default()
    });
    let table = || -> HashMap<String, u64> { helper_profile().into_iter().collect() };
    let run = |threads: usize| -> HashMap<String, u64> {
        let before = table();
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                let shared = shared.clone();
                std::thread::spawn(move || {
                    let mut emu = Emulator::with_shared(shared);
                    emu.add_exit(end);
                    let mut cpu = CpuState::new();
                    cpu.rip = start;
                    // SAFETY: the code lives in the window, kept by the lock; no stack use.
                    let exit = unsafe { emu.run(&mut cpu) };
                    assert_eq!(exit, Exit::Boundary(end));
                })
            })
            .collect();
        for h in hs {
            h.join().expect("thread");
        }
        let mut after = table();
        for (k, n) in &before {
            if let Some(v) = after.get_mut(k) {
                *v -= n;
            }
        }
        after.retain(|_, v| *v != 0);
        after
    };
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    // (once first: every block is translated, so both measured runs make the same calls)
    run(1);
    let one = run(1);
    let four = run(4);
    HELPER_PROFILE.store(false, Ordering::SeqCst);
    assert!(one.values().sum::<u64>() >= 3 * 5000, "{one:?}");
    let want: HashMap<String, u64> = one.iter().map(|(k, n)| (k.clone(), 4 * n)).collect();
    assert_eq!(four, want);
}
