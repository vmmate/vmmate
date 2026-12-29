//! JIT behaviour that the oracle comparisons do not show: translation actually happens, blocks
//! chain, helpers are rare in hot loops, invalidation works, faults surface at the right RIP.

use vmmate_x86::jit::{Config, Tso, probe};
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

fn code_of(body: &str) -> Vec<u8> {
    let obj =
        testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"))).expect("assemble");
    obj.func("p").to_vec()
}

/// Run `code` in the shared window; returns (cpu, emulator).
fn run(code: &[u8], cfg: Config, setup: impl FnOnce(&mut CpuState)) -> (CpuState, Emulator, Exit) {
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    setup(&mut cpu);
    // SAFETY: code and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    (cpu, emu, exit)
}

/// VMMATE_X86_PROBE unset: no probe marker reaches a translation.
#[test]
fn without_probes_no_marker_is_emitted() {
    let _g = testkit::lock();
    assert!(!probe::any());
    let code = code_of("mov $1,%eax; sub $1,%eax; jnz 1f; mov $7,%ebx; 1: nop");
    let (cpu, emu, exit) = run(&code, Config::default(), |_| {});
    assert!(matches!(exit, Exit::Boundary(_)));
    assert_eq!(cpu.gpr[3], 7);
    let st = emu.jit_stats().unwrap();
    assert_eq!(st.helper_insts, 0, "{st:?}");
}

#[test]
fn hot_loop_is_translated_and_chained() {
    let _g = testkit::lock();
    let code = code_of("mov $100000,%ecx; xor %eax,%eax; 1: add %rcx,%rax; dec %rcx; jnz 1b");
    let (cpu, emu, exit) = run(&code, Config::default(), |_| {});
    assert!(matches!(exit, Exit::Boundary(_)));
    assert_eq!(cpu.gpr[0], 100000 * 100001 / 2);
    let st = emu.jit_stats().unwrap();
    assert!(st.blocks >= 2 && st.blocks <= 4, "{st:?}");
    assert_eq!(st.helper_insts, 0, "{st:?}");
    // the loop runs chained: a handful of dispatcher round trips, not 100000
    assert!(st.dispatches < 10, "{st:?}");
}

/// `Config::block_spin` (diagnostic) delays every block entry and changes nothing else.
#[test]
fn block_spin_keeps_results() {
    let _g = testkit::lock();
    let code = code_of("mov $1000,%ecx; xor %eax,%eax; 1: add %rcx,%rax; dec %rcx; jnz 1b");
    for spin in [0, 1, 300] {
        let cfg = Config {
            block_spin: spin,
            ..Config::default()
        };
        let (cpu, _, exit) = run(&code, cfg, |_| {});
        assert!(matches!(exit, Exit::Boundary(_)), "spin {spin}");
        assert_eq!(cpu.gpr[0], 1000 * 1001 / 2, "spin {spin}");
        assert_eq!(cpu.gpr[1], 0, "spin {spin}");
    }
}

#[test]
fn calls_and_returns_use_the_indirect_table() {
    let _g = testkit::lock();
    let code = code_of(
        "mov $1000,%ebx; xor %eax,%eax; 1: call 2f; dec %ebx; jnz 1b; jmp 3f; 2: inc %rax; ret; 3:",
    );
    let (cpu, emu, _) = run(&code, Config::default(), |_| {});
    assert_eq!(cpu.gpr[0], 1000);
    let st = emu.jit_stats().unwrap();
    assert!(st.dispatches < 20, "{st:?}");
}

#[test]
fn faults_report_the_faulting_rip() {
    let _g = testkit::lock();
    let code = code_of("mov $5,%eax; xor %ecx,%ecx; xor %edx,%edx; div %ecx; nop");
    let (cpu, _, exit) = run(&code, Config::default(), |_| {});
    assert_eq!(exit, Exit::Fault(Fault::DivideError));
    assert_eq!(cpu.rip, testkit::window().code + 9); // mov(5) + xor(2) + xor(2)
    let code = code_of("nop; int3");
    let (cpu, _, exit) = run(&code, Config::default(), |_| {});
    assert_eq!(exit, Exit::Fault(Fault::Breakpoint));
    assert_eq!(cpu.rip, testkit::window().code + 1);
}

#[test]
fn self_modifying_code_after_invalidate() {
    let _g = testkit::lock();
    let w = testkit::window();
    let code = code_of("mov $1,%eax");
    let (cpu, mut emu, _) = run(&code, Config::default(), |_| {});
    assert_eq!(cpu.gpr[0], 1);
    // patch the immediate and run again with the same emulator
    // SAFETY: window owned under the lock.
    unsafe { ((w.code + 1) as *mut u32).write_unaligned(7) };
    emu.invalidate(w.code, 5);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    // SAFETY: as above.
    unsafe { emu.run(&mut cpu) };
    assert_eq!(cpu.gpr[0], 7);
}

/// Invalidation through the block index (Jit::by_page): a block whose instruction crosses a
/// page boundary is dropped by a write to either page, and a block threaded through a jump
/// several pages ahead by a write anywhere in its span (debug builds also check the index
/// against a walk of every block on each invalidation).
#[test]
fn invalidation_finds_blocks_across_pages() {
    let _g = testkit::lock();
    let w = testkit::window();
    // `mov $1,%eax` straddling the first page boundary, then the exit
    let mut code = vec![0x90u8; 0xffd];
    code.extend_from_slice(&code_of("mov $1,%eax"));
    let (cpu, mut emu, _) = run(&code, Config::default(), |_| {});
    assert_eq!(cpu.gpr[0], 1);
    // SAFETY: window owned under the lock; the immediate's last bytes are in the second page.
    unsafe { ((w.code + 0xffe) as *mut u32).write_unaligned(7) };
    emu.invalidate(w.code + 0x1001, 1);
    let mut cpu = CpuState::new();
    cpu.rip = w.code + 0xffd;
    // SAFETY: as above.
    unsafe { emu.run(&mut cpu) };
    assert_eq!(cpu.gpr[0], 7);

    // `jmp` three pages ahead (threaded into one block), `mov $2,%eax`, exit
    let code = code_of("jmp 1f; .space 0x3000, 0x90; 1: mov $2,%eax");
    let tail = code.len();
    let (cpu, mut emu, _) = run(&code, Config::default(), |_| {});
    assert_eq!(cpu.gpr[0], 2);
    let st = emu.jit_stats().unwrap();
    // SAFETY: as above: patch the mov's immediate in the last page.
    unsafe { ((w.code + tail as u64 - 4) as *mut u32).write_unaligned(9) };
    // a write in the middle of the span (no instruction there) drops the block too
    emu.invalidate(w.code + 0x1800, 4);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    // SAFETY: as above.
    unsafe { emu.run(&mut cpu) };
    assert_eq!(cpu.gpr[0], 9, "{st:?}");
}

#[test]
fn misaligned_ordered_accesses_complete() {
    let _g = testkit::lock();
    // 8-byte accesses crossing a 16-byte boundary fault as LDAPUR/STLUR/LDAR/STLR: the
    // handler completes them.
    let code =
        code_of("mov 0xd(%rsi),%rax; mov %rax,0x1d(%rsi); mov 0x1d(%rsi),%rcx; addl $1,0x3e(%rsi)");
    for tso in [Tso::Rcpc, Tso::AcqRel, Tso::Fence] {
        let w = testkit::window();
        // SAFETY: data window owned under the lock.
        unsafe {
            for k in 0..0x80u64 {
                *((w.data + k) as *mut u8) = k as u8;
            }
        }
        let (cpu, _, exit) = run(
            &code,
            Config {
                tso,
                ..Config::default()
            },
            |c| c.gpr[6] = w.data,
        );
        assert!(matches!(exit, Exit::Boundary(_)), "{tso:?} {exit:?}");
        assert_eq!(cpu.gpr[0], 0x1413_1211_100f_0e0d, "{tso:?}");
        assert_eq!(cpu.gpr[1], cpu.gpr[0], "{tso:?}");
        assert_eq!(
            // SAFETY: as above: the data window, owned under the lock
            unsafe { ((w.data + 0x3e) as *const u32).read_unaligned() },
            0x4140_3f3e + 1,
            "{tso:?}"
        );
    }
}

#[test]
fn modes_agree_on_random_data() {
    // Interp and JIT agree without the oracle (runs everywhere, Rosetta or not).
    let _g = testkit::lock();
    let code = code_of(
        "mov $200,%ecx; 1: mov (%rsi),%rax; imul $31,%rax,%rax; add %rax,%rdx; xor %rdx,(%rdi); \
         ror $7,%rdx; movdqu (%rsi),%xmm0; paddd %xmm0,%xmm1; pxor %xmm1,%xmm2; add $8,%rsi; add $8,%rdi; \
         dec %ecx; jnz 1b",
    );
    let mut rng = Rng(42);
    let data: Vec<u8> = (0..8192).map(|_| rng.u64() as u8).collect();
    let snap = testkit::random_snap(&mut rng, 8192);
    let case = Case {
        name: "agree",
        code: &code,
        data: &data,
        snap,
        flag_mask: u64::MAX,
    };
    let a = testkit::run_emulated(&case, Mode::Interp, Config::default()).unwrap();
    let b = testkit::run_emulated(&case, Mode::Jit, Config::default()).unwrap();
    assert_eq!(testkit::diff(&a, &b, 0xcd5), "");
}

#[test]
fn misaligned_movdqa_raises_gp_in_the_jit() {
    let _g = testkit::lock();
    let w = testkit::window();
    let code = code_of("lea 1(%rsi),%rax; nop; movdqa (%rax),%xmm0");
    let (cpu, _, exit) = run(&code, Config::default(), |c| c.gpr[6] = w.data);
    assert_eq!(exit, Exit::Fault(Fault::GeneralProtection));
    assert_eq!(cpu.rip, w.code + 5); // lea (4) + nop (1)
}

/// The trap flag: set through POPF it traps after the instruction following the POPF; set in
/// the context (a debugger) it traps after the first instruction; the reported state is the
/// next instruction's with TF cleared. JIT and interpreter alike.
#[test]
fn trap_flag_single_steps() {
    use vmmate_x86::state::fl;
    let _g = testkit::lock();
    let w = testkit::window();
    // pushf; orl $0x100,(%rsp); popf; nop; mov $1,%eax; mov $2,%ecx
    let code = code_of("pushfq; orl $0x100,(%rsp); popfq; nop; mov $1,%eax; mov $2,%ecx");
    let popf_end = code.len() - 1 - 5 - 5; // after popf: nop(1), mov(5), mov(5)
    for mode in [Mode::Jit, Mode::Interp] {
        // SAFETY: the window is ours while the testkit lock is held.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let mut emu = Emulator::with_config(mode, Config::default());
        emu.add_exit(w.code + code.len() as u64);
        let mut cpu = CpuState::new();
        cpu.rip = w.code;
        cpu.gpr[4] = w.data + 0x8000;
        // SAFETY: code and stack live in the window.
        let exit = unsafe { emu.run(&mut cpu) };
        assert_eq!(exit, Exit::Fault(Fault::SingleStep), "{mode:?}");
        // the nop after the popf ran, the mov did not
        assert_eq!(cpu.rip, w.code + popf_end as u64 + 1, "{mode:?}");
        assert_eq!(cpu.gpr[0], 0, "{mode:?}");
        assert_eq!(cpu.flags.rflags & fl::TF, 0, "{mode:?}");
        // a debugger sets TF again: one instruction, then the trap
        cpu.flags.rflags |= fl::TF;
        // SAFETY: as above.
        let exit = unsafe { emu.run(&mut cpu) };
        assert_eq!(exit, Exit::Fault(Fault::SingleStep), "{mode:?}");
        assert_eq!(cpu.gpr[0], 1, "{mode:?}");
        assert_eq!(cpu.gpr[1] & 0xffff_ffff, 0, "{mode:?}");
        // and without TF the rest runs to the exit
        // SAFETY: as above.
        let exit = unsafe { emu.run(&mut cpu) };
        assert!(matches!(exit, Exit::Boundary(_)), "{mode:?} {exit:?}");
        assert_eq!(cpu.gpr[1], 2, "{mode:?}");
    }
}

/// Single-stepping indirect transfers into code that is already translated (predicted
/// returns, table entries): every instruction is one step, `ret` (step-out), `call reg` and
/// `jmp reg` included; nothing runs past a step.
#[test]
fn trap_flag_steps_indirect_transfers() {
    use vmmate_x86::state::fl;
    let _g = testkit::lock();
    let w = testkit::window();
    let code = code_of(
        "lea 1f(%rip),%rax; call *%rax; lea 2f(%rip),%rbx; jmp *%rbx; ud2; \
         2: mov $3,%edx; jmp 3f; 1: mov $1,%ecx; ret; 3:",
    );
    let find = |pat: &[u8]| code.windows(pat.len()).position(|x| x == pat).unwrap() as u64;
    let f = w.code + find(&[0xb9, 1, 0, 0, 0]);
    let g = w.code + find(&[0xba, 3, 0, 0, 0]);
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let end = w.code + code.len() as u64;
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    emu.add_exit(end);
    let fresh = || {
        let mut c = CpuState::new();
        c.rip = w.code;
        c.gpr[4] = w.data + 0x8000;
        c
    };
    // translated, linked, ring entries made
    let mut cpu = fresh();
    // SAFETY: code and stack live in the window.
    assert!(matches!(unsafe { emu.run(&mut cpu) }, Exit::Boundary(_)));
    assert_eq!((cpu.gpr[1], cpu.gpr[2]), (1, 3));
    // now one step at a time
    let mut cpu = fresh();
    let mut rips = Vec::new();
    loop {
        cpu.flags.rflags |= fl::TF;
        // SAFETY: as above.
        match unsafe { emu.run(&mut cpu) } {
            Exit::Fault(Fault::SingleStep) => rips.push(cpu.rip),
            Exit::Boundary(a) => {
                assert_eq!(a, end);
                break;
            }
            e => panic!("{e:?} after {rips:x?}"),
        }
        assert!(rips.len() < 20, "{rips:x?}");
    }
    // lea, call (to f), mov, ret (back after the call), lea, jmp (to g), mov, jmp (to the end)
    assert_eq!(rips.len(), 8, "{rips:x?}");
    assert_eq!(rips[1], f, "{rips:x?}");
    assert_eq!(rips[5], g, "{rips:x?}");
    assert_eq!(rips[7], end, "{rips:x?}");
    assert_eq!((cpu.gpr[1], cpu.gpr[2]), (1, 3));
}

/// Many single steps reuse one scratch block: the code cache does not grow with them.
#[test]
fn trap_flag_steps_do_not_use_up_the_cache() {
    use vmmate_x86::state::fl;
    let _g = testkit::lock();
    let w = testkit::window();
    let code = code_of("mov $50000,%ecx; 1: dec %ecx; jnz 1b");
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let end = w.code + code.len() as u64;
    let shared = vmmate_x86::jit::SharedJit::new(Config::default());
    let mut emu = Emulator::with_shared(shared.clone());
    emu.add_exit(end);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    let mut steps = 0u64;
    let mut before = None;
    loop {
        cpu.flags.rflags |= fl::TF;
        // SAFETY: code and stack live in the window.
        match unsafe { emu.run(&mut cpu) } {
            Exit::Fault(Fault::SingleStep) => steps += 1,
            Exit::Boundary(_) => break,
            e => panic!("{e:?}"),
        }
        if steps == 10 {
            before = Some(shared.lock().cache_use());
        }
    }
    assert_eq!(steps, 1 + 2 * 50000);
    let (u0, r0) = before.unwrap();
    let (u1, r1) = shared.lock().cache_use();
    assert_eq!(r1, r0, "caches replaced");
    assert!(u1 - u0 < 4096, "{} bytes more after {steps} steps", u1 - u0);
}

/// A code-cache replacement in the middle of single-stepping: the thread's scratch block is
/// made again in the new cache (once), and stepping goes on.
#[test]
fn trap_flag_scratch_follows_a_cache_replacement() {
    use vmmate_x86::state::fl;
    let _g = testkit::lock();
    let w = testkit::window();
    let code = code_of("mov $1000,%ecx; 1: dec %ecx; jnz 1b");
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let shared = vmmate_x86::jit::SharedJit::new(Config::default());
    let mut emu = Emulator::with_shared(shared.clone());
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    let mut step = |cpu: &mut CpuState| {
        cpu.flags.rflags |= fl::TF;
        // SAFETY: code and stack live in the window.
        unsafe { emu.run(cpu) }
    };
    for _ in 0..100 {
        assert_eq!(step(&mut cpu), Exit::Fault(Fault::SingleStep));
    }
    vmmate_x86::jit::replace_cache_now(&mut shared.lock());
    let (u0, r0) = shared.lock().cache_use();
    assert_eq!(step(&mut cpu), Exit::Fault(Fault::SingleStep));
    let (u1, r1) = shared.lock().cache_use();
    assert_eq!(r1, r0);
    assert_eq!(
        u1 - u0,
        4096,
        "the scratch block, made again in the new cache"
    );
    for _ in 0..1000 {
        assert_eq!(step(&mut cpu), Exit::Fault(Fault::SingleStep));
    }
    assert_eq!(shared.lock().cache_use(), (u1, r1));
}

static HOOK_CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static SAFE_CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// STEP_HOOK: a suspend request arrives right before the single-step block runs (once).
extern "C" fn request_once(cpu: *mut CpuState) {
    if HOOK_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
        // SAFETY: the stepping thread's own state.
        unsafe { (*cpu).set_pending_byte(0, 1) };
    }
}

/// SAFE_POINT: take the request (as the host's suspend would), stay in the emulator.
extern "C" fn safe_point(cpu: *mut CpuState) -> u64 {
    SAFE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: the stepping thread's own state.
    unsafe { (*cpu).set_pending_byte(0, 0) };
    0
}

/// A request pending when the single-step block is entered: the block leaves at its entry
/// (EXIT_SAFE) without running the instruction, the run loop takes the request, and the step
/// runs the instruction once.
#[test]
fn trap_flag_step_retried_after_a_safe_point() {
    use std::sync::atomic::Ordering::SeqCst;
    use vmmate_x86::state::fl;
    let _g = testkit::lock();
    let w = testkit::window();
    let code = code_of("inc %eax; nop");
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.flags.rflags |= fl::TF;
    HOOK_CALLS.store(0, SeqCst);
    SAFE_CALLS.store(0, SeqCst);
    vmmate_x86::jit::SAFE_POINT.store(safe_point as *const () as usize, SeqCst);
    vmmate_x86::jit::STEP_HOOK.store(request_once as *const () as usize, SeqCst);
    // SAFETY: code and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    vmmate_x86::jit::STEP_HOOK.store(0, SeqCst);
    vmmate_x86::jit::SAFE_POINT.store(0, SeqCst);
    assert_eq!(exit, Exit::Fault(Fault::SingleStep));
    assert_eq!(cpu.gpr[0], 1, "the instruction ran once");
    assert_eq!(cpu.rip, w.code + 2);
    assert_eq!(HOOK_CALLS.load(SeqCst), 2, "the step was entered twice");
    assert_eq!(SAFE_CALLS.load(SeqCst), 1);
}

/// POP m: the store is addressed with RSP after the pop, and a faulting store leaves RSP as it
/// was (the instruction restarts: ntdll:exception's `popq (%rax)` handler skips it and RETs;
/// with RSP moved, the RET popped the wrong slot and the test looped through faults). JIT and
/// interpreter alike.
#[test]
fn pop_to_memory_commits_rsp_after_the_store() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    // SAFETY: a fresh mapping of our own, never accessible.
    let bad = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    for mode in [Mode::Jit, Mode::Interp] {
        let run_in = |code: &[u8], setup: &dyn Fn(&mut CpuState)| {
            // SAFETY: the code window is ours under the test lock; CODE_LIMIT bytes are mapped and `code` is
            // shorter
            unsafe {
                std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
                std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
            }
            let mut emu = Emulator::with_config(mode, Config::default());
            emu.add_exit(w.code + code.len() as u64);
            let mut cpu = CpuState::new();
            cpu.rip = w.code;
            cpu.gpr[4] = w.data + 0x8000;
            setup(&mut cpu);
            // SAFETY: the code and data windows are mapped; a fault in guest code is caught (guest faults installed)
            let exit = unsafe { emu.run(&mut cpu) };
            (cpu, exit)
        };
        // a faulting store: RSP unchanged, RIP at the POP (guest faults are caught in
        // generated code and its helpers; the bare interpreter's are not)
        if mode == Mode::Jit {
            let code = code_of("nop; nop; popq (%rax); nop");
            let (cpu, exit) = run_in(&code, &|c| c.gpr[0] = bad);
            assert_eq!(exit, Exit::Fault(Fault::PageFault), "{mode:?}");
            assert_eq!(cpu.rip, w.code + 2, "{mode:?}");
            assert_eq!(
                cpu.gpr[4],
                w.data + 0x8000,
                "{mode:?}: RSP moved by a faulting POP"
            );
        }
        // RSP-based destination: addressed after the pop
        let code = code_of("pushq $0x11; pushq $0x22; popq 8(%rsp); popq %rbx");
        let (cpu, exit) = run_in(&code, &|_| {});
        assert!(matches!(exit, Exit::Boundary(_)), "{mode:?} {exit:?}");
        assert_eq!(cpu.gpr[3], 0x11, "{mode:?}");
        assert_eq!(cpu.gpr[4], w.data + 0x8000, "{mode:?}");
        // [rsp+8] after the first pop is the slot above the pushed 0x11
        // SAFETY: a u64 inside the data window, mapped for the process
        let above = unsafe { *((w.data + 0x8000) as *const u64) };
        assert_eq!(above, 0x22, "{mode:?}");
    }
}

/// Segment-register loads (MOV Sreg, POP Sreg): flat segments, but a selector Windows' GDT
/// does not hold faults where it is loaded (ntdll:exception test_prot_fault). JIT and
/// interpreter alike.
#[test]
fn segment_loads_check_the_selector() {
    let _g = testkit::lock();
    let w = testkit::window();
    for mode in [Mode::Jit, Mode::Interp] {
        let run_in = |code: &[u8]| {
            // SAFETY: the code window is ours under the test lock; CODE_LIMIT bytes are mapped and `code` is
            // shorter
            unsafe {
                std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
                std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
            }
            let mut emu = Emulator::with_config(mode, Config::default());
            emu.add_exit(w.code + code.len() as u64);
            let mut cpu = CpuState::new();
            cpu.rip = w.code;
            cpu.gpr[4] = w.data + 0x8000;
            // SAFETY: the code and data windows are mapped for the process
            let exit = unsafe { emu.run(&mut cpu) };
            (cpu, exit)
        };
        // valid selectors and push/pop %gs: no fault, RSP back where it was
        let code = code_of(
            "mov $0x2b,%eax; mov %eax,%ds; mov %eax,%ss; xor %eax,%eax; mov %eax,%es; mov $0x28,%eax; mov %eax,%ds; mov $0x53,%eax; mov %eax,%ss; pushw %gs; popw %gs; pushq %fs; popq %fs; nop",
        );
        let (cpu, exit) = run_in(&code);
        assert!(matches!(exit, Exit::Boundary(_)), "{mode:?} {exit:?}");
        assert_eq!(cpu.gpr[4], w.data + 0x8000, "{mode:?}");
        // an invalid selector: #GP where it is loaded
        let code = code_of("mov $0xbeef,%eax; mov %eax,%gs; nop");
        let (cpu, exit) = run_in(&code);
        assert_eq!(exit, Exit::Fault(Fault::SoftInt(0xff)), "{mode:?}");
        assert_eq!(cpu.rip, w.code + 5, "{mode:?}");
        // null, code or RPL 0 into SS: #GP
        for c in ["xor %eax,%eax", "mov $0x23,%eax", "mov $0x28,%eax"] {
            let code = code_of(&format!("{c}; mov %eax,%ss; nop"));
            let (_, exit) = run_in(&code);
            assert_eq!(exit, Exit::Fault(Fault::SoftInt(0xff)), "{mode:?} {c}");
        }
    }
}

/// An indirect jump or call to 0 (a guest null function pointer) is a guest access violation
/// at 0, in a fresh table and after a block in the null target's slot (0) was dropped: the
/// table's key-only removal left `(0, the dropped block's code)` and the inline lookup ran
/// that block (emu-9b).
#[test]
fn indirect_jump_to_null_faults() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    // the window's code starts 1 MiB aligned: its first block is in table slot 0, like 0
    for body in ["xor %eax,%eax; jmp *%rax", "xor %eax,%eax; call *%rax"] {
        // `mov $7,%ebx` at the start (slot 0), the null transfer at +0x100
        let mut code = code_of("mov $7,%ebx; jmp 1f; .space 0xf9, 0x90; 1:");
        let at = code.len() as u64;
        code.extend_from_slice(&code_of(body));
        // SAFETY: the window is ours while the testkit lock is held.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let mut emu = Emulator::with_config(Mode::Jit, Config::default());
        emu.add_exit(w.code + code.len() as u64);
        let null_from = |emu: &mut Emulator| {
            let mut cpu = CpuState::new();
            cpu.rip = w.code + at;
            cpu.gpr[4] = w.data + 0x8000;
            // SAFETY: code and stack live in the window; guest faults are caught.
            let exit = unsafe { emu.run(&mut cpu) };
            (cpu, exit)
        };
        // a fresh table
        let (cpu, exit) = null_from(&mut emu);
        assert!(matches!(exit, Exit::Fault(_)), "{body}: {exit:?}");
        assert_eq!(cpu.rip, 0, "{body}: {exit:?}");
        assert_eq!(cpu.gpr[3], 0, "{body}");
        // the block at the window's start runs (entered in slot 0), then is dropped
        let mut cpu = CpuState::new();
        cpu.rip = w.code;
        cpu.gpr[4] = w.data + 0x8000;
        // SAFETY: as above.
        let first = unsafe { emu.run(&mut cpu) };
        assert_eq!(cpu.gpr[3], 7, "{body}: {first:?}");
        emu.invalidate(w.code, 5);
        let (cpu, exit) = null_from(&mut emu);
        assert!(matches!(exit, Exit::Fault(_)), "{body}: {exit:?}");
        assert_eq!(cpu.rip, 0, "{body}: {exit:?}");
        assert_eq!(cpu.gpr[3], 0, "{body}: the dropped block ran");
    }
}

/// A return to address 0 with an empty return ring (a fresh thread's, or one cleared after
/// translations were dropped): an empty entry's key is 0, so the return matches it, and its host
/// (formerly 0) sent generated code to host address 0. Empty entries now hold the indirect stub:
/// the guest gets its access violation at 0.
#[test]
fn return_to_null_with_an_empty_ring_faults() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    for body in [
        "push $0; ret",
        "mov $5,%ecx; 1: dec %ecx; jnz 1b; push $0; ret $8",
    ] {
        let code = code_of(body);
        // SAFETY: the window is ours while the testkit lock is held.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let mut emu = Emulator::with_config(Mode::Jit, Config::default());
        emu.add_exit(w.code + code.len() as u64);
        for round in 0..2 {
            let mut cpu = CpuState::new();
            cpu.rip = w.code;
            cpu.gpr[4] = w.data + 0x8000;
            // SAFETY: code and stack live in the window; guest faults are caught.
            let exit = unsafe { emu.run(&mut cpu) };
            assert!(matches!(exit, Exit::Fault(_)), "{body} ({round}): {exit:?}");
            assert_eq!(cpu.rip, 0, "{body} ({round}): {exit:?}");
            // the ring is cleared when translations go: the next round starts empty again
            emu.invalidate(w.code, code.len() as u64);
        }
    }
}

/// An indirect jump to ARM64EC code with no entry thunk that is not a return (`[RSP-8]` is not
/// the target) leaves the emulator as a boundary (the host enters native code). The indirect
/// stub puts `(target, ec_call)` in the table, ec_call exits to the dispatcher, and the
/// dispatcher's lock-free re-entry used to enter ec_call again from that entry: an endless
/// loop (such as spinning at an ARM64X image's exit thunk).
#[test]
fn ec_target_without_thunk_is_a_boundary() {
    let _g = testkit::lock();
    let w = testkit::window();
    let page = w.data + 0x10000;
    let target = page + 0x10;
    // the word before the target: no entry-thunk tag (bit 0 clear)
    // SAFETY: the window's data region is ours under the testkit lock.
    unsafe { std::ptr::write_bytes(page as *mut u8, 0, 0x20) };
    // the JIT's EC byte map (bit (a >> 12) of byte a >> 15) over the window, reserved lazily
    let len = ((w.data + 0x40_0000) >> 15) as usize + 1;
    // SAFETY: a fresh anonymous mapping, unmapped below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    // SAFETY: inside the mapping.
    unsafe { *(map as *mut u8).add((target >> 15) as usize) |= 1 << ((target >> 12) & 7) };
    let code = code_of(&format!("movabs ${target:#x},%rax; jmp *%rax"));
    let cfg = Config {
        inline_ec: true,
        ..Config::default()
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let map_addr = map as u64;
    std::thread::spawn(move || {
        let w = testkit::window();
        // SAFETY: the window is ours while the test holds the testkit lock.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        emu.add_exit(w.code + code.len() as u64);
        emu.set_ec_bitmap(map_addr);
        emu.set_native_check(move |a| a >> 12 == target >> 12);
        let mut cpu = CpuState::new();
        cpu.rip = w.code;
        cpu.gpr[4] = w.data + 0x8000;
        // two runs: the second finds the stub's (target, ec_call) entry from the first
        for _ in 0..2 {
            cpu.rip = w.code;
            // SAFETY: code and stack live in the window.
            let exit = unsafe { emu.run(&mut cpu) };
            let _ = tx.send(format!("{exit:?}"));
        }
    });
    for k in 0..2 {
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("run {k}: the emulator did not leave for the EC target"));
        assert_eq!(got, format!("{:?}", Exit::Boundary(target)), "run {k}");
    }
    // SAFETY: the mapping made above (the emulator thread is done with it).
    unsafe { libc::munmap(map, len) };
}
