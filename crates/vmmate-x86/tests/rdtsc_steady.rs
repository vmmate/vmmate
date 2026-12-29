//! RDTSC-STEADY (opt-rdtsc32): with `Config::rdtsc_plain` an RDTSC at a LOOPSTEADY copy's head
//! (`Config::loop_steady`) or after a unit edge reads the counter as at a block's start: one plain
//! MRS CNTVCT_EL0, an earlier fence that left its barriers out paid through
//! `CpuState::fence_owed` (DMB ISH; ISB before the read). The steady head read it ordered
//! instead (CNTVCTSS_EL0, or ISB + CNTVCT_EL0 without FEAT_ECV) on every iteration: TGAP's rdtsc
//! row, whose loop runs in the steady copy, took 1.40 ns per RDTSC on i386.
//! Words for x64 and i386 under the engine's shipping configuration (allon), and the x64
//! loop's counter monotonic, also against another thread's published value across an LFENCE.

#[path = "difforacle/allon.rs"]
mod allon;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit::{self, Case};

const ISB: u32 = 0xd503_3fdf;
const DMB_ISH: u32 = 0xd503_3bbf;

fn cntvct(w: u32) -> bool {
    w & !0x1f == 0xd53b_e040
}

fn cntvctss(w: u32) -> bool {
    w & !0x1f == 0xd53b_e0c0
}

/// The block's words under allon (`units`: with its unit lever, as the set runs ahead of the
/// engine; else unit_cap 0, as the engine ships today: the loop is a block with a steady copy).
fn words(src: &str, bits32: bool, units: bool) -> Vec<u32> {
    // (the loops below encode the same in both modes: no REX, no 64-bit operand)
    let code = testkit::assemble(src).expect("assemble").text;
    let mut cfg = allon::config();
    cfg.bits32 = bits32;
    if !units {
        cfg.unit_cap = 0;
    }
    assert!(
        cfg.rdtsc_plain && cfg.fence_lite && cfg.loop_steady,
        "allon: {cfg:?}"
    );
    let w = testkit::window();
    // SAFETY: the window is mapped read/write for the life of the process; the caller holds
    // testkit::lock.
    let region = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
    region.fill(0xcc);
    region[..code.len()].copy_from_slice(&code);
    vmmate_x86::jit::block_words(cfg, w.code).expect("block")
}

/// Every counter read is a plain CNTVCT_EL0 behind the owed fence's DMB ISH; ISB (and the STRB
/// that clears it), none a CNTVCTSS_EL0 or an ISB-ordered read of its own; at least `reads` of them.
fn assert_plain(name: &str, w: &[u32], reads: usize) {
    assert!(
        !w.iter().any(|&x| cntvctss(x)),
        "{name}: an ordered CNTVCTSS_EL0 read"
    );
    let at: Vec<usize> = (0..w.len()).filter(|&k| cntvct(w[k])).collect();
    assert!(
        at.len() >= reads,
        "{name}: {} counter reads, expected {reads} or more",
        at.len()
    );
    for k in at {
        assert!(
            k >= 3 && w[k - 1] != ISB && w[k - 2] == ISB && w[k - 3] == DMB_ISH,
            "{name}: the read at word {k} is not the owed fence's DMB ISH; ISB; STRB; MRS: {:08x?}",
            &w[k.saturating_sub(6)..k + 1]
        );
    }
}

#[test]
fn steady_loop_reads_the_counter_plain() {
    let _g = testkit::lock();
    for bits32 in [false, true] {
        for units in [false, true] {
            // a unit's loop has one copy of the body; an x64 block's has its steady copy too
            // (i386 code at the test window's address above 4 GiB gets none here)
            let copies = if units || bits32 { 1 } else { 2 };
            let name = format!("bits32={bits32} units={units}");
            // TGAP's k_rdtsc loop
            let src = "L1: rdtsc; rdtsc; rdtsc; rdtsc; sub $1,%esi; jne L1";
            assert_plain(
                &format!("tgap {name}"),
                &words(src, bits32, units),
                4 * copies,
            );
            // an LFENCE before the back edge: the head's RDTSC pays it through fence_owed
            let src = "L1: rdtsc; mov %eax,%ebx; lfence; sub $1,%esi; jne L1";
            assert_plain(
                &format!("lfence {name}"),
                &words(src, bits32, units),
                copies,
            );
        }
    }
}

fn run(code: &[u8], cfg: Config, prep: impl FnOnce(&mut vmmate_x86::CpuState)) -> u64 {
    let data = vec![0u8; 4096];
    let case = Case {
        name: "rdtsc_steady",
        code,
        data: &data,
        snap: testkit::random_snap(&mut testkit::Rng(0x7d5c), 4096),
        flag_mask: 0,
    };
    let (s, _) = testkit::run_emulated_with(&case, Mode::Jit, cfg, prep).expect("run");
    s.gpr[8]
}

#[test]
fn steady_loop_counter_is_monotonic() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // r8 counts reads below the one before
    let code = testkit::assemble(
        "L1: rdtsc; shl $32,%rdx; or %rdx,%rax; cmp %rbx,%rax; jae L2; inc %r8; \
         L2: mov %rax,%rbx; dec %rcx; jnz L1",
    )
    .expect("assemble")
    .text;
    let back = run(&code, allon::config(), |c| {
        c.gpr[1] = 1_000_000;
        c.gpr[3] = 0;
        c.gpr[8] = 0;
    });
    assert_eq!(back, 0, "the counter went back");
}

#[test]
fn steady_head_rdtsc_after_an_lfence_sees_another_threads_published_value() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let publ = w.data + 0x80;
    // the RDTSC is the steady head's first instruction; the LFENCE before the back edge orders
    // it after the load of the other thread's value (r8 counts reads below it)
    let code = testkit::assemble(
        "L1: rdtsc; shl $32,%rdx; or %rdx,%rax; cmp %rbx,%rax; jae L2; inc %r8; \
         L2: mov (%rsi),%rbx; lfence; dec %rcx; jnz L1",
    )
    .expect("assemble")
    .text;
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let writer = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            // SAFETY: an aligned u64 in the window's data region, read by the guest only.
            let p = unsafe { &*(publ as *const AtomicU64) };
            while !stop.load(Ordering::Relaxed) {
                p.store(vmmate_x86::interp::rdtsc(), Ordering::Release);
            }
        })
    };
    let back = run(&code, allon::config(), |c| {
        c.gpr[6] = publ;
        c.gpr[1] = 2_000_000;
        c.gpr[3] = 0;
        c.gpr[8] = 0;
    });
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert_eq!(back, 0, "reads below the other thread's published value");
}
