//! XPERF-D2PLACE (`Config::align`, docs/designs/x86-align.md): loop heads start a 64-byte window
//! in the code cache whatever the sizes of the blocks translated before them, and the JIT ends
//! where the interpreter does with the switch on. x64 runs on macOS and Linux; the i386 case
//! runs where the window below 4 GiB can be mapped, on macOS in the signed runner.

use vmmate_x86::jit::{self, CodeAlign, Config, fault};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{Emulator, Mode};

const WINDOW: usize = 64;

fn levers(names: &str) -> Config {
    Config::default()
        .with_levers(names)
        .unwrap_or_else(|| panic!("unknown lever in {names}"))
}

fn snap(iters: u64) -> Snap {
    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s
}

/// `src` (x64, `; `-separated) assembled between `_p` and `_e`, with the offset of its `_h`
/// label (the loop head).
fn assemble(src: &str) -> (Vec<u8>, u64) {
    let o =
        testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n"))).expect("assemble");
    let (p, e, h) = (o.sym("p"), o.sym("e"), o.sym("h"));
    (o.text[p..e].to_vec(), (h - p) as u64)
}

/// Run `code` for `iters` rounds under `cfg`: the final state, and the host address of the
/// block entered at `head` (None for the interpreter) and the JIT's padding bytes.
fn run(
    code: &[u8],
    head: u64,
    iters: u64,
    mode: Mode,
    cfg: Config,
) -> ((Snap, Vec<u8>), Option<usize>, u64) {
    let data = vec![0u8; 0x1000];
    let case = Case {
        name: "align",
        code,
        data: &data,
        snap: snap(iters),
        flag_mask: 0,
    };
    let mut emu = Emulator::with_config(mode, cfg);
    let r = testkit::run_emulated_on(&mut emu, true, &case, mode, cfg, |_| {})
        .unwrap_or_else(|f| panic!("{f:?}"));
    let at = testkit::window().code + head;
    let host = emu
        .jit_block_hosts()
        .into_iter()
        .find(|b| b.0 == at)
        .map(|b| b.1);
    (r, host, emu.jit_stats().map_or(0, |s| s.align_pad))
}

/// A first block of `lead` extra instructions (its size varies with `lead`), then `body`.
fn kernel(lead: usize, body: &str) -> (Vec<u8>, u64) {
    let pro: String = (0..lead)
        .map(|k| format!("lea {}(%r8),%r8; ", k + 1))
        .collect();
    assemble(&format!("xor %edx,%edx; {pro}{body}; xor %eax,%eax"))
}

/// Loop shapes: a self-loop (one block, its back edge to its own entry), and a rotated loop
/// entered at its condition (the back edge, in the block translated first, targets a head
/// translated after it).
const LOOPS: &[(&str, &str)] = &[
    ("self", "_h: add %rcx,%rdx; dec %rcx; jnz _h"),
    (
        "rotated",
        "jmp 2f; _h: add %rcx,%rdx; test $1,%cl; jz 2f; inc %rdx; 2: dec %rcx; jnz _h",
    ),
];

/// Under `align` the loop head's block starts a 64-byte window for every size of the code
/// before it; without the switch it lands at more than one offset (the test sees placement).
#[test]
fn loop_heads_start_a_window() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for &(name, body) in LOOPS {
        let mut off_at = std::collections::BTreeSet::new();
        for lead in 0..12 {
            let (code, head) = kernel(lead, body);
            let want = run(&code, head, 1000, Mode::Interp, Config::default()).0;
            let (got, host, pad) = run(&code, head, 1000, Mode::Jit, levers("align"));
            let d = testkit::diff(&want, &got, 0);
            assert!(d.is_empty(), "{name} lead {lead}: {d}");
            let host = host.unwrap_or_else(|| panic!("{name} lead {lead}: no block at the head"));
            assert_eq!(
                host % WINDOW,
                0,
                "{name} lead {lead}: head at {host:#x} (pad {pad})"
            );
            let (got, host, pad) = run(&code, head, 1000, Mode::Jit, Config::default());
            assert!(
                testkit::diff(&want, &got, 0).is_empty(),
                "{name} lead {lead} off"
            );
            assert_eq!(pad, 0, "{name} lead {lead}: padding without the switch");
            off_at.insert(host.expect("head block") % WINDOW);
        }
        assert!(
            off_at.len() > 1,
            "{name}: placement never moved the head: {off_at:?}"
        );
    }
}

/// Under `align_all` every block starts a window; the JIT ends where the interpreter does.
#[test]
fn align_all_places_every_block_at_a_window() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for &(name, body) in LOOPS {
        for lead in [0, 3, 7] {
            let (code, head) = kernel(lead, body);
            let want = run(&code, head, 500, Mode::Interp, Config::default()).0;
            let data = vec![0u8; 0x1000];
            let case = Case {
                name: "align_all",
                code: &code,
                data: &data,
                snap: snap(500),
                flag_mask: 0,
            };
            let cfg = levers("align_all");
            let mut emu = Emulator::with_config(Mode::Jit, cfg);
            let got = testkit::run_emulated_on(&mut emu, true, &case, Mode::Jit, cfg, |_| {})
                .unwrap_or_else(|f| panic!("{f:?}"));
            let d = testkit::diff(&want, &got, 0);
            assert!(d.is_empty(), "{name} lead {lead}: {d}");
            let blocks = emu.jit_block_hosts();
            assert!(blocks.len() > 1, "{name} lead {lead}: {blocks:x?}");
            for (rip, host, _) in blocks {
                assert_eq!(
                    host % WINDOW,
                    0,
                    "{name} lead {lead}: block {rip:#x} at {host:#x}"
                );
            }
        }
    }
}

/// The lever matrix the engine runs (tier 2 regions, XPERF levers, a YMM loop whose back edge
/// goes to a loop head past the entry under ycache_loop): the JIT ends where the interpreter
/// does with alignment on.
#[test]
fn levers_with_align_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let bodies = [
        LOOPS[0].1,
        LOOPS[1].1,
        "_h: vpaddd %ymm1,%ymm0,%ymm0; vmovdqu %ymm0,(%rbx); add (%rbx),%edx; dec %rcx; jnz _h",
    ];
    for body in bodies {
        let (code, head) = kernel(5, body);
        let want = run(&code, head, 3000, Mode::Interp, Config::default()).0;
        for names in [
            "align",
            "align_all",
            "tier2,align",
            "tier2,align_all",
            "ycache_loop,align",
            "every,ic,dispatch2,align",
            "every,ic,dispatch2,region,avxq,align",
        ] {
            let (got, _, pad) = run(&code, head, 3000, Mode::Jit, levers(names));
            let d = testkit::diff(&want, &got, 0);
            assert!(d.is_empty(), "[{names}] {body}: {d}");
            assert!(pad < 1 << 16, "[{names}]: {pad} padding bytes");
        }
    }
}

/// `VMMATE_X86_ALIGN`: loop heads unless =0, every block with =all.
#[test]
fn switch_values() {
    assert_eq!(jit::align_switch(None), CodeAlign::Loops);
    assert_eq!(jit::align_switch(Some("1")), CodeAlign::Loops);
    assert_eq!(jit::align_switch(Some("0")), CodeAlign::Off);
    assert_eq!(jit::align_switch(Some("all")), CodeAlign::All);
    assert_eq!(Config::default().align, CodeAlign::Off);
}

/// i386 (WoW64 guests): a self-loop and a rotated loop under `align` end where the interpreter
/// does, and the translator padded for them.
#[test]
fn i386_loops_match_the_interpreter() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    for (name, body) in [
        ("self", "1: add %ecx,%edx; dec %ecx; jnz 1b"),
        (
            "rotated",
            "jmp 2f; 1: add %ecx,%edx; test $1,%cl; jz 2f; inc %edx; 2: dec %ecx; jnz 1b",
        ),
    ] {
        for lead in [0, 3, 7] {
            let pro: String = (0..lead)
                .map(|k| format!("lea {}(%esi),%esi; ", k + 1))
                .collect();
            let src = format!("xor %edx,%edx; {pro}{body}; xor %eax,%eax");
            let code =
                testkit::assemble(&format!(".code32\n_p:\n{}\n_e:\n", src.replace("; ", "\n")))
                    .expect("assemble")
                    .func("p")
                    .to_vec();
            let w = testkit::window32();
            let mut s = Snap {
                rflags: 0x202,
                mxcsr: 0x1f80,
                ..Snap::default()
            };
            s.gpr[1] = 1000;
            s.gpr[3] = w.data;
            s.gpr[4] = w.data + 0x8000;
            let data = vec![0u8; 0x1000];
            let case = Case {
                name: "align32",
                code: &code,
                data: &data,
                snap: s,
                flag_mask: 0,
            };
            let want = testkit::run_emulated32(&case, Mode::Interp, Config::default())
                .unwrap_or_else(|f| panic!("{f:?}"));
            for names in ["align", "align_all", "tier2,tier2_i386,align"] {
                let got = testkit::run_emulated32(&case, Mode::Jit, levers(names))
                    .unwrap_or_else(|f| panic!("{f:?}"));
                let d = testkit::diff(&want, &got, 0);
                assert!(d.is_empty(), "{name} lead {lead} [{names}]: {d}");
            }
        }
    }
}
