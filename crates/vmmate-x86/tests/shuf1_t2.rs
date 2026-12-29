//! XLAT-2X SHUF1 (Config::shuf_single), tier 2: inside an SSE run a copy between
//! registers costs nothing (the destination names the source's location until one of them
//! changes), SHUFPS of one value is a single-source permute into its destination, and an
//! aligned access keeps a displacement that is a multiple of 16. A loop that tiers up (a run
//! that writes copies' sources, merges lane 0 into a copy, shuffles a copy into its source and
//! copies renamed registers) against the interpreter, with NaN inputs that make the run's screen
//! go back to tier 1, with the switch on and off. Its own test binary: tier 2's counters are
//! process-wide. x64 only.

use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, fault, tier2_stats};
use vmmate_x86::testkit::{self, Case, Rng};

fn cfg(on: bool) -> Config {
    let mut c = Config::default()
        .with_levers("every,ic,fault_flags,dispatch2")
        .expect("levers");
    c.tier2 = 32;
    c.simd_lower = true;
    c.shuf_single = on;
    c
}

/// Boxes (a centre, half its size, weights; 48 bytes each, 64 of them, read three times over): the
/// cross product of centre and size, a weighted corner and its opposite, which widen the bounds
/// in XMM8 and XMM9.
const BOXES: &str = "_p:\nmov $192,%ecx\nlea 0xc00(%rsi),%rax\nxor %r8d,%r8d\n\
    1: movaps (%rbx),%xmm0\nmovaps 16(%rbx),%xmm1\nmovaps %xmm0,%xmm2\nshufps $0xc9,%xmm0,%xmm2\n\
    movaps %xmm1,%xmm3\nshufps $0xd2,%xmm1,%xmm3\nmulps %xmm3,%xmm2\nmovaps %xmm0,%xmm4\n\
    shufps $0xd2,%xmm4,%xmm4\nmovaps %xmm1,%xmm5\nshufps $0xc9,%xmm5,%xmm5\nmulps %xmm5,%xmm4\n\
    subps %xmm4,%xmm2\nmovaps 32(%rbx),%xmm6\nmovaps %xmm6,%xmm7\nshufps $0x00,%xmm6,%xmm7\n\
    mulps %xmm7,%xmm0\nmovaps %xmm6,%xmm7\nshufps $0x55,%xmm7,%xmm7\nmulps %xmm7,%xmm1\n\
    shufps $0xaa,%xmm6,%xmm6\nmulps %xmm6,%xmm2\nmovaps %xmm0,%xmm3\naddps %xmm1,%xmm0\n\
    addps %xmm2,%xmm0\nsubps %xmm1,%xmm3\nminps %xmm3,%xmm8\nmaxps %xmm0,%xmm9\n\
    lea (%rdi,%r8),%rdx\nmovaps %xmm0,16(%rdx)\nadd $32,%r8d\nand $0x3e0,%r8d\n\
    movaps %xmm3,(%rdx)\nadd $48,%rbx\ncmp %rax,%rbx\ncmove %rsi,%rbx\ndec %ecx\njne 1b\n_e:\n";

/// The loop gives the interpreter's results in tier 2 ([`run`]) and in tier 1.
#[test]
fn boxes_match_the_interpreter_in_both_tiers() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for (salt, nan) in [(5, false), (6, true)] {
        let failures = run(BOXES, salt, nan);
        assert!(failures.is_empty(), "tier 2:\n{}", failures.join("\n"));
    }
    let obj = testkit::assemble(BOXES).expect("assemble");
    for nan in [false, true] {
        let mut rng = Rng(0xb0c5);
        let data: Vec<u8> = (0..1024)
            .flat_map(|k| {
                let f = match rng.below(if nan { 50 } else { 48 }) {
                    48 => f32::NAN,
                    49 => f32::INFINITY,
                    r => r as f32 * 0.25 - (k % 5) as f32,
                };
                f.to_le_bytes()
            })
            .collect();
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        let w = testkit::window();
        snap.gpr[vmmate_x86::state::reg::RSI] = w.data;
        snap.gpr[vmmate_x86::state::reg::RDI] = w.data + 0xc00;
        let case = Case {
            name: "boxes",
            code: obj.func("p"),
            data: &data,
            snap,
            flag_mask: 0,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("interp");
        for on in [false, true] {
            for tier2 in [0, 32] {
                let r0 = tier2_stats().regions;
                let got = testkit::run_emulated(&case, Mode::Jit, Config { tier2, ..cfg(on) })
                    .expect("jit");
                assert_eq!(tier2_stats().regions > r0, tier2 != 0, "regions");
                assert_eq!(
                    testkit::diff(&want, &got, 0),
                    "",
                    "tier2 {tier2} shuf1 {on} nan {nan}"
                );
            }
        }
    }
}

/// Tier 2's code for the loop is shorter with `Config::shuf_single`.
#[test]
fn boxes_take_fewer_words_in_tier2() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let obj = testkit::assemble(BOXES).expect("assemble");
    let w = testkit::window();
    let data: Vec<u8> = (0..1024u32)
        .flat_map(|k| (k as f32).to_le_bytes())
        .collect();
    let mut snap = testkit::random_snap(&mut Rng(1), data.len() as u64);
    snap.gpr[vmmate_x86::state::reg::RSI] = w.data;
    snap.gpr[vmmate_x86::state::reg::RDI] = w.data + 0xc00;
    let case = Case {
        name: "boxes",
        code: obj.func("p"),
        data: &data,
        snap,
        flag_mask: 0,
    };
    let n = [false, true].map(|on| {
        let s0 = tier2_stats();
        testkit::run_emulated(&case, Mode::Jit, cfg(on)).expect("jit");
        let s = tier2_stats();
        assert_eq!(s.regions, s0.regions + 1, "one region (shuf1 {on})");
        s.host_words - s0.host_words
    });
    eprintln!("boxes: {} -> {} words", n[0], n[1]);
    assert!(n[1] + BOXES_SAVE <= n[0], "{} -> {} words", n[0], n[1]);
}

/// Words the switch must save in the loop's region at least.
const BOXES_SAVE: u64 = 26;

/// Copies whose source changes (renamed or not), lane-0 merges into a copy, a copy shuffled
/// into its source and in place, copies of copies, a copy left at the run's end.
const STRESS: &str = "_p:\nmov $200,%ecx\n1: movaps (%rbx),%xmm11\nmovaps %xmm7,%xmm8\n\
    addps %xmm9,%xmm7\nshufps $0x1b,%xmm7,%xmm8\nmovss %xmm10,%xmm8\nmovaps %xmm11,%xmm12\n\
    movss %xmm13,%xmm12\nmovaps %xmm12,%xmm14\nmulps %xmm14,%xmm12\nshufps $0x39,%xmm14,%xmm14\n\
    movaps %xmm14,%xmm15\nmovaps %xmm15,%xmm0\nshufps $0xd8,%xmm15,%xmm0\naddps %xmm0,%xmm14\n\
    movaps %xmm2,%xmm1\nshufps $0x93,%xmm1,%xmm2\nmulps %xmm1,%xmm2\nmovaps %xmm3,%xmm4\n\
    movaps %xmm4,%xmm5\naddss %xmm6,%xmm4\nshufps $0x00,%xmm3,%xmm5\nmovaps %xmm9,%xmm6\n\
    xorps %xmm9,%xmm9\naddps %xmm6,%xmm9\nmovaps %xmm8,%xmm13\nmovaps %xmm12,(%rdi)\n\
    add $16,%rbx\nand $0x3ff,%ebx\nor %rsi,%rbx\ndec %ecx\njnz 1b\n_e:\n";

fn run(src: &str, salt: u64, nan: bool) -> Vec<String> {
    let obj = testkit::assemble(src).expect("assemble");
    let mut failures = Vec::new();
    let w = testkit::window();
    for seed in 0..3u64 {
        let mut rng = Rng(0x5eed_5f02 ^ (salt << 8) ^ seed);
        // floats in [1, 2) (no NaN), or with a NaN or infinity now and then
        let data: Vec<u8> = (0..1024)
            .flat_map(|k| {
                let r = rng.u64();
                let f = if nan && r.is_multiple_of(97) {
                    [0x7fc0_1234u32, 0xff80_0000, 0x7f80_0001][k % 3]
                } else {
                    0x3f80_0000 | (r as u32 & 0x7f_ffff)
                };
                f.to_le_bytes()
            })
            .collect();
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        snap.gpr[vmmate_x86::state::reg::RSI] = w.data;
        snap.gpr[vmmate_x86::state::reg::RDI] = w.data + 0xc00;
        for (x, v) in snap.xmm.iter_mut().enumerate() {
            let f = 0x3f80_0000u64 | ((x as u64 * 0x1_2345) & 0x7f_ffff);
            *v = [f | f << 32, f | (f + 7) << 32];
        }
        let case = Case {
            name: "shuf1_t2",
            code: obj.func("p"),
            data: &data,
            snap,
            flag_mask: 0,
        };
        let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("interp");
        for on in [false, true] {
            let s0 = tier2_stats();
            let got = testkit::run_emulated(&case, Mode::Jit, cfg(on)).expect("jit");
            let s1 = tier2_stats();
            assert!(s1.regions > s0.regions, "no region (shuf1 {on}): {s1:?}");
            let d = testkit::diff(&want, &got, 0);
            if !d.is_empty() {
                failures.push(format!("seed {seed} nan {nan} shuf1 {on}:\n{d}"));
            }
        }
    }
    failures
}

#[test]
fn tier2_runs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    failures.extend(run(STRESS, 3, true));
    failures.extend(run(STRESS, 4, false));
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(4)].join("\n")
    );
}
