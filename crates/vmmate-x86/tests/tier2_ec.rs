//! Tier 2's profile and ARM64EC callees (ImageGlass under VMMATE_X86_TIER2). With
//! `Config::inline_ec` (the engine's x64 emulator) tier 1 enters an ARM64EC function inline
//! through its entry thunk and never hands the call to the host. The profile runs the loop in
//! the interpreter and gave up at the callee's first instruction, after the CALL, JMP or RET that
//! reached it: the run loop then handed the host a state tier 1 never does. When the stack below
//! RSP held the target (`push f; ret`, or a tail jump whose target was pushed and popped), that
//! state is `[RSP-8] == f`, which xtajit64.c's run_loop takes for a return into ARM64EC code: it
//! jumped to `f` without its entry thunk, on a stack misaligned by 8, and the callee's first
//! `stp` faulted. The profile now undoes such a transfer, and tier 1 runs it. A CALL through the
//! slot its own push overwrites (`call *-8(%rsp)`) is undone with the slot put back.
//!
//! The callee is real host code entered through an entry thunk, as in native_fpcr.rs; it adds 1
//! to the u64 at RBX (x27). Each loop reaches it, 200 times with tier 2 off and on, through
//! `call *8(%rbx)` or through a tail jump whose target was pushed and popped before it
//! (`push %rax; pop %rax; jmp *%rax`: [RSP-8] == target, as stale stack can hold) or through
//! `call *-8(%rsp)`. A run that leaves at the
//! callee (tier 1 does at a call it has not linked yet) is the host's, as run_loop has it: it
//! must not look like a return (`[RSP-8] == f`), and the test then makes the call as
//! native_call would (the callee's effect, then the return address popped).
//! Each loop runs again with the EC bitmap alone and no native predicate: the
//! indirect-branch stub enters ARM64EC code by the bitmap, and the profile followed the CALL into
//! the callee and ran its ARM64 bytes as x86 (a page fault at the callee), because it asked only
//! the run loop's `is_exit`. It now stops where the stub's bitmap marks the page.
//! Its own test binary: the EC bitmap and the stubs are per emulator, the window is shared.

use vmmate_x86::jit::{Config, fault, tier2_log, tier2_stats};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Emulator, Exit, Mode, testkit};

// ec_call (jit::build_stubs) enters the thunk with x9 = the function, x30 = the guest return
// address and sp = RSP; the thunk returns through `CpuState::resume`, as Wine's
// RetToEntryThunk does. vmm_t2ec_inc: [x27] += 1 (x27 is RBX in the ARM64EC mapping). On macOS
// the function is an alternate entry of the thunk's atom: as a symbol of its own, ld moved it
// away from the thunk and its offset word, and it had no entry thunk.
macro_rules! native_code {
    ($p:literal, $alt:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!(".globl ", $p, "vmm_t2ec_thunk"),
            concat!($p, "vmm_t2ec_thunk:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_t2ec_inc) + 1"),
            concat!(".globl ", $p, "vmm_t2ec_inc"),
            $alt,
            concat!($p, "vmm_t2ec_inc:"),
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
native_code!("_", ".alt_entry _vmm_t2ec_inc");
#[cfg(not(target_os = "macos"))]
native_code!("", "");

unsafe extern "C" {
    fn vmm_t2ec_inc();
}

const N: u64 = 200;

#[test]
fn tier2_leaves_calls_into_arm64ec_code_to_tier_1() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let f = vmm_t2ec_inc as *const () as usize as u64;
    // SAFETY: the word before the callee, in this binary's text.
    let off = unsafe { *((f - 4) as *const i32) };
    assert_eq!(off & 1, 1, "the callee lost its entry thunk word");
    let asm = |body: &str| {
        testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
            .expect("assemble")
            .func("p")
            .to_vec()
    };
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
    // what the profile log must show: the stop at the callee, or (a limit) the give-up at the
    // transfer into it, undone (the instruction's bytes locate it: FF D0 call *%rax, FF E0 jmp
    // *%rax)
    let stop = None;
    let (call_rax, jmp_rax) = (Some([0xff, 0xd0]), Some([0xff, 0xe0]));
    // (the profile's limits, tier2/mod.rs: MAX_DEPTH 4 inline calls, MAX_NODES 512 nodes,
    // first_budget's 512 steps for the first iteration; each loop reaches its limit at the
    // transfer into the callee)
    let nops = "nop; ".repeat(507);
    let loops = [
        (
            "call *8(%rbx)",
            format!("mov ${N},%r12d; 0: call *8(%rbx); dec %r12d; jnz 0b; nop"),
            stop,
        ),
        (
            "tail jmp *%rax",
            format!(
                "mov ${N},%r12d; 0: call 1f; dec %r12d; jnz 0b; jmp 2f; \
                 1: mov 8(%rbx),%rax; push %rax; pop %rax; jmp *%rax; 2: nop"
            ),
            stop,
        ),
        (
            "call *-8(%rsp)",
            format!(
                "mov ${N},%r12d; 0: mov 8(%rbx),%rax; mov %rax,-8(%rsp); call *-8(%rsp); \
                 dec %r12d; jnz 0b; nop"
            ),
            stop,
        ),
        (
            "push 8(%rbx); ret",
            format!(
                "mov ${N},%r12d; 0: call 1f; dec %r12d; jnz 0b; jmp 2f; \
                 1: push 8(%rbx); ret; 2: nop"
            ),
            stop,
        ),
        (
            "call at the depth limit",
            format!(
                "mov ${N},%r12d; 0: call 3f; dec %r12d; jnz 0b; jmp 9f; \
                 3: call 4f; ret; 4: call 5f; ret; 5: call 6f; ret; \
                 6: mov 8(%rbx),%rax; mov %rax,-16(%rsp); call *%rax; ret; 9: nop"
            ),
            call_rax,
        ),
        (
            "jmp at the node limit",
            format!(
                "mov ${N},%r12d; 0: call 1f; dec %r12d; jnz 0b; jmp 2f; \
                 1: mov 8(%rbx),%rax; push %rax; pop %rax; {nops}jmp *%rax; 2: nop"
            ),
            jmp_rax,
        ),
        (
            "jmp at the step budget",
            format!(
                "mov ${N},%r12d; 0: call 1f; dec %r12d; jnz 0b; jmp 2f; \
                 1: mov 8(%rbx),%rax; mov $253,%ecx; 3: dec %ecx; jnz 3b; \
                 push %rax; pop %rax; jmp *%rax; 2: nop"
            ),
            jmp_rax,
        ),
    ];
    let w = testkit::window();
    for (name, body, mark) in loops {
        let code = asm(&body);
        let why = match mark {
            None => format!("stops at {f:#x}"),
            Some(b) => {
                let at = code.windows(2).position(|x| x == b).expect("the transfer");
                format!("given up at {:#x}", w.code + at as u64)
            }
        };
        // SAFETY: the window is ours while the testkit lock is held.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        // the final nop: never run, the run's exit
        let end = w.code + code.len() as u64 - 1;
        for (t2, native) in [(0, true), (32, true), (0, false), (32, false)] {
            let mut emu = Emulator::with_config(
                Mode::Jit,
                Config {
                    inline_ec: true,
                    tier2: t2,
                    ..Config::default()
                },
            );
            emu.add_exit(end);
            emu.set_ec_bitmap(map as u64);
            if native {
                emu.set_native_check(move |a| a >> 12 == f >> 12);
            }
            let counter = w.data + 0x1000;
            // SAFETY: the window's data region, ours under the testkit lock.
            unsafe { *(counter as *mut [u64; 2]) = [0, f] };
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = w.code;
            cpu.gpr[reg::RBX] = counter;
            let sp = w.data + 0x8000;
            cpu.gpr[reg::RSP] = sp;
            let mut host_calls = 0u64;
            loop {
                // SAFETY: code, data and stack live in the window; the callee is this binary's.
                let exit = unsafe { emu.run(&mut cpu) };
                let rsp = cpu.gpr[reg::RSP];
                // SAFETY: the stack in the window.
                let (below, ra) = unsafe { (*((rsp - 8) as *const u64), *(rsp as *const u64)) };
                match exit {
                    Exit::Boundary(a) if a == end => break,
                    Exit::Boundary(a) if a == f => {
                        assert_ne!(
                            below,
                            f,
                            "{name}, tier2 {t2}, native check {native}: a call into ARM64EC code handed to the host as a \
                             return ([RSP-8] == target): run_loop would jump to it without its \
                             entry thunk\n{:#?}",
                            tier2_log()
                        );
                        host_calls += 1;
                        // SAFETY: the window's data region.
                        unsafe { *(counter as *mut u64) += 1 };
                        cpu.rip = ra;
                        cpu.gpr[reg::RSP] = rsp + 8;
                    }
                    e => panic!(
                        "{name}, tier2 {t2}, native check {native}: {e:?} at rip {:#x}, RSP {rsp:#x}\n{:#?}",
                        cpu.rip,
                        tier2_log()
                    ),
                }
            }
            // SAFETY: as above.
            let calls = unsafe { *(counter as *const u64) };
            assert_eq!(
                (calls, cpu.gpr[reg::RSP]),
                (N, sp),
                "{name}, tier2 {t2}, native check {native} ({host_calls} calls made by the host)"
            );
            println!(
                "{name}, tier2 {t2}, native check {native}: {host_calls} of {N} calls made by the host"
            );
            if t2 != 0 {
                assert!(
                    tier2_log().iter().any(|l| l.contains(why.as_str())),
                    "{name}: no profile line with {why:?}:\n{:#?}",
                    tier2_log()
                );
            }
        }
    }
    // SAFETY: the mapping made above, which the emulators no longer read.
    unsafe { libc::munmap(map, len) };
}

/// A region's indirect CALL stores the return address before its target guards (lower.rs,
/// `indirect`), so a missed guard used to leave tier 1 a CALL whose operand (`call *-8(%rsp)`,
/// or `call *-4(%rsp)`, half of it in the slot) held the return address: run again, it called
/// it. The loop calls one guest function 100 times, which then switches the operand's target to
/// another for the next 100. The callees count with ADD, which a region lowers on a memory
/// operand: an INC there stops the region inside the callee, before the loop's back edge, and
/// an x64 region without one may be refused (jit::TIER2_NO_LOOP).
#[test]
fn a_missed_guard_on_a_call_through_its_own_slot_reads_the_target_again() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    for o in [-8, -4] {
        let body = format!(
            "mov ${N},%r12d; lea 3f(%rip),%rax; mov %rax,16(%rbx); \
             0: mov 16(%rbx),%rax; mov %rax,{o}(%rsp); call *{o}(%rsp); dec %r12d; jnz 0b; \
             jmp 9f; 3: addq $1,24(%rbx); cmpq $100,24(%rbx); jne 5f; lea 4f(%rip),%rax; \
             mov %rax,16(%rbx); 5: ret; 4: addq $1,32(%rbx); ret; 9: nop"
        );
        let code = testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
            .expect("assemble")
            .func("p")
            .to_vec();
        // SAFETY: the window is ours while the testkit lock is held.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let end = w.code + code.len() as u64 - 1;
        for t2 in [0, 32] {
            let mut emu = Emulator::with_config(
                Mode::Jit,
                Config {
                    tier2: t2,
                    ..Config::default()
                },
            );
            emu.add_exit(end);
            let data = w.data + 0x1000;
            // SAFETY: the window's data region, ours under the testkit lock.
            unsafe { *(data as *mut [u64; 5]) = [0; 5] };
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = w.code;
            cpu.gpr[reg::RBX] = data;
            let sp = w.data + 0x8000;
            cpu.gpr[reg::RSP] = sp;
            // SAFETY: code, data and stack live in the window.
            let exit = unsafe { emu.run(&mut cpu) };
            // SAFETY: as above.
            let n = unsafe { *(data as *const [u64; 5]) };
            assert_eq!(
                (exit, n[3], n[4], cpu.gpr[reg::RSP]),
                (Exit::Boundary(end), 100, N - 100, sp),
                "call *{o}(%rsp), tier2 {t2}: rip {:#x}\n{:#?}",
                cpu.rip,
                tier2_log()
            );
            if t2 != 0 {
                assert!(
                    tier2_log()
                        .iter()
                        .any(|l| l.starts_with("region ") && l.contains("installed")),
                    "call *{o}(%rsp): no region installed:\n{:#?}",
                    tier2_log()
                );
            }
        }
    }
}

/// A guest fault in a region under Config::fault_flags in code that calls an ARM64EC function
/// inline (880 row 94 T4): an outer loop calls the callee through `call *8(%rbx)`, an
/// inner loop of 10 loads through a table whose entry 205 is address 8 (the CMP's CF and SF live
/// at the fault). With 1 and 2 profiled iterations the inner loop's region installs and the
/// fault deopts there; with 32 the profile reaches the callee and stops (no region runs it as
/// x86). Each run's fault state (RIP, registers, fault address, arithmetic flags) and the
/// callee's count are tier 1's, with the native predicate and with the EC bitmap alone.
#[test]
fn a_fault_in_a_region_between_arm64ec_calls_has_tier1_state() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    const ARITH_FLAGS: u64 = 0x8d5;
    let f = vmm_t2ec_inc as *const () as usize as u64;
    let body = "xor %edx,%edx; xor %esi,%esi; xor %r9d,%r9d; mov $30,%r12d; \
                0: call *8(%rbx); mov $10,%ecx; \
                1: mov 0x1000(%rbx,%rdx,8),%rbp; cmp %rcx,%r9; add (%rbp),%rsi; add $1,%rdx; \
                dec %rcx; jnz 1b; dec %r12d; jnz 0b; nop";
    let code = testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
        .expect("assemble")
        .func("p")
        .to_vec();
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
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let end = w.code + code.len() as u64 - 1;
    let data = w.data;
    let run = |t2: u32, native: bool| {
        // SAFETY: the window's data region, ours under the testkit lock: the counter, the
        // callee, the table (entry 205 is address 8) and the 8 words its pointers name.
        unsafe {
            std::ptr::write_bytes(data as *mut u8, 0, 0x3000);
            *(data as *mut [u64; 2]) = [0, f];
            for k in 0..300u64 {
                let p = if k == 205 {
                    8
                } else {
                    data + 0x2000 + 8 * (k & 7)
                };
                *((data + 0x1000 + 8 * k) as *mut u64) = p;
            }
            for k in 0..8u64 {
                *((data + 0x2000 + 8 * k) as *mut u64) = 3 * k + 1;
            }
        }
        let mut emu = Emulator::with_config(
            Mode::Jit,
            Config {
                inline_ec: true,
                fault_flags: true,
                tier2: t2,
                ..Config::default()
            },
        );
        emu.add_exit(end);
        emu.set_ec_bitmap(map as u64);
        if native {
            emu.set_native_check(move |a| a >> 12 == f >> 12);
        }
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = w.code;
        cpu.gpr[reg::RBX] = data;
        cpu.gpr[reg::RSP] = w.data + 0x8000;
        let before = tier2_stats();
        loop {
            // SAFETY: code, data and stack live in the window; the callee is this binary's.
            let exit = unsafe { emu.run(&mut cpu) };
            match exit {
                Exit::Boundary(a) if a == f => {
                    // the host's call, as run_loop makes it (the callee's effect, the return)
                    let rsp = cpu.gpr[reg::RSP];
                    // SAFETY: the window's data region and stack.
                    unsafe {
                        *(data as *mut u64) += 1;
                        cpu.rip = *(rsp as *const u64);
                    }
                    cpu.gpr[reg::RSP] = rsp + 8;
                }
                Exit::Fault(vmmate_x86::Fault::PageFault) => break,
                e => panic!(
                    "tier2 {t2}, native check {native}: {e:?} at rip {:#x}\n{:#?}",
                    cpu.rip,
                    tier2_log()
                ),
            }
        }
        let after = tier2_stats();
        // SAFETY: as above.
        let calls = unsafe { *(data as *const u64) };
        (
            (
                cpu.rip,
                cpu.gpr,
                cpu.fault_addr,
                cpu.rflags() & ARITH_FLAGS,
                calls,
            ),
            after.regions > before.regions,
            after.deopts > before.deopts,
        )
    };
    // (the gate's forced tier 2, VMMATE_X86_TIER2_FORCE or the tier2 lever, runs every arm at
    // its own iterations: the states still agree, the region expectations are this test's)
    let forced = std::env::var_os("VMMATE_X86_TIER2_FORCE").is_some()
        || std::env::var("VMMATE_X86_LEVERS_FORCE")
            .is_ok_and(|v| v.split(',').any(|l| l.trim() == "tier2"));
    for native in [true, false] {
        let (t1, _, _) = run(0, native);
        assert_eq!(
            (t1.2, t1.4),
            (8, 21),
            "native check {native}: tier 1's fault address and calls"
        );
        for t2 in [1, 2, 32] {
            let (got, region, deopt) = run(t2, native);
            assert_eq!(
                got,
                t1,
                "tier2 {t2}, native check {native}: (rip, registers, fault address, flags, \
                 calls) vs tier 1's\n{:#?}",
                tier2_log()
            );
            if forced {
                continue;
            }
            if t2 < 32 {
                assert!(
                    region && deopt,
                    "tier2 {t2}, native check {native}: region {region}, deopt {deopt}\n{:#?}",
                    tier2_log()
                );
            } else {
                assert!(
                    tier2_log()
                        .iter()
                        .any(|l| l.contains(&format!("stops at {f:#x}"))),
                    "tier2 32, native check {native}: the profile did not stop at the callee\n{:#?}",
                    tier2_log()
                );
            }
        }
    }
    // SAFETY: the mapping made above, which the emulators no longer read.
    unsafe { libc::munmap(map, len) };
}
