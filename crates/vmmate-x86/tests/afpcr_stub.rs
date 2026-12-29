//! AFPCR code generation (`jit::FpMode::Afpcr`): with `Config::afpcr`, generated
//! code keeps Apple's AFPCR at MXCSR's DAZ | FTZ << 1 and puts it back to 0 wherever FPCR goes back
//! to the host default (the exit to the run loop, x87 zones). AFPCR exists only on a thread in
//! Apple's x86-64 compatibility mode, which cargo test cannot enter (it needs the
//! cross-architecture entitlement), so this test emulates the register: a SIGILL handler, installed
//! before the JIT's own (which passes on what is not a float trap), performs each MRS/MSR of
//! s3_6_c15_c2_5 on a variable and logs the writes. Flushing itself is checked on the engine
//! (fundprobe fpmode and the hot-loop probe under tso Hardware).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, Rng};

static FAKE: AtomicU64 = AtomicU64::new(0);
static LOG: [AtomicU64; 4096] = [const { AtomicU64::new(0) }; 4096];
static N: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_ill(_: libc::c_int, _: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: the kernel's ucontext of this thread; pc points at the faulting word.
    unsafe {
        let ss = &mut (*(*(ctx as *mut libc::ucontext_t)).uc_mcontext).__ss;
        let w = std::ptr::read(ss.__pc as *const u32);
        let rt = (w & 31) as usize;
        match w & !31 {
            0xd53e_f2a0 => {
                if rt < 29 {
                    ss.__x[rt] = FAKE.load(Ordering::Relaxed);
                }
            }
            0xd51e_f2a0 => {
                let v = if rt == 31 {
                    0
                } else if rt < 29 {
                    ss.__x[rt]
                } else {
                    u64::MAX
                };
                FAKE.store(v, Ordering::Relaxed);
                let i = N.fetch_add(1, Ordering::Relaxed);
                if i < LOG.len() {
                    LOG[i].store(v, Ordering::Relaxed);
                }
            }
            _ => libc::abort(),
        }
        ss.__pc += 4;
    }
}

fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: a process-wide SIGILL handler for this test binary, installed before any Jit.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_ill
                as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void)
                as usize;
            sa.sa_flags = libc::SA_SIGINFO;
            libc::sigaction(libc::SIGILL, &sa, std::ptr::null_mut());
        }
    });
}

fn run(src: &str, mxcsr: u32, x87_fz_fast: bool) -> Vec<u64> {
    let c = Config {
        x87_fz_fast,
        ..Config::default()
    };
    run_with(src, mxcsr, 1.5, c)
}

/// [`run`] with `x` at 8 and 16 and the configuration `c` (Config::afpcr set).
fn run_with(src: &str, mxcsr: u32, x: f64, c: Config) -> Vec<u64> {
    let obj = testkit::assemble(src).expect("assemble");
    let code = obj.func("p");
    let mut d = vec![0u8; 4096];
    d[0..4].copy_from_slice(&mxcsr.to_le_bytes());
    d[4..8].copy_from_slice(&0x1f80u32.to_le_bytes());
    d[8..16].copy_from_slice(&x.to_le_bytes());
    d[16..24].copy_from_slice(&x.to_le_bytes());
    // (x87 CW 0x27f, Windows' default: FNINIT's 0x37f keeps every run on the per-op code)
    d[48..50].copy_from_slice(&0x27fu16.to_le_bytes());
    let mut rng = Rng(0xaf);
    let snap = testkit::random_snap(&mut rng, d.len() as u64);
    let case = Case {
        name: "afpcr",
        code,
        data: &d,
        snap,
        flag_mask: 0,
    };
    let c = Config { afpcr: true, ..c };
    FAKE.store(0, Ordering::Relaxed);
    N.store(0, Ordering::Relaxed);
    testkit::run_emulated(&case, Mode::Jit, c).expect("run");
    assert_eq!(
        FAKE.load(Ordering::Relaxed),
        0,
        "AFPCR left set after the run"
    );
    let n = N.load(Ordering::Relaxed).min(LOG.len());
    (0..n).map(|i| LOG[i].load(Ordering::Relaxed)).collect()
}

#[test]
fn afpcr_follows_mxcsr_and_returns_to_the_host_default() {
    let _g = testkit::lock();
    install();
    vmmate_x86::jit::set_afpcr(true);
    let sse = "_p:\nldmxcsr (%rbx)\nmovsd 8(%rbx),%xmm0\nmulsd %xmm0,%xmm0\nmovsd %xmm0,24(%rbx)\n\
               ldmxcsr 4(%rbx)\nmovsd 8(%rbx),%xmm1\naddsd %xmm1,%xmm1\nmovsd %xmm1,32(%rbx)\n_e:\n";
    for (mx, want) in [
        (0x9fc0u32, 3u64),
        (0x9f80, 2),
        (0x1fc0, 1),
        (0xdfc0, 3),
        (0x1f80, 0),
    ] {
        let log = run(sse, mx, false);
        if want == 0 {
            assert!(log.iter().all(|&v| v == 0), "mxcsr {mx:#x}: {log:?}");
        } else {
            assert!(
                log.contains(&want),
                "mxcsr {mx:#x}: no write of {want}: {log:?}"
            );
            assert!(
                log.iter().all(|&v| v == 0 || v == want),
                "mxcsr {mx:#x}: {log:?}"
            );
            assert_eq!(log.last(), Some(&0), "mxcsr {mx:#x}: {log:?}");
        }
    }
    // an x87 zone inside a DAZ|FTZ run: AFPCR 0 at the zone's start, MXCSR's again at its end
    let x87 = "_p:\nldmxcsr (%rbx)\nmovsd 8(%rbx),%xmm0\nmulsd %xmm0,%xmm0\nfldl 8(%rbx)\nfmul %st(0),%st(0)\n\
               fstpl 40(%rbx)\nmovsd 8(%rbx),%xmm1\naddsd %xmm1,%xmm1\nmovsd %xmm1,32(%rbx)\nldmxcsr 4(%rbx)\n_e:\n";
    let log = run(x87, 0x9fc0, false);
    let z = log.windows(3).any(|w| w == [3, 0, 3]);
    assert!(
        z,
        "x87 zone: AFPCR not cleared and restored around it: {log:?}"
    );
    vmmate_x86::jit::set_afpcr(false);
}

/// `Config::x87_neon_zone` under AFPCR: a zone-free run under DAZ|FTZ runs
/// under AFPCR's DAZ and FTZ, writing no AFPCR (its certificate keeps every value a normal double
/// far from the flushing range, and its integer screens send a denormal register or operand to the
/// per-op code): AFPCR is written only by the LDMXCSR and the exit, where the per-op code clears
/// and restores it around each zone. A denormal operand takes the
/// per-op code, whose zone clears AFPCR and puts MXCSR's back; DAZ alone and FTZ alone fail the
/// entry check and enter no zone-free pass. (The x87 division first sets SW.PE, as in most real
/// runs, under Windows' CW 0x27f, and the SSE after it closes its zone: x87_static.rs `x87_neon_zone_entry_check`.)
#[test]
fn zone_free_runs_keep_afpcr_and_their_per_op_code_clears_it() {
    use std::sync::atomic::Ordering::Relaxed;
    use vmmate_x86::jit::{X87_NEON_ZONE_ENTRIES, X87_NEON_ZONE_RUNS};
    let _g = testkit::lock();
    install();
    vmmate_x86::jit::set_afpcr(true);
    let per_op = Config::default().with_levers("x87_t1").unwrap();
    let free = Config {
        x87_f64: true,
        x87_static: true,
        x87_static_arith: true,
        x87_short: true,
        x87_g1: true,
        x87_neon: true,
        x87_neon_zone: true,
        x87_range: true,
        ..per_op
    };
    let x87 = "_p:\nldmxcsr (%rbx)\nfninit\nfldcw 48(%rbx)\nfld1\nfdivl 8(%rbx)\nfstp %st(0)\nmovsd 8(%rbx),%xmm0\n\
               mulsd %xmm0,%xmm0\nmovsd %xmm0,24(%rbx)\nfldl 8(%rbx)\nfmull 16(%rbx)\nfaddl 8(%rbx)\n\
               fstpl 40(%rbx)\nmovsd 8(%rbx),%xmm1\naddsd %xmm1,%xmm1\nmovsd %xmm1,32(%rbx)\n\
               ldmxcsr 4(%rbx)\n_e:\n";
    let zeros = |log: &[u64]| log.iter().filter(|&&v| v == 0).count();
    let go = |mx: u32, x: f64, c: Config| {
        let z0 = (
            X87_NEON_ZONE_RUNS.load(Relaxed),
            X87_NEON_ZONE_ENTRIES.load(Relaxed),
        );
        let log = run_with(x87, mx, x, c);
        let z = (
            X87_NEON_ZONE_RUNS.load(Relaxed),
            X87_NEON_ZONE_ENTRIES.load(Relaxed),
        );
        (log, z.0 - z0.0, z.1 - z0.1)
    };
    for (mx, want) in [(0x9fc0u32, 3u64), (0x1fc0, 1), (0x9f80, 2)] {
        let (base, _, _) = go(mx, 1.5, per_op);
        let (log, runs, entries) = go(mx, 1.5, free);
        let what = format!("mxcsr {mx:#x}: per-op {base:?} zone-free {log:?}");
        assert!(log.iter().all(|&v| v == 0 || v == want), "{what}");
        assert!(runs > 0, "{what}: no zone-free run");
        if mx == 0x9fc0 {
            if cfg!(debug_assertions) {
                assert!(entries > 0, "{what}: no zone-free entry");
            }
            assert_eq!(log, [want, 0], "{what}: AFPCR written inside the block");
            let (tiny, _, _) = go(mx, f64::from_bits(5), free);
            assert!(
                zeros(&tiny) > zeros(&log) && tiny.windows(3).any(|w| w == [want, 0, want]),
                "{what}: denormal operand {tiny:?}"
            );
        } else {
            assert_eq!(entries, 0, "{what}: entered");
            assert_eq!(zeros(&log), zeros(&base), "{what}");
        }
    }
    vmmate_x86::jit::set_afpcr(false);
}
