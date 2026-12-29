//! TIER3 WP-E (plan tier3-function-translation §3.3-E): guest code that
//! is a function unit crosses the native boundary and keeps its state. x86-64: a unit calls an
//! ARM64EC function, entered inline through its entry thunk (`Config::inline_ec`, ec_call) or
//! handed to the host at the call (the run loop's native_call), 200 times. i386 (WoW64): a unit
//! makes a direct native call in the middle of its block (the ncall stub with `direct_continue`).
//! Each run is made with the mark off and on (`unitrt::TEST_MARK`: every tier-1 translation a
//! unit), and the guest registers, flags and callee-saved XMM after the run must be equal and
//! as computed. The callee is real host code, as in tier2_ec.rs. The i386 test runs where the
//! window below 4 GiB can be mapped, on macOS in the signed runner.
//! Its own test binary: the mark and the EC bitmap are process-wide or per emulator.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::unitrt;
use vmmate_x86::jit::{Config, fault};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::{CpuState, Emulator, Exit, Mode, testkit};

// ec_call enters the thunk with x9 = the function, x30 = the guest return address and sp = RSP;
// the thunk returns through `CpuState::resume`. vmm_urec_inc: [x27] += 1 (x27 is RBX).
macro_rules! native_code {
    ($p:literal, $alt:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!(".globl ", $p, "vmm_urec_thunk"),
            concat!($p, "vmm_urec_thunk:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_urec_inc) + 1"),
            concat!(".globl ", $p, "vmm_urec_inc"),
            $alt,
            concat!($p, "vmm_urec_inc:"),
            "stp x29, x30, [sp, #-16]!",
            "ldr x10, [x27]",
            "add x10, x10, #1",
            "str x10, [x27]",
            "ldp x29, x30, [sp], #16",
            "ret",
            resume = const std::mem::offset_of!(CpuState, resume),
        );
    };
}
#[cfg(target_os = "macos")]
native_code!("_", ".alt_entry _vmm_urec_inc");
#[cfg(not(target_os = "macos"))]
native_code!("", "");

unsafe extern "C" {
    fn vmm_urec_inc();
}

const N: u64 = 200;

/// The mark on for one run, off again when it ends (a failed assertion included).
struct Mark;

impl Mark {
    fn set(on: bool) -> Mark {
        unitrt::TEST_MARK.store(on as u64, Relaxed);
        unitrt::TEST_MARK_RIP.store(0, Relaxed);
        unitrt::TEST_MARK_SKIP.store(0, Relaxed);
        Mark
    }
}

impl Drop for Mark {
    fn drop(&mut self) {
        unitrt::TEST_MARK.store(0, Relaxed);
    }
}

/// What a run leaves: the GPRs, the arithmetic flags, XMM6 (callee-saved in both ABIs) and the
/// callee's count.
type Seen = ([u64; 16], u64, [u64; 2], u64);

#[test]
fn a_unit_calling_arm64ec_code_keeps_its_state_across_the_call() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let f = vmm_urec_inc as *const () as usize as u64;
    // SAFETY: the word before the callee, in this binary's text.
    let off = unsafe { *((f - 4) as *const i32) };
    assert_eq!(off & 1, 1, "the callee lost its entry thunk word");
    // the EC code map (bit (a >> 12) & 7 of byte a >> 15), reserved lazily: the function's page
    let len = (1usize << 48) >> 15;
    // SAFETY: a fresh anonymous mapping, unmapped below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    // SAFETY: inside the mapping.
    unsafe { *(map as *mut u8).add((f >> 15) as usize) |= 1 << ((f >> 12) & 7) };
    let body = format!(
        "mov $0x1111,%ebp; mov $0x2222,%esi; mov $0x3333,%edi; mov $0x4444,%r13d; \
         mov $0x5555,%r14d; mov $0x6666,%r15d; mov $0x7777,%eax; movq %rax,%xmm6; \
         mov ${N},%r12d; xor %r8d,%r8d; \
         0: call *8(%rbx); add %rbp,%r8; add %rsi,%r8; add %r15,%r8; dec %r12d; jnz 0b; \
         add %r13,%r14; cmp %rdi,%r8; nop"
    );
    let code = testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
        .expect("assemble")
        .func("p")
        .to_vec();
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let end = w.code + code.len() as u64 - 1;
    let counter = w.data + 0x1000;
    let sp = w.data + 0x8000;
    for inline_ec in [true, false] {
        let mut seen: Vec<Seen> = Vec::new();
        for mark in [false, true] {
            let _m = Mark::set(mark);
            let units = unitrt::UNITS_PUBLISHED.load(Relaxed);
            let mut emu = Emulator::with_config(
                Mode::Jit,
                Config {
                    inline_ec,
                    ..Config::default()
                },
            );
            emu.add_exit(end);
            emu.set_ec_bitmap(map as u64);
            emu.set_native_check(move |a| a >> 12 == f >> 12);
            // SAFETY: the window's data region, ours under the testkit lock.
            unsafe { *(counter as *mut [u64; 2]) = [0, f] };
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = w.code;
            cpu.gpr[reg::RBX] = counter;
            cpu.gpr[reg::RSP] = sp;
            loop {
                // SAFETY: code, data and stack live in the window; the callee is this binary's.
                let exit = unsafe { emu.run(&mut cpu) };
                let rsp = cpu.gpr[reg::RSP];
                match exit {
                    Exit::Boundary(a) if a == end => break,
                    // the host's call, as native_call makes it: the callee, then the return
                    Exit::Boundary(a) if a == f => {
                        // SAFETY: the window's stack and data region.
                        unsafe {
                            *(counter as *mut u64) += 1;
                            cpu.rip = *(rsp as *const u64);
                        }
                        cpu.gpr[reg::RSP] = rsp + 8;
                    }
                    e => panic!(
                        "inline_ec {inline_ec}, mark {mark}: {e:?} at rip {:#x}",
                        cpu.rip
                    ),
                }
            }
            let made = unitrt::UNITS_PUBLISHED.load(Relaxed) - units;
            assert_eq!(
                made > 0,
                mark,
                "inline_ec {inline_ec}, mark {mark}: {made} units published"
            );
            // SAFETY: as above.
            let calls = unsafe { *(counter as *const u64) };
            seen.push((cpu.gpr, cpu.rflags() & fl::ARITH, cpu.xmm[6], calls));
        }
        let (g, flags, xmm6, calls) = seen[1];
        assert_eq!(
            seen[0], seen[1],
            "inline_ec {inline_ec}: the unit's run differs"
        );
        assert_eq!(calls, N, "inline_ec {inline_ec}");
        assert_eq!(
            (
                g[reg::RSP],
                g[reg::RBX],
                g[reg::RBP],
                g[reg::RSI],
                g[reg::RDI],
                g[reg::R8],
                g[reg::R12],
                g[reg::R13],
                g[reg::R14],
                g[reg::R15],
                xmm6[0],
            ),
            (
                sp,
                counter,
                0x1111,
                0x2222,
                0x3333,
                N * (0x1111 + 0x2222 + 0x6666),
                0,
                0x4444,
                0x4444 + 0x5555,
                0x6666,
                0x7777,
            ),
            "inline_ec {inline_ec}"
        );
        // cmp %rdi,%r8: r8 > rdi, unsigned and signed
        assert_eq!(
            flags & (fl::CF | fl::ZF | fl::SF | fl::OF),
            0,
            "inline_ec {inline_ec}"
        );
    }
    // SAFETY: the mapping made above, which the emulators no longer read.
    unsafe { libc::munmap(map, len) };
}

/// The native stand-in for `Lf` (whose x86 body returns 3): returns 10.
unsafe extern "C" fn ten(
    _: *mut CpuState,
    _: u64,
    _: u64,
    _: u64,
    _: u64,
) -> vmmate_x86::jit::native::NativeRet {
    vmmate_x86::jit::native::NativeRet::ret(10, 0)
}

#[test]
fn an_i386_unit_keeps_its_state_across_a_direct_native_call() {
    if testkit::skip_i386() {
        return;
    }
    use vmmate_x86::jit::native::{Intrinsic, NativeBind, WINDOW_PRE};
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = ".code32\n_p:\nmov $0x1111,%ebp\nmov $0x2222,%esi\nmov $0x3333,%edi\n\
               mov $0x4444,%ebx\nmov $0x7777,%eax\nmovd %eax,%xmm6\nmov $5,%ecx\n\
               xor %edx,%edx\n1: call Lf\nadd %eax,%edx\nadd %esi,%edx\nadd %ebx,%edx\n\
               dec %ecx\njnz 1b\nadd %ebp,%edi\ncmp %edi,%edx\njmp 7f\n.p2align 6\nnop\n\
               nop\nnop\nnop\nnop\nLf: mov $3,%eax\nret\n7: nop\n_e:\n";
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
    let end = w.code + code.len() as u64;
    let sp = w.data + 0x8000;
    let mut seen: Vec<Seen> = Vec::new();
    for mark in [false, true] {
        let _m = Mark::set(mark);
        let units = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let mut emu = Emulator::with_config(
            Mode::Jit,
            Config {
                bits32: true,
                ..Config::default()
            },
        );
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
        let mut cpu = Box::new(CpuState::new());
        cpu.bits32 = 1;
        cpu.rip = w.code;
        cpu.gpr[reg::RSP] = sp;
        cpu.mxcsr = 0x1f80;
        // SAFETY: the code and the stack live in the i386 window.
        let e = unsafe { emu.run(&mut cpu) };
        assert_eq!(e, Exit::Boundary(end), "mark {mark}");
        let made = unitrt::UNITS_PUBLISHED.load(Relaxed) - units;
        assert_eq!(made > 0, mark, "mark {mark}: {made} units published");
        seen.push((cpu.gpr, cpu.rflags() & fl::ARITH, cpu.xmm[6], 0));
    }
    assert_eq!(seen[0], seen[1], "the unit's run differs");
    let (g, flags, xmm6, _) = seen[1];
    let m = |r: usize| g[r] & 0xffff_ffff;
    assert_eq!(
        (
            m(reg::RSP),
            m(reg::RBX),
            m(reg::RBP),
            m(reg::RSI),
            m(reg::RDI),
            m(reg::RCX),
            m(reg::RDX),
            xmm6[0] & 0xffff_ffff,
        ),
        (
            sp & 0xffff_ffff,
            0x4444,
            0x1111,
            0x2222,
            0x3333 + 0x1111,
            0,
            5 * (10 + 0x2222 + 0x4444),
            0x7777,
        ),
        "the x86 body ran instead of the binding, or state was lost across the call"
    );
    // cmp %edi,%edx: edx > edi
    assert_eq!(flags & (fl::CF | fl::ZF | fl::SF | fl::OF), 0);
}
