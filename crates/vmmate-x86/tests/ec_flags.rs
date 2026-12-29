//! The lazy flags across an inline call into ARM64EC code. Tier 1 keeps the flag record
//! in x13/x14/x6/x7 (FOP, FRES, FS1, FS2) across CALL and RET (Config::x64_flags_calls), and the
//! code after a call reads FOP as the producer's kind wherever it keeps CF without knowing the
//! producer (INC/DEC's save_cf, a Jcc or ADC at a block entry). x6 and x7 are volatile in the
//! ARM64EC mapping, and x13/x14 are only reserved in compiled ARM64EC code: Wine's syscall
//! dispatcher and the unix side it reaches leave whatever they computed there. The resume stub
//! (back from RetToEntryThunk) went straight on to the continuation, so a game's save_cf helper
//! saw kinds like 0x9c with size 0x94 (0x1c + n * 0x6c0 for n = 22..27, PH1I) and took CF as
//! clear. The record is now saved by ec_call and loaded again by resume, as the host path (an
//! Exit::Boundary at the callee, the state untouched by the call) leaves it: each loop's
//! result equals that path's.
//!
//! The callee is real host code entered through an entry thunk, as in tier2_ec.rs: it adds 1 to
//! the u64 at RBX (x27) and leaves garbage in x6, x7, x13 and x14. Its own test binary: the EC
//! bitmap and the stubs are per emulator, the window is shared.

use vmmate_x86::jit::{Config, fault};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Emulator, Exit, Mode, testkit};

macro_rules! native_code {
    ($p:literal, $alt:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!(".globl ", $p, "vmm_ecfl_thunk"),
            concat!($p, "vmm_ecfl_thunk:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_ecfl_clobber) + 1"),
            concat!(".globl ", $p, "vmm_ecfl_clobber"),
            $alt,
            concat!($p, "vmm_ecfl_clobber:"),
            "stp x29, x30, [sp, #-16]!",
            "ldr x10, [x27]",
            "add x10, x10, #1",
            "str x10, [x27]",
            "mov x13, #0x949c",
            "mov x14, #0x1234",
            "mov x6, #0",
            "mov x7, #0x7fff",
            "ldp x29, x30, [sp], #16",
            "ret",
            resume = const std::mem::offset_of!(CpuState, resume),
        );
    };
}
#[cfg(target_os = "macos")]
native_code!("_", ".alt_entry _vmm_ecfl_clobber");
#[cfg(not(target_os = "macos"))]
native_code!("", "");

unsafe extern "C" {
    fn vmm_ecfl_clobber();
}

const N: u64 = 100;

#[test]
fn flags_survive_an_inline_call_into_arm64ec_code() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let f = vmm_ecfl_clobber as *const () as usize as u64;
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
    // CF before the call: set by STC (a materialized record) or a CMP's borrow (a SUB record in
    // FOP/FS1/FS2, r13d 1 below ecx 5); read after it by INC's kept CF, by ADC itself, by a Jcc,
    // by CMC (which materializes the record through the helper: a garbage size overflowed its
    // shift in a debug build)
    let loops = [
        "stc; call *8(%rbx); inc %edx; adc $0,%eax",
        "cmp %ecx,%r13d; call *8(%rbx); inc %edx; adc $0,%eax",
        "cmp %ecx,%r13d; call *8(%rbx); adc $0,%eax",
        "cmp %ecx,%r13d; call *8(%rbx); jnc 1f; inc %eax; 1:",
        "cmp %ecx,%r13d; call *8(%rbx); cmc; cmc; adc $0,%eax",
    ];
    let w = testkit::window();
    let mut bad = Vec::new();
    for body in loops {
        let src = format!("mov ${N},%r12d; 0: {body}; dec %r12d; jnz 0b; nop");
        let code = testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n")))
            .expect("assemble")
            .func("p")
            .to_vec();
        // SAFETY: the window is ours while the testkit lock is held.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        // the final nop: never run, the run's exit
        let end = w.code + code.len() as u64 - 1;
        let mut got = Vec::new();
        for inline in [false, true] {
            let mut emu = Emulator::with_config(
                Mode::Jit,
                Config {
                    inline_ec: inline,
                    ..Config::default()
                },
            );
            emu.add_exit(end);
            if inline {
                emu.set_ec_bitmap(map as u64);
            } else {
                emu.set_native_check(move |a| a >> 12 == f >> 12);
            }
            let counter = w.data + 0x1000;
            // SAFETY: the window's data region, ours under the testkit lock.
            unsafe { *(counter as *mut [u64; 2]) = [0, f] };
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = w.code;
            cpu.gpr[reg::RBX] = counter;
            cpu.gpr[reg::RCX] = 5;
            cpu.gpr[reg::R13] = 1;
            let sp = w.data + 0x8000;
            cpu.gpr[reg::RSP] = sp;
            let mut host_calls = 0u64;
            loop {
                // SAFETY: code, data and stack live in the window; the callee is this binary's.
                let exit = unsafe { emu.run(&mut cpu) };
                let rsp = cpu.gpr[reg::RSP];
                match exit {
                    Exit::Boundary(a) if a == end => break,
                    Exit::Boundary(a) if a == f => {
                        // the host's call, as native_call makes it: the callee's effect, the
                        // return address popped, the state (its flags) untouched
                        host_calls += 1;
                        // SAFETY: the window's data region and stack.
                        unsafe {
                            *(counter as *mut u64) += 1;
                            cpu.rip = *(rsp as *const u64);
                        }
                        cpu.gpr[reg::RSP] = rsp + 8;
                    }
                    e => panic!("{body}, inline {inline}: {e:?} at rip {:#x}", cpu.rip),
                }
            }
            // SAFETY: as above.
            let calls = unsafe { *(counter as *const u64) };
            assert_eq!(
                (calls, cpu.gpr[reg::RSP]),
                (N, sp),
                "{body}, inline {inline}"
            );
            if inline {
                assert!(host_calls < N, "{body}: no call went inline");
            }
            got.push(cpu.gpr[reg::RAX] as u32);
        }
        println!("{body}: eax host {} inline {}", got[0], got[1]);
        if got != [N as u32, N as u32] {
            bad.push(format!(
                "{body}: eax host {} inline {} (want {N})",
                got[0], got[1]
            ));
        }
    }
    // SAFETY: the mapping made above, which the emulators no longer read.
    unsafe { libc::munmap(map, len) };
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
