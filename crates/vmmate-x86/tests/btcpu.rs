//! The emulator-DLL integration path: guest x86-64 code calling native (EC) functions through
//! a native-code predicate, the way xtajit64 hands control to entry thunks.

use vmmate_x86::btcpu::{Cpu64, Stop};
use vmmate_x86::jit::Config;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Fault, Mode};

const NATIVE_BASE: u64 = 0x7ffe_0000_0000;
const RETURN_TO: u64 = 0x7ffd_0000_0000;

#[test]
fn guest_calls_native_functions() {
    let _g = testkit::lock();
    // sum += native_add(i, sum ^ 3) for i in 0..1000, calling through RAX and through a
    // memory-indirect pointer table, like an IAT.
    let obj = testkit::assemble(
        "_f:\n push %rbx\n push %rsi\n sub $40,%rsp\n xor %ebx,%ebx\n xor %esi,%esi\n\
         1:\n mov %rbx,%rcx\n mov %rsi,%rdx\n xor $3,%rdx\n movabs $0x7ffe00000000,%rax\n call *%rax\n\
         mov %rax,%rsi\n mov %rbx,%rcx\n call *(%rdi)\n add %rax,%rsi\n inc %ebx\n cmp $1000,%ebx\n jne 1b\n\
         mov %rsi,%rax\n add $40,%rsp\n pop %rsi\n pop %rbx\n ret\n_end:\n",
    )
    .expect("assemble");
    let code = obj.func("f");
    let w = testkit::window();
    // SAFETY: window owned under the lock.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        *(w.data as *mut u64) = NATIVE_BASE + 0x10; // "IAT" entry: second native function
    }
    let mut want = 0u64;
    for i in 0..1000u64 {
        let a = i.wrapping_add(want ^ 3);
        want = a.wrapping_add(i * i);
    }
    for mode in [Mode::Interp, Mode::Jit] {
        let mut cpu = Cpu64 {
            emu: Emulator::with_config(mode, Config::default()),
            state: CpuState::new(),
        };
        cpu.emu
            .set_native_check(|a| (NATIVE_BASE..NATIVE_BASE + 0x1000).contains(&a));
        let stack = vec![0u8; 1 << 16];
        let sp = (stack.as_ptr() as u64 + stack.len() as u64 - 64) & !15;
        // SAFETY: our stack buffer.
        unsafe { *(sp as *mut u64) = RETURN_TO };
        cpu.state.gpr[4] = sp;
        cpu.state.gpr[7] = w.data;
        cpu.state.rip = w.code;
        let mut calls = 0;
        // SAFETY: code in the window, stack above; the natives below implement both entries.
        let stop = unsafe {
            cpu.simulate(RETURN_TO, |addr, st| {
                calls += 1;
                st.gpr[0] = match addr - NATIVE_BASE {
                    0 => st.gpr[1].wrapping_add(st.gpr[2]),
                    0x10 => st.gpr[1].wrapping_mul(st.gpr[1]),
                    _ => panic!("unknown native {addr:#x}"),
                };
            })
        };
        assert_eq!(stop, Stop::Returned(RETURN_TO), "{mode:?}");
        assert_eq!(cpu.state.gpr[0], want, "{mode:?}");
        assert_eq!(calls, 2000, "{mode:?}");
        assert_eq!(cpu.state.gpr[4], sp + 8, "{mode:?}: stack balanced");
    }
}

#[test]
fn guest_fault_reaches_the_dll() {
    let _g = testkit::lock();
    let w = testkit::window();
    // SAFETY: window owned under the lock.
    unsafe { std::ptr::copy_nonoverlapping([0x0f, 0x0b].as_ptr(), w.code as *mut u8, 2) }; // ud2
    let mut cpu = Cpu64::thread_init(Mode::Jit);
    cpu.state.rip = w.code;
    // SAFETY: code mapped.
    let stop = unsafe { cpu.simulate(RETURN_TO, |_, _| {}) };
    assert_eq!(stop, Stop::Fault(Fault::InvalidOpcode));
    assert_eq!(cpu.state.rip, w.code);
}

/// The i386 CONTEXT the WoW64 system-call path fills per call (in place): every x87 /
/// SSE field lands where Windows puts it, the FNSAVE area mirrors the FXSAVE registers, and a
/// store / load / store round trip is byte-identical (also for an 80-bit value a double cannot
/// hold, kept exact).
#[test]
fn i386_context_round_trip() {
    use vmmate_x86::btcpu::{I386_CONTEXT_SIZE, context_from_i386, context_to_i386, ctx32};
    let mut c = CpuState::new();
    c.bits32 = 1;
    c.mxcsr = 0x1fa1;
    c.x87_cw_sw = 0x027f | (0x3800u32 | 0x41) << 16; // TOP = 7, C0 and IE set
    c.x87.top = 7;
    c.x87.tags = 0b1000_0011;
    c.x87.st = [1.5, -0.0, f64::INFINITY, 3.0, 0.0, 0.0, 0.0, -2.25e-310];
    for r in 0..8 {
        c.xmm[r] = [0x1111_0000_0000_0000 * r as u64 + 1, !(r as u64)];
    }
    c.xmm[9] = [0xdead, 0xbeef]; // not part of the 32-bit image
    let mut a = [0u8; I386_CONTEXT_SIZE];
    context_to_i386(&c, &mut a);
    // an 80-bit value with 64 significant bits in ST(1) (physical register 0), kept exact
    let exact = [0xffu8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x3f];
    let st1 = ctx32::EXTENDED + 32 + 16;
    a[st1..st1 + 10].copy_from_slice(&exact);
    a[..4].copy_from_slice(&ctx32::ALL.to_le_bytes());
    let mut d = CpuState::new();
    d.bits32 = 1;
    context_from_i386(&mut d, &a);
    let mut b = [0u8; I386_CONTEXT_SIZE];
    context_to_i386(&d, &mut b);
    let mut b2 = [0u8; I386_CONTEXT_SIZE];
    context_from_i386(&mut d, &b);
    context_to_i386(&d, &mut b2);
    assert_eq!(b[..], b2[..], "store / load / store differs");
    let x = ctx32::EXTENDED;
    let h = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    assert_eq!(h(x), 0x027f);
    assert_eq!(h(x + 2), 0x3841);
    assert_eq!(b[x + 4], 0b1000_0011);
    assert_eq!(
        u32::from_le_bytes(b[x + 24..x + 28].try_into().unwrap()),
        0x1fa1
    );
    assert_eq!(
        u32::from_le_bytes(b[x + 28..x + 32].try_into().unwrap()),
        0xffff
    );
    assert_eq!(b[st1..st1 + 10], exact, "exact 80-bit value lost");
    for r in 0..8 {
        let o = x + 160 + 16 * r;
        assert_eq!(
            u64::from_le_bytes(b[o..o + 8].try_into().unwrap()),
            c.xmm[r][0]
        );
        assert_eq!(
            u64::from_le_bytes(b[o + 8..o + 16].try_into().unwrap()),
            c.xmm[r][1]
        );
    }
    assert!(
        b[x + 160 + 128..x + 512].iter().all(|&v| v == 0),
        "XMM8-15 area not zero"
    );
    let f = ctx32::FLOAT_SAVE;
    assert_eq!(h(f), 0x027f);
    assert_eq!(h(f + 4), 0x3841);
    for i in 0..8 {
        assert_eq!(
            b[f + 28 + 10 * i..f + 38 + 10 * i],
            b[x + 32 + 16 * i..x + 42 + 16 * i]
        );
    }
}
/// `mov eax, v; nop; nop` (7 bytes) at `at`.
fn mov_eax(at: u64, v: u32) {
    let b = v.to_le_bytes();
    for (i, &c) in [0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90]
        .iter()
        .enumerate()
    {
        // SAFETY: inside the caller's own writable mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

/// `FlushInstructionCache(process, NULL, 0)` names the whole process on Windows
/// (CoreCLR calls it when a collectible assembly unloads), and the PE side hands (0, 0) on. A
/// null base with size 0 drops every translation; a non-null base with size 0 drops none. Write
/// tracking is off in this test binary, so only the flush can drop the old translations.
#[test]
fn a_null_flush_drops_every_translation() {
    let _g = testkit::lock();
    const LEN: usize = 0x20000;
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            LEN,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    // two functions far apart (different host pages at 4 KiB and at 16 KiB)
    let fns = [m as u64 + 0x100, m as u64 + 0x18100];
    let mut cpu = Cpu64 {
        emu: Emulator::with_config(Mode::Jit, Config::default()),
        state: CpuState::new(),
    };
    for (k, &f) in fns.iter().enumerate() {
        mov_eax(f, 1 + k as u32);
        cpu.emu.add_exit(f + 7);
    }
    let run = |cpu: &mut Cpu64| -> [u64; 2] {
        fns.map(|f| {
            cpu.state.rip = f;
            // SAFETY: the code lies in our mapping and touches no memory.
            let e = unsafe { cpu.emu.run(&mut cpu.state) };
            assert_eq!(e, vmmate_x86::Exit::Boundary(f + 7));
            cpu.state.gpr[0] & 0xffff_ffff
        })
    };
    assert_eq!(run(&mut cpu), [1, 2]);
    for (k, &f) in fns.iter().enumerate() {
        mov_eax(f, 11 + k as u32);
    }
    assert_eq!(
        run(&mut cpu),
        [1, 2],
        "the rewrite was seen without a flush: the case does not test the flush"
    );
    cpu.flush_instruction_cache(fns[0], 0);
    assert_eq!(run(&mut cpu), [1, 2], "an empty range at a real address");
    use std::sync::atomic::Ordering::Relaxed;
    use vmmate_x86::jit::{
        FLUSH_ALL, NULL_FLUSH_BLOCKS, NULL_FLUSH_MAX, NULL_FLUSHES, NULL_NOTIFIES,
    };
    // a notification whose range came out as (NULL, 0) (an unmap of a free address,
    // ReadFile(h, NULL, 0)) names no byte: nothing is dropped
    let notifies = NULL_NOTIFIES.load(Relaxed);
    cpu.flush_instruction_cache(0, 0);
    assert_eq!(
        run(&mut cpu),
        [1, 2],
        "a notification of (NULL, 0) dropped translations"
    );
    assert!(NULL_NOTIFIES.load(Relaxed) > notifies);
    // FlushInstructionCache(process, NULL, 0), as the PE sides send it
    let (nulls, blocks) = (NULL_FLUSHES.load(Relaxed), NULL_FLUSH_BLOCKS.load(Relaxed));
    cpu.flush_instruction_cache(0, FLUSH_ALL);
    assert_eq!(
        run(&mut cpu),
        [11, 12],
        "FlushInstructionCache(NULL, 0) left old translations running"
    );
    // the stats line's numbers: the flush, and the two blocks it dropped
    assert!(
        NULL_FLUSHES.load(Relaxed) > nulls
            && NULL_FLUSH_BLOCKS.load(Relaxed) >= blocks + 2
            && NULL_FLUSH_MAX.load(Relaxed) >= 2,
        "null flushes {} (blocks dropped {}, largest {}), before {nulls} ({blocks})",
        NULL_FLUSHES.load(Relaxed),
        NULL_FLUSH_BLOCKS.load(Relaxed),
        NULL_FLUSH_MAX.load(Relaxed)
    );
    drop(cpu);
    // SAFETY: our own mapping, its translator gone.
    unsafe { libc::munmap(m, LEN) };
}
