//! An i386 direct native call in the middle of a block (native-dlls.md 6.3, `direct_native`
//! with `direct_continue`, both on by default): the block goes on after the call, and every
//! round gets the native function's result. Also the executable with a native binding that
//! the lever-off identity check dumps (x86-emulator.md 10.47: without `call_cont` such a
//! continuation has no patchable word). Needs the i386 window (`testkit::window32`).
#![cfg(any(target_os = "linux", target_os = "macos"))]

use vmmate_x86::jit::Config;
use vmmate_x86::jit::native::{Intrinsic, NativeBind, NativeRet, WINDOW_PRE};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// The native stand-in for `Lf` (whose x86 body returns 3): returns 10.
unsafe extern "C" fn ten(_: *mut CpuState, _: u64, _: u64, _: u64, _: u64) -> NativeRet {
    NativeRet::ret(10, 0)
}

#[test]
fn direct_native_call_mid_block() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let src = ".code32\n_p:\nmov $5,%ecx\nxor %edx,%edx\n1: call Lf\nadd %eax,%edx\ndec %ecx\n\
               jnz 1b\njmp 7f\n.p2align 6\nnop\nnop\nnop\nnop\nnop\nLf: mov $3,%eax\nret\n\
               7: nop\n_e:\n";
    let code = testkit::assemble(src).expect("assemble").func("p").to_vec();
    let w = testkit::window32();
    // SAFETY: the i386 window is mapped read/write for the life of the process; `lock`
    // callers are its only users.
    let mem = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, 0x1000) };
    mem.fill(0xcc);
    mem[..code.len()].copy_from_slice(&code);
    let f = code
        .windows(6)
        .position(|b| b == [0xb8, 3, 0, 0, 0, 0xc3])
        .expect("Lf") as u64;
    let lo = (f - WINDOW_PRE) as usize;
    let head = u128::from_le_bytes(mem[lo..lo + 16].try_into().unwrap());
    let cfg = Config {
        bits32: true,
        ..Config::default()
    };
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let nb = NativeBind {
        f: Some(ten),
        ctx: 0,
        intrinsic: Intrinsic::None,
        leaf: false,
        head,
        keep: u128::MAX,
        aux: 0,
        thunk: 0,
        thunk_expect: 0,
        stable_id: 0,
    };
    assert!(emu.bind_native(w.code + f, nb));
    let mut cpu = CpuState::new();
    cpu.bits32 = 1;
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.mxcsr = 0x1f80;
    // SAFETY: the code and the stack live in the i386 window.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(end));
    assert_eq!(
        cpu.gpr[2] & 0xffff_ffff,
        5 * 10,
        "the x86 body ran instead of the binding"
    );
}
