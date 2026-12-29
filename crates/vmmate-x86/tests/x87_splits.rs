//! `Config::x87_splits` (`VMMATE_X86_X87_SPLITS=1`): the block's code
//! counts its entries and its x87 groups' starts by MXCSR controls and SW.PE, the translator
//! records what ends each group, and none of it changes what the block computes.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, x87splits};
use vmmate_x86::testkit::{self, Case, Snap};

#[test]
fn x87_splits_counts() {
    let _g = testkit::lock();
    let w = testkit::window();
    // four x87 groups: ended by an SSE move, an SSE float operation, then two integer moves
    let src = "_p:\nflds 0(%rbx)\nmovaps %xmm0, %xmm1\nflds 4(%rbx)\nmulps %xmm1, %xmm2\n\
               faddp\nmov %eax, %ecx\nfstps 0x200(%rbx)\nmov %eax, %edx\n_e:\n";
    let code = testkit::assemble(src).expect("assemble").func("p").to_vec();
    let mut data = vec![0u8; 0x400];
    data[0..4].copy_from_slice(&1.5f32.to_le_bytes());
    data[4..8].copy_from_slice(&2.25f32.to_le_bytes());
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name: "x87_splits",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: 0,
    };
    let base = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("runs");
    x87splits::reset();
    let on = Config {
        x87_splits: true,
        ..Config::default()
    };
    for _ in 0..3 {
        let r = testkit::run_emulated(&case, Mode::Jit, on).expect("runs");
        assert_eq!(
            testkit::diff(&base, &r, !0),
            "",
            "the counters change nothing"
        );
    }
    assert_eq!(
        f32::from_le_bytes(base.1[0x200..0x204].try_into().unwrap()),
        3.75
    );
    let hs = x87splits::heads();
    let h = hs
        .iter()
        .find(|h| h.head == w.code)
        .expect("the block is recorded");
    assert_eq!(h.entries, 3);
    let s = h.shape;
    assert_eq!((s.x87, s.groups), (4, 4));
    assert_eq!(
        s.ends,
        [1, 1, 2, 0, 0, 0],
        "sse_float sse_move int branch other end"
    );
    assert_eq!((s.sse_gaps, s.sse_gap_x87, s.int_gaps), (2, 2, 1));
    assert_eq!(h.x87, 12);
    assert_eq!(h.x87_by_end, [3, 3, 6, 0, 0, 0]);
    // MXCSR 0x1f80 (all masked, RC nearest, no FTZ/DAZ), SW.PE clear: bucket 0x7e
    let modes: Vec<(usize, u64)> = x87splits::ENTRY_MODES
        .iter()
        .enumerate()
        .map(|(k, n)| (k, n.load(Relaxed)))
        .filter(|e| e.1 != 0)
        .collect();
    assert_eq!(modes, vec![(0x7e, 12)]);
    let rep = x87splits::report(4);
    assert!(rep[0].contains("entries 3 x87 run 12"), "{rep:?}");
    assert!(
        rep.iter()
            .any(|l| l.contains("mxcsr controls 0x1f80") && l.ends_with("sw.pe 0: 12")),
        "{rep:?}"
    );
}
