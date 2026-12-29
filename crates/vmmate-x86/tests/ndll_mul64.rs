//! Intrinsic::Mul64 (native.rs): Mono's `long` multiply helper bound at a direct call
//! site gives the x86 body's EAX, EDX, ECX, ESI and arithmetic flags for edge operands. Needs
//! the i386 window (`testkit::window32`).
#![cfg(any(target_os = "linux", target_os = "macos"))]

use vmmate_x86::jit::Config;
use vmmate_x86::jit::native::{Intrinsic, NativeBind, WINDOW_PRE};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const SRC: &str = ".code32\n_p:\npush %edi\npush %ebx\npush %ebp\npush %esi\ncall Lm\n\
    lea 16(%esp),%esp\npushf\npop %ebx\njmp 7f\n.p2align 4\nLm: push %esi\nmov 16(%esp),%ecx\n\
    mov 8(%esp),%esi\nmov %ecx,%eax\nmul %esi\nimul 12(%esp),%ecx\nadd %ecx,%edx\n\
    imul 20(%esp),%esi\nadd %esi,%edx\npop %esi\nret\n7: nop\n_e:\n";

/// EAX, ECX, EDX, EBX (the flags after the call), ESI after a * b, bound or not. `decoy`: the
/// body after the binding's window returns 0 (`xor eax,eax; xor edx,edx; pop esi; ret`), so
/// only the native code gives the product.
fn run(a: u64, b: u64, bound: bool, decoy: bool) -> [u64; 5] {
    let code = testkit::assemble(SRC).expect("assemble").func("p").to_vec();
    let w = testkit::window32();
    // SAFETY: the i386 window is mapped read/write for the life of the process; `lock`
    // callers are its only users.
    let mem = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, 0x1000) };
    mem.fill(0xcc);
    mem[..code.len()].copy_from_slice(&code);
    let f = code
        .windows(5)
        .position(|b| b == [0x56, 0x8b, 0x4c, 0x24, 0x10])
        .expect("Lm") as u64;
    if decoy {
        let at = f as usize + 11;
        mem[at..at + 6].copy_from_slice(&[0x31, 0xc0, 0x31, 0xd2, 0x5e, 0xc3]);
    }
    let lo = (f - WINDOW_PRE) as usize;
    let head = u128::from_le_bytes(mem[lo..lo + 16].try_into().unwrap());
    let cfg = Config {
        bits32: true,
        ..Config::default()
    };
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    if bound {
        let nb = NativeBind {
            f: None,
            ctx: 0,
            intrinsic: Intrinsic::Mul64,
            leaf: false,
            head,
            keep: u128::MAX,
            aux: 0,
            thunk: 0,
            thunk_expect: 0,
            stable_id: 0,
        };
        assert!(emu.bind_native(w.code + f, nb));
    }
    let mut cpu = CpuState::new();
    cpu.bits32 = 1;
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.mxcsr = 0x1f80;
    // ESI, EBP: a; EBX, EDI: b
    cpu.gpr[6] = a & 0xffff_ffff;
    cpu.gpr[5] = a >> 32;
    cpu.gpr[3] = b & 0xffff_ffff;
    cpu.gpr[7] = b >> 32;
    // SAFETY: the code and the stack live in the i386 window.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(end));
    let g = |r: usize| cpu.gpr[r] & 0xffff_ffff;
    // the arithmetic flags of EFLAGS (CF PF AF ZF SF OF)
    [g(0), g(1), g(2), g(3) & 0x8d5, g(6)]
}

#[test]
fn mul64_matches_the_x86_body() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let edge = [
        0u64,
        1,
        0xffff_ffff,
        0x1_0000_0000,
        0xffff_ffff_ffff_ffff,
        0x8000_0000_0000_0000,
        0x7fff_ffff_ffff_ffff,
        0x0123_4567_89ab_cdef,
        0xfedc_ba98_7654_3210,
        0x0000_0001_ffff_ffff,
    ];
    for &a in &edge {
        for &b in &edge {
            let want = run(a, b, false, false);
            let got = run(a, b, true, false);
            assert_eq!(got, want, "a {a:#x} b {b:#x}");
            assert_eq!(
                got[2] << 32 | got[0],
                a.wrapping_mul(b),
                "a {a:#x} b {b:#x}"
            );
        }
    }
}

#[test]
fn mul64_runs_natively_at_the_call_site() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let (a, b) = (0x0123_4567_89ab_cdef_u64, 0x0000_0001_ffff_ffff_u64);
    let got = run(a, b, true, true);
    assert_eq!(got[2] << 32 | got[0], a.wrapping_mul(b), "the x86 body ran");
    let x86 = run(a, b, false, true);
    assert_eq!((x86[0], x86[2]), (0, 0), "the decoy body");
}
