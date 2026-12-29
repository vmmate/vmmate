//! Position-independent translations (docs/designs/x86-tso-cache.md): every guest address a
//! translation derives from its own rip is tagged, so a cached block loads at another image
//! base. The oracle: the same bytes at two addresses 64 KiB * k apart, translated at both; the
//! first, its tagged addresses moved, equals the second word for word (`jit::tc_shift_check`).
//! An untagged rip-derived address (a return address, exit rip, RIP-relative operand) shows as
//! a differing word.

use vmmate_x86::jit::{self, Config, Jit};
use vmmate_x86::testkit;

/// Forms that put rip-derived addresses into code: branches, calls, returns, RIP-relative
/// loads, stores, LEAs, read-modify-writes, SSE/AVX/x87 memory operands, faults, loops.
const FORMS: &[&str] = &[
    "call 1f\n1: ret",
    "call 1f\nret\n1: ret",
    "sub rsp, 40\ncall 1f\nadd rsp, 40\nret\n1: xor eax, eax\nret",
    "test ecx, ecx\njz 1f\ncall 2f\n1: ret\n2: ret",
    "jmp 1f\nnop\n1: ret",
    "cmp rax, rcx\njne 1f\nmov eax, 1\n1: ret",
    "lea rax, [rip + 0x1234]\nret",
    "lea eax, [rip + 0x1234]\nret",
    "mov rax, qword ptr [rip + 0x100]\nret",
    "mov qword ptr [rip + 0x100], rcx\nret",
    "add dword ptr [rip + 0x80], 5\nret",
    "lock xadd qword ptr [rip + 0x80], rax\nret",
    "cmp byte ptr [rip + 0x40], 0\nje 1f\nret\n1: ud2",
    "movaps xmm0, xmmword ptr [rip + 0x200]\naddps xmm1, xmm0\nret",
    "vmovups ymm0, ymmword ptr [rip + 0x200]\nvaddps ymm1, ymm1, ymm0\nret",
    "fld qword ptr [rip + 0x300]\nfstp qword ptr [rip + 0x308]\nret",
    "call qword ptr [rip + 0x400]\nret",
    "jmp qword ptr [rip + 0x400]",
    "push rbx\ncall 1f\npop rbx\nret\n1: ret",
    "mov ecx, 10\n1: dec ecx\njnz 1b\nret",
    "loop 1f\n1: ret",
    "jrcxz 1f\nnop\n1: ret",
    "int3",
    "ud2",
    "hlt",
    "xor eax, eax\nret 16",
    "pushfq\npopfq\nret",
    "mov rax, qword ptr [rip + 0x100]\nmov rcx, qword ptr [rax + 8]\nadd rcx, qword ptr [rip + 0x108]\nmov qword ptr [rip + 0x110], rcx\nret",
    "mov eax, dword ptr gs:[0x30]\nret",
    "cpuid\nret",
    "rep movsb\nret",
    "movzx eax, byte ptr [rip + 0x50]\nsetne byte ptr [rip + 0x51]\nret",
    "cmovne rax, qword ptr [rip + 0x60]\nret",
    "imul rax, qword ptr [rip + 0x60], 7\nret",
    "bt dword ptr [rip + 0x60], 3\njc 1f\nret\n1: ret",
    "div qword ptr [rip + 0x70]\nret",
    "pshufb xmm0, xmmword ptr [rip + 0x200]\nret",
    "cvtsi2sd xmm0, qword ptr [rip + 0x70]\nsqrtsd xmm0, xmm0\nret",
];

fn check(j: &mut Jit, src: &str) -> Option<usize> {
    let obj = testkit::assemble(&format!(".intel_syntax noprefix\n{src}\n"))
        .unwrap_or_else(|e| panic!("assemble {src:?}: {e}"));
    let mut tagged = None;
    for k in [1u64, 3, 0x40] {
        match jit::tc_shift_check(j, &obj.text, 0x10000 * k) {
            Ok(n) => tagged = n,
            Err(e) => panic!("{src:?} at delta {:#x}: {e}", 0x10000 * k),
        }
    }
    tagged
}

#[test]
fn rip_derived_addresses_are_all_tagged() {
    let _g = testkit::lock();
    let mut j = Jit::new(Config::default());
    let mut pic = 0;
    for f in FORMS {
        if let Some(n) = check(&mut j, f) {
            pic += 1;
            // a block holding a rip-derived address tags at least one
            if f.contains("rip") || f.contains("call") || f.contains("j") {
                assert!(n > 0, "{f:?}: no guest address tagged");
            }
        }
    }
    assert!(
        pic >= FORMS.len() - 2,
        "only {pic} of {} position-independent",
        FORMS.len()
    );
}

/// EIP-relative (0x67) operands wrap at 4 GiB: a translation holding one is never
/// position-independent (the translator marks it), and whatever it emits shifts consistently.
#[test]
fn eip_relative_never_moves_wrongly() {
    let _g = testkit::lock();
    let mut j = Jit::new(Config::default());
    check(&mut j, "mov eax, dword ptr [eip + 0x100]\nret");
    check(&mut j, "lea eax, [eip + 0x100]\nret");
}

/// `Config::x87_f64` (docs/designs/x86-x87-f64.md): a double run's first pass loads and
/// stores the memory operands of all its instructions before the main loop reaches them, so
/// each operand is tagged by its own instruction's RIP-relative mark, never by the instruction
/// translated before the run: a RIP-relative operand is tagged (else a block cached at another
/// image base reads the old address), an absolute one never moves.
#[test]
fn x87_f64_runs_tag_their_own_operands() {
    use std::sync::atomic::Ordering::Relaxed;
    let _g = testkit::lock();
    let mut j = Jit::new(Config {
        x87_f64: true,
        ..Config::default()
    });
    for f in [
        "fld qword ptr [rip + 0x300]\nfadd qword ptr [rip + 0x308]\nfmul dword ptr [rip + 0x310]\nfstp qword ptr [rip + 0x318]\nret",
        "mov rax, qword ptr [rip + 0x100]\nfld qword ptr [0x7000]\nfadd qword ptr [0x7008]\nfmul st, st(0)\nfstp qword ptr [0x7010]\nret",
        "mov eax, dword ptr [0x7000]\nfld qword ptr [rip + 0x300]\nfadd qword ptr [0x7008]\nfsub qword ptr [rip + 0x308]\nfstp qword ptr [rip + 0x310]\nret",
    ] {
        let runs = jit::X87_F64_RUNS.load(Relaxed);
        assert!(
            check(&mut j, f).is_some(),
            "{f:?}: not position-independent"
        );
        assert!(
            jit::X87_F64_RUNS.load(Relaxed) > runs,
            "{f:?}: no double run translated"
        );
    }
}

/// `Config::call_inline` (docs/designs/xlat-2x-plan.md §8): an inlined CALL pushes
/// its return address and the inlined RET compares the popped one against it, so both are
/// rip-derived and tagged; a block holding a call translated inline shifts cleanly.
#[test]
fn inlined_calls_shift_cleanly() {
    use std::sync::atomic::Ordering::Relaxed;
    let _g = testkit::lock();
    let mut j = Jit::new(Config {
        call_inline: true,
        ..Config::default()
    });
    for f in [
        "call 1f\nret\n1: ret",
        "sub rsp, 40\ncall 1f\nadd rsp, 40\nret\n1: xor eax, eax\nret",
        "push rbx\ncall 1f\npop rbx\nret\n1: ret",
        "call 1f\nmov rax, qword ptr [rip + 0x100]\nret\n1: lea rcx, [rip + 0x80]\nret",
        "call 1f\nadd eax, 1\nret\n1: xor eax, eax\nret 8",
    ] {
        let sites = jit::CALLINL_SITES.load(Relaxed);
        let tagged = check(&mut j, f);
        assert!(
            jit::CALLINL_SITES.load(Relaxed) > sites,
            "{f:?}: no call translated inline"
        );
        assert!(tagged.is_some_and(|n| n > 0), "{f:?}: {tagged:?} tagged");
    }
}

/// The benchmark kernels (oracle/kernels.s): larger real code, every block entry.
#[test]
fn kernels_shift_cleanly() {
    let _g = testkit::lock();
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/oracle/kernels.s"))
        .expect("kernels.s");
    let obj = testkit::assemble(&src).expect("assemble kernels");
    let mut j = Jit::new(Config::default());
    let mut blocks = 0;
    // every function entry, and every 4-byte offset into its first 64 bytes that decodes
    for (name, at) in &obj.syms {
        for k in (0..64).step_by(4) {
            let code = &obj.text[at + k..];
            let code = &code[..code.len().min(0x2000)];
            match jit::tc_shift_check(&mut j, code, 0x20000) {
                Ok(Some(_)) => blocks += 1,
                Ok(None) => {}
                Err(e) => panic!("kernels.s {name}+{k:#x}: {e}"),
            }
        }
    }
    assert!(blocks > 20, "{blocks} blocks checked");
}

/// Random byte streams (biased toward RIP-relative ModRM, branches and calls): whatever they
/// decode to, the translation shifts cleanly or is not position-independent.
#[test]
fn random_streams_shift_cleanly() {
    let _g = testkit::lock();
    let mut j = Jit::new(Config::default());
    let mut rng = testkit::Rng(0x7a5c_ac4e_0001);
    let n: usize = std::env::var("VMMATE_X86_SHIFT_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4000);
    // (opcode bytes, displacement/immediate length): displacements stay small, so look-ahead
    // stays inside the mapping (a far one would read outside: not position-independent, and
    // without the emulator's signal handlers a read of an unmapped page is fatal here)
    let picks: &[(&[u8], usize)] = &[
        (&[0x48, 0x8b, 0x05], 4),       // mov rax, [rip+d32]
        (&[0x48, 0x8d, 0x0d], 4),       // lea rcx, [rip+d32]
        (&[0x0f, 0x28, 0x05], 4),       // movaps xmm0, [rip+d32]
        (&[0x83, 0x3d], 5),             // cmp dword [rip+d32], imm8
        (&[0xff, 0x15], 4),             // call [rip+d32]
        (&[0xe8], 4),                   // call rel32
        (&[0xe9], 4),                   // jmp rel32
        (&[0x0f, 0x84], 4),             // je rel32
        (&[0x74], 1),                   // je rel8
        (&[0xeb], 1),                   // jmp rel8
        (&[0xc5, 0xfc, 0x10, 0x05], 4), // vmovups ymm0, [rip+d32]
        (&[0xdd, 0x05], 4),             // fld qword [rip+d32]
        (&[0x48, 0x01, 0xc8], 0),       // add rax, rcx
        (&[0x48, 0x31, 0xc0], 0),       // xor rax, rax
        (&[0x0f, 0xaf, 0xc1], 0),       // imul eax, ecx
        (&[0x48, 0x83, 0xc4], 1),       // add rsp, imm8
        (&[0x50], 0),                   // push rax
        (&[0x59], 0),                   // pop rcx
        (&[0xc3], 0),                   // ret
        (&[0xf3, 0x0f, 0x58, 0xc1], 0), // addss xmm0, xmm1
        (&[0xd8, 0xc1], 0),             // fadd st, st(1)
        (&[0x00, 0x00], 0),             // add [rax], al
    ];
    let (mut pic, mut tagged) = (0, 0);
    for case in 0..n {
        let mut code = Vec::new();
        while code.len() < 48 {
            let (op, dl) = *testkit::Rng::pick(&mut rng, picks);
            code.extend_from_slice(op);
            // a small displacement (forward or backward) or immediate
            let d = (rng.u64() % 0x180) as i32 - 0x40;
            code.extend_from_slice(&d.to_le_bytes()[..dl.min(4)]);
            if dl == 5 {
                code.push(rng.u64() as u8);
            }
        }
        match jit::tc_shift_check(&mut j, &code, 0x10000 * (1 + rng.u64() % 64)) {
            Ok(Some(t)) => {
                pic += 1;
                tagged += t;
            }
            Ok(None) => {}
            Err(e) => panic!("case {case} {code:02x?}: {e}"),
        }
        if case % 512 == 511 {
            j.flush();
        }
    }
    assert!(
        pic > n / 4 && tagged > pic,
        "{pic} of {n} position-independent, {tagged} tagged"
    );
}

/// `Config::nzcv_carrier`: a block edge whose flags state is known only at run time
/// materializes through the helper, and the site it passes is a constant, never the block's
/// rip, so every form still shifts cleanly with the carrier on.
#[test]
fn carrier_edges_shift_cleanly() {
    let _g = testkit::lock();
    for x87_f64 in [false, true] {
        let mut j = Jit::new(Config {
            nzcv_carrier: true,
            x87_f64,
            ..Config::default()
        });
        for f in FORMS {
            check(&mut j, f);
        }
    }
}
