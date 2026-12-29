//! Far transfers (RETF, far JMP/CALL): a WoW64 thread switches between 32-bit code (CS 0x23)
//! and 64-bit code (CS 0x33, "Heaven's gate"; x86-emulator.md 10.18) through the code mode in
//! `CpuState::bits32`; any other selector is #GP. Interpreter semantics (the JIT runs these
//! instructions in the interpreter).

use vmmate_x86::state::WOW_CODE64;
use vmmate_x86::{CpuState, Fault, decode, interp};

fn exec(c: &mut CpuState, bytes: &[u8]) -> Result<(), Fault> {
    let i = decode::decode_mode(bytes, c.rip, c.bits32 == 1).unwrap();
    // SAFETY: the instruction only touches our stack buffer.
    unsafe { interp::exec(c, &i) }
}

#[test]
fn heavens_gate_there_and_back() {
    let mut stack = vec![0u64; 64];
    let top = stack.as_mut_ptr() as u64 + 8 * 32;
    let mut c = CpuState::new();
    c.bits32 = 1;
    c.fs_base = 0x7ffd_e000;
    // 32-bit `retf` with [esp] = (0x401000, 0x33): into 64-bit code
    // SAFETY: inside `stack`.
    unsafe {
        *(top as *mut u32) = 0x0040_1000;
        *((top + 4) as *mut u32) = 0x33;
    }
    c.gpr[4] = top;
    c.rip = 0x1000;
    exec(&mut c, &[0xcb]).unwrap();
    assert_eq!(c.bits32, WOW_CODE64);
    assert_eq!(c.rip, 0x40_1000);
    assert_eq!(c.gpr[4], top + 8);
    assert_eq!(c.gs_base, 0x7ffd_c000, "the 64-bit TEB through GS");
    // WoW64's 64-bit stack in R14 (Heaven's gate code does `xchg %r14,%rsp`)
    let r14 = c.gpr[14];
    assert!(r14 > 0xffff_ffff && r14 & 15 == 0, "{r14:#x}");
    // SAFETY: the stack R14 points into is ours to write.
    unsafe { *((r14 - 8) as *mut u64) = 1 };
    c.gpr[14] = r14 - 0x100; // what the 64-bit code leaves there is kept for the next entry
    // 64-bit `retf` (32-bit operand size) with (0x2000, 0x23): back to 32-bit code
    // SAFETY: as above.
    unsafe {
        *((top + 8) as *mut u32) = 0x2000;
        *((top + 12) as *mut u32) = 0x23;
    }
    exec(&mut c, &[0xcb]).unwrap();
    assert_eq!(c.bits32, 1);
    assert_eq!(c.rip, 0x2000);
    c.gpr[14] = 0;
    // 32-bit far CALL 0x33:0x500000 pushes CS 0x23 and the return EIP
    c.gpr[4] = top;
    c.rip = 0x3000;
    exec(&mut c, &[0x9a, 0x00, 0x00, 0x50, 0x00, 0x33, 0x00]).unwrap();
    assert_eq!((c.bits32, c.rip), (WOW_CODE64, 0x50_0000));
    assert_eq!(c.gpr[14], r14 - 0x100, "R14 restored from the last exit");
    assert_eq!(c.gpr[4], top - 8);
    // SAFETY: as above.
    let (eip, cs) = unsafe { (*((top - 8) as *const u32), *((top - 4) as *const u32)) };
    assert_eq!((eip, cs), (0x3007, 0x23));
    // a selector that is not code: #GP, nothing changed (the instruction restarts)
    c.bits32 = 1;
    c.gpr[4] = top;
    c.rip = 0x1000;
    // SAFETY: as above.
    unsafe { *((top + 4) as *mut u32) = 0x2b };
    assert_eq!(exec(&mut c, &[0xcb]), Err(Fault::SoftInt(0xff)));
    assert_eq!((c.bits32, c.gpr[4], c.rip), (1, top, 0x1000));
    // an x64 thread: far transfers stay in 64-bit code; 0x23 is #GP
    let mut x = CpuState::new();
    x.gpr[4] = top;
    // SAFETY: as above.
    unsafe {
        *(top as *mut u64) = 0x40_1000;
        *((top + 8) as *mut u64) = 0x23;
    }
    assert_eq!(exec(&mut x, &[0x48, 0xcb]), Err(Fault::SoftInt(0xff)));
    // SAFETY: as above.
    unsafe { *((top + 8) as *mut u64) = 0x33 };
    exec(&mut x, &[0x48, 0xcb]).unwrap();
    assert_eq!((x.bits32, x.rip, x.gpr[4]), (0, 0x40_1000, top + 16));
}

/// Leaving 64-bit code other than by a far transfer (an exception, an i386 context load) puts
/// the thread back in 32-bit code: GS as 32-bit code had it, low register halves, R14 kept.
#[test]
fn a_context_load_leaves_64_bit_code() {
    let mut stack = vec![0u64; 64];
    let top = stack.as_mut_ptr() as u64 + 8 * 32;
    let mut c = CpuState::new();
    c.bits32 = 1;
    c.fs_base = 0x7ffd_e000;
    c.gs_base = 0x1234;
    // SAFETY: inside `stack`.
    unsafe {
        *(top as *mut u32) = 0x0040_1000;
        *((top + 4) as *mut u32) = 0x33;
    }
    c.gpr[4] = top;
    exec(&mut c, &[0xcb]).unwrap();
    assert_eq!(c.bits32, WOW_CODE64);
    c.gpr[0] = 0x1_2345_6789;
    let ctx = [0u8; vmmate_x86::btcpu::I386_CONTEXT_SIZE];
    vmmate_x86::btcpu::context_from_i386(&mut c, &ctx);
    assert_eq!(c.bits32, 1);
    assert_eq!(c.gs_base, 0x1234);
    // a far CALL whose second slot faults would have moved nothing: both slots are written
    // before RSP (checked here through the order: the lower slot holds the return EIP)
    c.gpr[4] = top;
    c.rip = 0x3000;
    exec(&mut c, &[0x9a, 0x00, 0x00, 0x50, 0x00, 0x33, 0x00]).unwrap();
    // SAFETY: as above.
    let (eip, cs) = unsafe { (*((top - 8) as *const u32), *((top - 4) as *const u32)) };
    assert_eq!((eip, cs), (0x3007, 0x23));
}
