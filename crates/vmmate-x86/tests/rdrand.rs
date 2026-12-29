//! RDRAND / RDSEED (0F C7 /6, /7): CF = 1 with the other arithmetic flags clear, 16/32/64-bit
//! destinations (narrow forms zero-extend or merge as MOV does), values that do not repeat over
//! 10^6 draws, per-thread buffers that refill (64 draws per refill) on many threads at once,
//! and the RFC 8439 ChaCha20 block the RDRAND stream comes from (unit test in src/rand.rs).
//! Nondeterministic by design, so nothing here compares against a fixed value (review F6).

use std::collections::HashSet;

use vmmate_x86::decode::{Op, decode, decode32};
use vmmate_x86::jit::Config;
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{Fault, Mode};

type Outcome = Result<(testkit::Snap, Vec<u8>), Fault>;

fn run(code: &[u8], data: &[u8], snap: testkit::Snap) -> Vec<(&'static str, Outcome)> {
    [("interp", Mode::Interp), ("jit", Mode::Jit)]
        .into_iter()
        .map(|(name, mode)| {
            let case = Case {
                name: "rdrand",
                code,
                data,
                snap,
                flag_mask: fl::ARITH,
            };
            (name, testkit::run_emulated(&case, mode, Config::default()))
        })
        .collect()
}

#[test]
fn decodes() {
    for (b, seed, sz) in [
        (&[0x48, 0x0f, 0xc7, 0xf0][..], false, 8), // rdrand %rax
        (&[0x0f, 0xc7, 0xf8], true, 4),            // rdseed %eax
        (&[0x66, 0x0f, 0xc7, 0xf1], false, 2),     // rdrand %cx
        (&[0x49, 0x0f, 0xc7, 0xff], true, 8),      // rdseed %r15
    ] {
        let i = decode(b, 0).unwrap();
        assert_eq!(
            (i.op, i.size, i.len as usize),
            (Op::Rdrand(seed), sz, b.len()),
            "{b:02x?}"
        );
    }
    assert_eq!(
        decode32(&[0x0f, 0xc7, 0xf0], 0).unwrap().op,
        Op::Rdrand(false)
    );
    // memory forms of /6 /7 are VMPTRLD/VMPTRST (not user mode); F3 /7 is RDPID (not reported)
    assert!(decode(&[0x0f, 0xc7, 0x30], 0).is_err());
    assert!(decode(&[0xf3, 0x0f, 0xc7, 0xf8], 0).is_err());
}

#[test]
fn flags_widths_and_distinct_values() {
    let _g = testkit::lock();
    // 64 draws of each width per run, stored; CF/OF/ZF/SF/PF/AF after the last of each
    let mut src = String::new();
    for k in 0..64 {
        src += &format!("rdrand %rax; mov %rax,{}(%rdi);", 8 * k);
    }
    src += "pushf; pop %r8;";
    src += "mov $-1,%rcx; rdrand %ecx; mov $-1,%rdx; rdrand %dx; pushf; pop %r9;";
    src += "rdseed %r10; rdseed %r11d; pushf; pop %r12";
    let code = testkit::assemble(&src).expect("assemble").text;
    let mut rng = Rng(0x7d0);
    let mut seen = HashSet::new();
    for _ in 0..8 {
        let data = vec![0u8; 4096];
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        snap.rflags = 0x202 | fl::ARITH;
        for (name, r) in run(&code, &data, snap) {
            let (s, out) = r.unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
            for (k, flags) in [s.gpr[8], s.gpr[9], s.gpr[12]].into_iter().enumerate() {
                assert_eq!(flags & fl::ARITH, fl::CF, "[{name}] flags {k}");
            }
            // 32-bit zero-extends, 16-bit merges
            assert_eq!(s.gpr[reg::RCX] >> 32, 0, "[{name}] rdrand r32");
            assert_eq!(
                s.gpr[reg::RDX] >> 16,
                0xffff_ffff_ffff,
                "[{name}] rdrand r16"
            );
            assert_eq!(s.gpr[11] >> 32, 0, "[{name}] rdseed r32");
            for k in 0..64 {
                let v =
                    u64::from_le_bytes(out[0x400 + 8 * k..0x400 + 8 * k + 8].try_into().unwrap());
                assert!(seen.insert(v), "[{name}] repeated value {v:#x}");
            }
        }
    }
}

/// 10^6 draws (the library function the interpreter calls) have no repeats; 8 threads drawing
/// at once each refill their own buffer (64 draws per refill).
#[test]
fn million_draws_and_threads() {
    let mut seen = HashSet::with_capacity(1 << 20);
    for _ in 0..1_000_000 {
        assert!(seen.insert(vmmate_x86::rand::rdrand().unwrap()));
    }
    // the bit balance of a sample: within 1 % of half
    let ones: u64 = seen
        .iter()
        .take(100_000)
        .map(|v| v.count_ones() as u64)
        .sum();
    let total = 64 * 100_000u64;
    assert!(ones.abs_diff(total / 2) < total / 100, "{ones} of {total}");
    let all: Vec<(Vec<u64>, u64)> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..8)
            .map(|_| {
                sc.spawn(|| {
                    let before = vmmate_x86::rand::refills();
                    let v = (0..640)
                        .map(|_| vmmate_x86::rand::rdrand().unwrap())
                        .collect::<Vec<_>>();
                    (v, vmmate_x86::rand::refills() - before)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (_, r) in &all {
        assert_eq!(*r, 10, "refills per 640 draws on a fresh thread");
    }
    let mut x = HashSet::new();
    for v in all.iter().flat_map(|(v, _)| v) {
        assert!(x.insert(*v), "two threads drew the same value");
    }
    let seeds: HashSet<u64> = (0..1000)
        .map(|_| vmmate_x86::rand::rdseed().unwrap())
        .collect();
    assert_eq!(seeds.len(), 1000);
}

/// When the OS entropy source fails (rand::fail_entropy on this thread), RDRAND on a thread with
/// no key yet and RDSEED fail as on hardware: CF = 0, the other arithmetic flags clear, the
/// destination zeroed (16-bit: its low word), and the process goes on; once the source answers
/// again the next draw succeeds. Interpreter and JIT (both reach rand.rs on this thread).
#[test]
fn entropy_failure_clears_cf_and_zeroes_the_destination() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        "mov $-1,%rax; rdrand %rax; pushf; pop %r8; mov $-1,%rcx; rdseed %ecx; pushf; pop %r9; \
         mov $-1,%rdx; rdrand %dx; pushf; pop %r10",
    )
    .expect("assemble")
    .text;
    let mut rng = Rng(0x7d1);
    // a fresh thread: no RDRAND key yet, so its first draw needs getentropy
    std::thread::spawn(move || {
        vmmate_x86::rand::fail_entropy(true);
        for (name, r) in run(&code, &[0u8; 64], {
            let mut s = testkit::random_snap(&mut rng, 64);
            s.rflags = 0x202 | fl::ARITH;
            s
        }) {
            let (s, _) = r.unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
            for (k, flags) in [s.gpr[8], s.gpr[9], s.gpr[10]].into_iter().enumerate() {
                assert_eq!(flags & fl::ARITH, 0, "[{name}] flags {k}: CF = 0");
            }
            assert_eq!(s.gpr[reg::RAX], 0, "[{name}] rdrand r64 zeroed");
            assert_eq!(s.gpr[reg::RCX], 0, "[{name}] rdseed r32 zeroed");
            assert_eq!(
                s.gpr[reg::RDX],
                0xffff_ffff_ffff_0000,
                "[{name}] rdrand r16: low word zeroed"
            );
        }
        assert_eq!(vmmate_x86::rand::rdrand(), None);
        assert_eq!(vmmate_x86::rand::rdseed(), None);
        assert_eq!(vmmate_x86::rand::refills(), 0);
        vmmate_x86::rand::fail_entropy(false);
        assert!(vmmate_x86::rand::rdrand().is_some());
        assert!(vmmate_x86::rand::rdseed().is_some());
        assert_eq!(vmmate_x86::rand::refills(), 1);
    })
    .join()
    .unwrap();
}

/// A fork child does not continue its parent's RDRAND stream: the parent leaves buffered draws
/// behind, then parent and child each draw 64 values after the fork, and no value repeats
/// across them (without the atfork reseed both would hand out the same buffered words).
#[cfg(unix)]
#[test]
fn rdrand_after_fork_does_not_repeat_the_parent() {
    const N: usize = 64;
    std::thread::spawn(|| {
        // leave 63 of this thread's 64 buffered words undrawn
        vmmate_x86::rand::rdrand().unwrap();
        let mut fds = [0i32; 2];
        // SAFETY: a valid array of two fds.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: the child only draws (no allocation, no locks: rand.rs's thread-local Cells and
        // getentropy), writes to the pipe and _exits.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork");
        if pid == 0 {
            let mut v = [0u64; N];
            for x in v.iter_mut() {
                *x = vmmate_x86::rand::rdrand().unwrap_or(0);
            }
            // SAFETY: our buffer; then leave without running the parent's destructors.
            unsafe {
                libc::write(fds[1], v.as_ptr().cast(), std::mem::size_of_val(&v));
                libc::_exit(0);
            }
        }
        // SAFETY: our pipe's write end.
        unsafe { libc::close(fds[1]) };
        let parent: Vec<u64> = (0..N)
            .map(|_| vmmate_x86::rand::rdrand().unwrap())
            .collect();
        let mut child = [0u64; N];
        let mut got = 0usize;
        while got < std::mem::size_of_val(&child) {
            // SAFETY: the rest of our buffer.
            let n = unsafe {
                libc::read(
                    fds[0],
                    (child.as_mut_ptr() as *mut u8).add(got).cast(),
                    std::mem::size_of_val(&child) - got,
                )
            };
            assert!(n > 0, "child's draws");
            got += n as usize;
        }
        let mut st = 0;
        // SAFETY: our child and our pipe.
        unsafe {
            assert_eq!(libc::waitpid(pid, &mut st, 0), pid);
            libc::close(fds[0]);
        }
        assert!(libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0, "child");
        assert!(child.iter().all(|&v| v != 0), "the child drew");
        let p: HashSet<u64> = parent.iter().copied().collect();
        for v in child {
            assert!(
                !p.contains(&v),
                "the child repeated the parent's draw {v:#x}"
            );
        }
    })
    .join()
    .unwrap();
}
