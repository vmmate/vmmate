//! OPT-X64 REPCHUNK (Config::rep_chunk): a forward REP MOVS / STOS whose stores reach
//! an inaccessible page mid-way faults at the instruction with RSI/RDI/RCX at a chunk's start
//! (consistent with each other, everything before RDI done), and runs to the end the same as
//! the element loop once the page is accessible (equivalence with the interpreter: xcodegen's
//! "repmov" kernel).
//!
//! Its own test binary: the fault handler is process-wide.

use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, fault};
use vmmate_x86::state::reg;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Exit, Fault};

fn ps() -> u64 {
    vmmate_x86::jit::smc::page_size()
}

/// `n` pages, readable and writable, the last `none` of them not accessible.
fn map(n: u64, none: u64) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own; then the tail's protection.
    unsafe {
        let m = libc::mmap(
            std::ptr::null_mut(),
            (n * ps()) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        assert_ne!(m, libc::MAP_FAILED);
        if none > 0 {
            protect(m as u64 + (n - none) * ps(), none, libc::PROT_NONE);
        }
        m as u64
    }
}

fn protect(at: u64, pages: u64, prot: libc::c_int) {
    // SAFETY: inside our own mapping.
    let r = unsafe { libc::mprotect(at as *mut _, (pages * ps()) as usize, prot) };
    assert_eq!(r, 0);
}

fn bytes(at: u64, n: u64) -> Vec<u8> {
    // SAFETY: inside the callers' readable mappings.
    (0..n)
        .map(|i| unsafe { std::ptr::read_volatile((at + i) as *const u8) })
        .collect()
}

/// `op` (REP MOVSB, REP STOSQ, ...) of `count` elements of `size` bytes into the end of a page
/// whose next page faults, `room` bytes before it.
fn fault_then_finish(op: &[u8], size: u64, count: u64, room: u64) {
    fault::install_guest_faults();
    let code = map(1, 0);
    let first = code + 0x100;
    for (i, &b) in op.iter().chain(&[0x90]).enumerate() {
        // SAFETY: our own mapping.
        unsafe { std::ptr::write_volatile((first + i as u64) as *mut u8, b) };
    }
    let end = first + op.len() as u64;
    let dst = map(2, 1);
    let src = map(1, 0);
    for i in 0..ps() {
        // SAFETY: our own mapping.
        unsafe { std::ptr::write_volatile((src + i) as *mut u8, (i * 7 + 3) as u8) };
    }
    let movs = op.contains(&0xa4) || op.contains(&0xa5);
    let j = SharedJit::new(Config {
        rep_chunk: true,
        ..Config::default()
    });
    j.lock().add_exit(end);
    let mut th = JitThread::new(j.clone());
    let mut cpu = CpuState::new();
    let d0 = dst + ps() - room;
    cpu.rip = first;
    cpu.gpr[reg::RDI] = d0;
    cpu.gpr[reg::RSI] = src;
    cpu.gpr[reg::RCX] = count;
    cpu.gpr[reg::RAX] = 0x0102_0304_0506_0708;
    // SAFETY: the code and the data lie in our mappings; the second page faults as intended.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Fault(Fault::PageFault), "{op:x?}");
    assert_eq!(cpu.rip, first, "{op:x?}: the fault is the REP's");
    let done = cpu.gpr[reg::RDI] - d0;
    assert_eq!(
        done,
        (count - cpu.gpr[reg::RCX]) * size,
        "{op:x?}: rdi and rcx"
    );
    if movs {
        assert_eq!(cpu.gpr[reg::RSI] - src, done, "{op:x?}: rsi");
    }
    // (at most one chunk short of the page's end)
    assert!(
        done <= room && room - done < 64 + size,
        "{op:x?}: {done} of {room}"
    );
    let rax = cpu.gpr[reg::RAX];
    let want = |n: u64| -> Vec<u8> {
        if movs {
            bytes(src, n)
        } else {
            (0..n).map(|i| (rax >> (8 * (i % size))) as u8).collect()
        }
    };
    assert_eq!(bytes(d0, done), want(done), "{op:x?}: the bytes before rdi");
    protect(dst + ps(), 1, libc::PROT_READ | libc::PROT_WRITE);
    // SAFETY: as above, every page accessible now.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(end), "{op:x?}");
    assert_eq!(cpu.gpr[reg::RCX], 0, "{op:x?}");
    assert_eq!(cpu.gpr[reg::RDI], d0 + count * size, "{op:x?}");
    assert_eq!(
        bytes(d0, count * size),
        want(count * size),
        "{op:x?}: the result"
    );
}

#[test]
fn a_chunked_rep_faults_restartably() {
    // rep movsb / movsq, rep stosb / stosq: 100 bytes before the fault (a chunk crosses it)
    fault_then_finish(&[0xf3, 0xa4], 1, 300, 100);
    fault_then_finish(&[0xf3, 0x48, 0xa5], 8, 40, 100);
    fault_then_finish(&[0xf3, 0xaa], 1, 300, 100);
    fault_then_finish(&[0xf3, 0x48, 0xab], 8, 40, 96);
}

const ENGINE: &str = "every,ic,fault_flags,x87_t1,dispatch2,avxq,shuf1,flagx,maddkeep";

fn equiv_case<'a>(code: &'a [u8], data: &'a [u8]) -> testkit::Case<'a> {
    let w = testkit::window();
    let mut s = testkit::Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..testkit::Snap::default()
    };
    for (k, v) in s.gpr.iter_mut().enumerate() {
        *v = 0x0101_0101_0101_0101u64.wrapping_mul(k as u64 + 3);
    }
    s.gpr[4] = w.data + 0xff0;
    s.gpr[5] = w.data;
    testkit::Case {
        name: "repchunk",
        code,
        data,
        snap: s,
        flag_mask: 0x8d5,
    }
}

/// `pre`, then `body` in a loop of 37 (ECX), then every YMM register stored at 0xc00 (the
/// snapshot holds no upper half), under the interpreter and under the JIT (no levers, AVXQ
/// with SHUF1, the engine's; the switch off and on): the same registers, flags and memory.
fn matches_the_interpreter(pre: &str, body: &str, on: fn(&mut Config)) {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let ystore: String = (0..16)
        .map(|k| format!("vmovdqu %ymm{k},{:#x}(%rbp)\n", 0xc00 + 32 * k))
        .collect();
    let src = format!(
        ".text\n_p:\n{}\nmov $37,%ecx\n1:\n{}\ndec %ecx\njnz 1b\n{ystore}_e:\n",
        pre.replace("; ", "\n"),
        body.replace("; ", "\n")
    );
    let code = testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec();
    let data: Vec<u8> = (0..0x1000u32).map(|k| (k * 13 + 7) as u8).collect();
    let c = equiv_case(&code, &data);
    let want = testkit::run_emulated(&c, Mode::Interp, Config::default()).expect("interp");
    for lv in ["", "avxq,shuf1", ENGINE] {
        for sw in [false, true] {
            let mut cfg = Config::default()
                .with_levers(lv)
                .unwrap_or_else(|| panic!("unknown lever in {lv}"));
            if sw {
                on(&mut cfg);
            }
            let got = testkit::run_emulated(&c, Mode::Jit, cfg).expect("jit");
            let d = testkit::diff(&want, &got, 0x8d5);
            assert!(d.is_empty(), "levers {lv:?} switch {sw}: {d}");
        }
    }
}

#[test]
fn chunked_reps_match_the_interpreter() {
    // forward REP MOVS of 70..133 bytes far apart, overlapping 9 bytes ahead (element by
    // element) and 16 behind, 160 ahead (a chunk reads what an earlier one wrote); REP STOS of
    // every size with odd counts; a backward one (the element loop)
    matches_the_interpreter(
        "cld",
        "push %rcx; mov %ecx,%eax; and $63,%eax; lea 0x100(%rbp),%rsi; \
         lea 0x300(%rbp),%rdi; lea 70(%rax),%ecx; rep movsb; lea 0x300(%rbp),%rsi; \
         lea 0x309(%rbp),%rdi; lea 80(%rax),%ecx; rep movsb; lea 0x320(%rbp),%rsi; \
         lea 0x310(%rbp),%rdi; mov $40,%ecx; rep movsw; mov %rdx,%rax; \
         lea 0x400(%rbp),%rdi; mov $37,%ecx; rep stosq; lea 0x540(%rbp),%rdi; \
         mov $131,%ecx; rep stosb; lea 0x5c8(%rbp),%rdi; mov $33,%ecx; rep stosw; \
         lea 0x610(%rbp),%rdi; mov $17,%ecx; rep stosl; lea 0x660(%rbp),%rsi; \
         lea 0x700(%rbp),%rdi; mov $25,%ecx; rep movsq; std; lea 0x9ff(%rbp),%rsi; \
         lea 0xa7f(%rbp),%rdi; mov $100,%ecx; rep movsb; cld; \
         lea 0xb00(%rbp),%rsi; lea 0xb40(%rbp),%rdi; mov $150,%ecx; rep movsb; \
         lea 0xb00(%rbp),%rsi; lea 0xb41(%rbp),%rdi; mov $150,%ecx; rep movsb; \
         lea 0xb41(%rbp),%rsi; lea 0xb02(%rbp),%rdi; mov $150,%ecx; rep movsb; \
         lea 0xb42(%rbp),%rsi; lea 0xb02(%rbp),%rdi; mov $150,%ecx; rep movsb; pop %rcx; \
         movzbl 0x313(%rbp),%eax; add %rax,%rdx; movzbl 0x79f(%rbp),%eax; \
         add %rax,%rdx; inc %edx",
        |c| c.rep_chunk = true,
    );
}
