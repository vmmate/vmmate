//! Function units (TIER3 WP-D, `Config::unit_cap`, docs/designs/x86-unit.md): unit kernels (a
//! diamond, nested loops, a loop whose head lies below the entry, a switch through an internal
//! jump table, early returns, a tail call out) end where the interpreter ends with units at caps
//! 64, 512 and 2048, alone and with the engine's levers; the state where a guest instruction
//! inside a unit faults (at a join, in an inner loop) is the interpreter's; flags live across a
//! join reach it; a write into a unit's second page is seen; with the switch at 0 every
//! translation is the default's word for word; a request taken at an inner loop head's safe
//! point; a unit too large for its branches falls back to blocks (body, finished code, a lost
//! fixup); YMM upper halves across joins (and an avxq arm); an instruction straddling a page,
//! rewritten; direct and indirect calls into ARM64EC code. The x64 and ARM64EC tests run
//! on every host; the i386 ones and `unit_bench` (for 32-bit kernels) run where the window
//! below 4 GiB can be mapped, on macOS in the signed runner.

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, Config, fault};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Snap};
use vmmate_x86::{Emulator, Exit, Fault, Mode};

fn unit(cap: u32) -> Config {
    Config {
        unit_cap: cap,
        ..Config::default()
    }
}

fn off() -> Config {
    Config {
        unit_cap: 0,
        ..Config::default()
    }
}

fn assemble(src: &str) -> testkit::Object {
    testkit::assemble(&format!(
        ".globl _p\n_p:\n{}\n.globl _e\n_e:\n",
        src.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{src}: {e}"))
}

/// A mapping of our own that is never accessible.
fn bad_page() -> u64 {
    static P: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        // SAFETY: a fresh anonymous mapping, never accessible.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x4000,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        p as u64
    })
}

/// Run `src` (x64) in `mode` from the label `start` (or its first byte), RCX = `iters`, RBX = the
/// data, RSP = a stack in the data window, R10 = an inaccessible page, to its end or to the label
/// `stop`: how it left, the state, RIP and the data.
fn run(
    src: &str,
    iters: u64,
    mode: Mode,
    cfg: Config,
    start: Option<&str>,
    stop: Option<&str>,
) -> (Exit, Snap, u64, Vec<u8>) {
    let obj = assemble(src);
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    let w = testkit::window();
    let data = vec![0u8; 0x1000];
    // SAFETY: the window is ours while we hold testkit::lock (the callers do).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[10] = bad_page();
    let at = |l: &str| w.code + (obj.sym(l) - obj.sym("p")) as u64;
    let mut c = s.to_cpu(start.map_or(w.code, at));
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    if let Some(l) = stop {
        emu.add_exit(at(l));
    }
    // SAFETY: the code touches the window's data region and the inaccessible page only.
    let exit = unsafe { emu.run(&mut c) };
    // SAFETY: as above.
    let d = unsafe { std::slice::from_raw_parts(w.data as *const u8, data.len()) }.to_vec();
    (exit, Snap::from_cpu(&c), c.rip, d)
}

/// The arms every kernel runs in: units at three caps, alone and with the engine's levers.
fn arms() -> Vec<(&'static str, Config)> {
    vec![
        ("off", off()),
        ("unit 64", unit(64)),
        ("unit 512", unit(jit::UNIT_CAP_DEFAULT)),
        ("unit 2048", unit(jit::UNIT_CAP_MAX)),
        (
            "every,ic,fault_flags,unit",
            Config::default()
                .with_levers("every,ic,fault_flags,unit")
                .unwrap(),
        ),
        (
            "every,ic,fault_flags,region,unit",
            Config::default()
                .with_levers("every,ic,fault_flags,region,unit")
                .unwrap(),
        ),
        (
            "avxq,unit",
            Config::default().with_levers("avxq,unit").unwrap(),
        ),
    ]
}

/// `src` ends where the interpreter ends (or, with `fault`, faults where the interpreter stops
/// at that label) in every arm, and the arms with units translate at least one.
fn same_as_interp(what: &str, src: &str, iters: u64, start: Option<&str>, fault: Option<&str>) {
    let want = run(src, iters, Mode::Interp, off(), start, fault);
    assert!(matches!(want.0, Exit::Boundary(_)), "{what}: {:?}", want.0);
    for (name, cfg) in arms() {
        let u0 = jit::UNITS_FORMED.load(Ordering::Relaxed);
        let got = run(src, iters, Mode::Jit, cfg, start, None);
        let exit = if fault.is_some() {
            Exit::Fault(Fault::PageFault)
        } else {
            want.0
        };
        assert_eq!(got.0, exit, "{what} [{name}]: exit");
        let d = testkit::diff(&(want.1, want.3.clone()), &(got.1, got.3.clone()), 0);
        assert!(d.is_empty(), "{what} [{name}]: {d}");
        assert_eq!(got.2, want.2, "{what} [{name}]: rip");
        if cfg.unit_cap != 0 {
            assert!(
                jit::UNITS_FORMED.load(Ordering::Relaxed) > u0,
                "{what} [{name}]: no unit formed"
            );
        }
    }
}

#[test]
fn a_diamond_in_a_loop() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; 1: test $1,%cl; jz 3f; add $3,%rdx; jmp 2f; 3: sub $1,%rdx; \
               2: dec %rcx; jnz 1b; xor %eax,%eax";
    same_as_interp("diamond", src, 41, None, None);
}

#[test]
fn nested_loops() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; 1: mov $5,%r8d; 2: lea (%rdx,%r8,2),%rdx; test $3,%r8b; jnz 3f; \
               xor $0x55,%rdx; 3: dec %r8d; jnz 2b; ror $3,%rdx; dec %rcx; jnz 1b; xor %eax,%eax";
    same_as_interp("nested loops", src, 17, None, None);
}

/// Entered above its loop: the loop's head lies below the unit's entry (REGION cannot form it).
#[test]
fn a_loop_whose_head_lies_below_the_entry() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "jmp 9f; 1: add %rcx,%rdx; imul $3,%rdx,%rdx; dec %rcx; jnz 1b; jmp 9f; \
               .globl _s; _s: xor %edx,%edx; cmp $0,%rcx; jne 1b; 9: xor %eax,%eax";
    same_as_interp("head below the entry", src, 33, Some("s"), None);
}

/// A switch through a jump table inside the function: the indirect jump leaves, its targets
/// come back as their own translations.
#[test]
fn a_switch_with_an_internal_jump_table() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // (a position-independent table: offsets from the table)
    let src = "xor %edx,%edx; 1: mov %ecx,%eax; and $3,%eax; lea Ltab(%rip),%r9; \
               movslq (%r9,%rax,4),%rax; add %r9,%rax; jmp *%rax; \
               L0: add $1,%rdx; jmp 2f; L1: add $10,%rdx; jmp 2f; L2: sub $3,%rdx; jmp 2f; \
               L3: xor $7,%rdx; 2: dec %rcx; jnz 1b; jmp 9f; \
               .p2align 2; Ltab: .long L0-Ltab, L1-Ltab, L2-Ltab, L3-Ltab; 9: xor %eax,%eax";
    same_as_interp("switch", src, 23, None, None);
}

#[test]
fn early_returns() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; 1: call Lf; add %rax,%rdx; dec %rcx; jnz 1b; jmp 9f; \
               Lf: mov %ecx,%eax; test $1,%al; jz 2f; ret; 2: cmp $8,%eax; jb 3f; add $5,%eax; ret; \
               3: shl $2,%eax; ret; 9: xor %eax,%eax";
    same_as_interp("early returns", src, 19, None, None);
}

/// A JMP to code past the window (a tail call out) and back.
#[test]
fn a_tail_call_out() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; 1: test $1,%cl; jnz Lfar; add $2,%rdx; 2: dec %rcx; jnz 1b; jmp 9f; \
               .skip 6000; Lfar: add $7,%rdx; jmp 2b; 9: xor %eax,%eax";
    same_as_interp("tail call out", src, 21, None, None);
}

/// Calls whose return lands on a join or on the next block (the call ends its block): the
/// unit goes on at the call's continuation inside it, with the callee's state.
#[test]
fn calls_returning_into_a_join() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; jmp 1f; 9: add $1,%rdx; ret; 8: imul $3,%rdx,%rdx; ret; \
               1: test $1,%cl; jz 3f; call 9b; jmp 2f; 3: call 8b; 2: test $2,%cl; jz 4f; call 9b; \
               4: dec %rcx; jnz 1b; xor %eax,%eax";
    same_as_interp("calls returning into a join", src, 23, None, None);
}

/// A `call $+5` whose continuation is a join (the other path jumps there): its pushed address is
/// dropped there and the unit goes on, with no link slot to its own continuation.
#[test]
fn a_call_to_the_next_instruction_at_a_join() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; 1: test $1,%cl; jz 3f; sub $8,%rsp; jmp 2f; 3: call 2f; \
               2: add $8,%rsp; lea 1(%rdx,%rdx,2),%rdx; dec %rcx; jnz 1b; xor %eax,%eax";
    same_as_interp("call $+5 at a join", src, 23, None, None);
}

/// A CF that lives across a join (CMP before the diamond, ADC after it) and PF/AF read after a
/// loop head (LAHF), SETcc after a join.
#[test]
fn flags_live_across_joins() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; 1: mov %ecx,%eax; cmp $7,%eax; jb 3f; lea 1(%rdx),%rdx; jmp 2f; \
               3: lea 2(%rdx),%rdx; 2: adc $0,%rdx; setbe %r9b; movzbl %r9b,%r9d; add %r9,%rdx; \
               lahf; movzbl %ah,%eax; add %rax,%rdx; dec %rcx; jnz 1b; xor %eax,%eax";
    same_as_interp("flags across joins", src, 15, None, None);
}

/// A load from the inaccessible page at a join and in an inner loop: the state at the fault is
/// the interpreter's, flags included (live past the load through ADC).
#[test]
fn a_fault_inside_a_unit_sees_the_interpreters_state() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let join = "xor %edx,%edx; 1: cmp $5,%rcx; jb 3f; add $1,%rdx; jmp 2f; 3: add $2,%rdx; \
                2: cmp $3,%rcx; jne 4f; .globl _f; _f: mov (%r10),%r8; 4: adc $1,%rdx; dec %rcx; \
                jnz 1b; xor %eax,%eax";
    same_as_interp("fault at a join", join, 9, None, Some("f"));
    let inner = "xor %edx,%edx; 1: mov $3,%r8d; 2: add %r8,%rdx; cmp $2,%rcx; jne 4f; \
                 cmp $1,%r8d; jne 4f; .globl _f; _f: mov 8(%r10),%r9; 4: adc $0,%rdx; dec %r8d; \
                 jnz 2b; dec %rcx; jnz 1b; xor %eax,%eax";
    same_as_interp("fault in an inner loop", inner, 6, None, Some("f"));
}

/// Under Config::fault_flags the flags in the context of a fault at a join's first instruction
/// are the interpreter's (dead past the load except through the fault context).
#[test]
fn fault_context_flags_at_a_join() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; 1: cmp $5,%rcx; jbe 3f; add $1,%rdx; jmp 2f; 3: sub $1,%rdx; \
               2: cmp $2,%rcx; .globl _f; jne 4f; _f: mov (%r10),%r8; 4: xor %eax,%eax; \
               dec %rcx; jnz 1b; xor %eax,%eax";
    let want = run(src, 9, Mode::Interp, off(), None, Some("f"));
    for l in ["fault_flags,unit", "every,ic,fault_flags,unit"] {
        let cfg = Config::default().with_levers(l).unwrap();
        let got = run(src, 9, Mode::Jit, cfg, None, None);
        assert_eq!(got.0, Exit::Fault(Fault::PageFault), "[{l}]: exit");
        let d = testkit::diff(
            &(want.1, want.3.clone()),
            &(got.1, got.3.clone()),
            fl::ARITH,
        );
        assert!(d.is_empty(), "[{l}]: {d}");
        assert_eq!(got.2, want.2, "[{l}]: rip");
    }
}

/// The unit's loop head sits 32 bytes before a page boundary, so its second block is on the
/// next page; in round 20 the loop rewrites that block's ADD immediate (1 -> 9): the unit is
/// dropped and the new code runs from then on.
#[test]
fn a_write_into_the_units_second_page_is_seen() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; jmp 1f; .p2align 12; .skip 0xfe0; \
               1: test $1,%cl; jnz 3f; add $2,%rdx; cmp $20,%ecx; jne 2f; \
               movb $9,Limm(%rip); jmp 2f; \
               .skip 0x40; 3: .byte 0x48,0x83,0xc2; Limm: .byte 0x01; \
               2: dec %ecx; jnz 1b; xor %eax,%eax";
    let want = run(src, 40, Mode::Interp, off(), None, None);
    assert_eq!(want.1.gpr[2], 20 * 2 + 10 + 10 * 9);
    same_as_interp("second page", src, 40, None, None);
}

/// YMM upper halves live across a unit's edges (a Path, a JMP to a join, the loop's back edge),
/// stored every round: AVXQ_DEFER's unstored halves reach the join state (`Canon` flushes them).
#[test]
fn ymm_halves_across_joins() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "movl $0x3f800000,(%rbx); vbroadcastss (%rbx),%ymm1; vxorps %ymm0,%ymm0,%ymm0; \
               1: test $1,%cl; jz 2f; vaddps %ymm1,%ymm0,%ymm0; jmp 3f; \
               2: vmulps %ymm1,%ymm0,%ymm2; vaddps %ymm2,%ymm0,%ymm0; vsubps %ymm1,%ymm2,%ymm3; \
               3: vmovups %ymm0,32(%rbx); dec %ecx; jnz 1b; vmovups %ymm3,64(%rbx); vzeroupper; \
               xor %eax,%eax";
    same_as_interp("ymm across joins", src, 23, None, None);
}

/// An instruction of a unit that straddles a 16 KiB page (its immediate on the next page), the
/// immediate rewritten by the unit itself: the write is seen, as in the interpreter.
#[test]
fn an_instruction_straddling_a_page_is_rewritten() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; jmp 1f; .p2align 14; .skip 0x3fe0; \
               1: test $1,%cl; jnz 3f; add $2,%rdx; cmp $20,%ecx; jne 2f; \
               movb $9,Limm(%rip); jmp 2f; \
               .skip 6; 3: .byte 0x48,0x83,0xc2; Limm: .byte 0x01; \
               2: dec %ecx; jnz 1b; xor %eax,%eax";
    let obj = assemble(src);
    let text = &obj.text[obj.sym("p")..obj.sym("e")];
    let at = text.windows(4).position(|w| w == [0x48, 0x83, 0xc2, 0x01]);
    assert_eq!(
        at.map(|a| a % 0x4000),
        Some(0x3ffd),
        "the ADD's immediate is the next page's first byte"
    );
    let want = run(src, 40, Mode::Interp, off(), None, None);
    assert_eq!(want.1.gpr[2], 20 * 2 + 10 + 10 * 9);
    same_as_interp("straddling", src, 40, None, None);
}

/// With the switch on, every translation that forms no unit is the switch-off translation
/// word for word (a linear sweep through a corpus of block starts), and the corpus forms units
/// elsewhere. Skipped under VMMATE_X86_LEVERS_FORCE, which forces its levers on the switch-off
/// Jit too.
#[test]
fn translations_without_a_unit_are_unchanged() {
    if std::env::var_os("VMMATE_X86_LEVERS_FORCE").is_some() {
        return;
    }
    let _g = testkit::lock();
    let src = "1: mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jne 3f; add $5,%edx; jmp 2f; \
               3: sub $1,%edx; 2: dec %ecx; jnz 1b; \
               4: add %eax,%edi; adc $0,%edx; dec %ecx; jnz 4b; \
               cmp $3,%eax; je 5f; jl 6f; inc %edx; 5: dec %edx; 6: \
               mov (%rbx),%rax; test %rax,%rax; jz 7f; call *%rax; 7: \
               fldz; fld1; faddp; fstpl (%rbx); cmp $1,%eax; jne 8f; fld1; fstpl 8(%rbx); 8: \
               movups (%rbx),%xmm0; addps %xmm1,%xmm0; mulps %xmm2,%xmm0; addps %xmm0,%xmm3; \
               ret";
    let obj = assemble(src);
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    // SAFETY: a fresh anonymous mapping, leaked (the JIT's memos keep its addresses).
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x10000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    // SAFETY: inside the mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
    let mut a = jit::Jit::new(off());
    let mut on = jit::Jit::new(unit(jit::UNIT_CAP_DEFAULT));
    let (mut same, mut units) = (0, 0);
    let mask = |v: Vec<u32>| -> Vec<u32> {
        v.into_iter()
            .map(|w| match w & 0x7f80_0000 {
                0x5280_0000 | 0x7280_0000 => w & !(0xffff << 5),
                _ => w,
            })
            .collect()
    };
    for at in m..m + code.len() as u64 {
        let u0 = jit::UNITS_FORMED.load(Ordering::Relaxed);
        let (Some((x, _)), Some((y, _))) = (
            jit::test_translate_code(&mut a, at),
            jit::test_translate_code(&mut on, at),
        ) else {
            continue;
        };
        if jit::UNITS_FORMED.load(Ordering::Relaxed) > u0 {
            units += 1;
        } else {
            assert_eq!(
                mask(x),
                mask(y),
                "{:#x}: a translation without a unit differs",
                at - m
            );
            same += 1;
        }
    }
    assert!(same > 10 && units > 3, "{same} unchanged, {units} units");
}

static SAFE_CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static SAFE_RIP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// SAFE_POINT: the first request records where it was taken and ends the loop (RCX = 1, as a
/// SetThreadContext while suspended would), then lets the thread go on.
extern "C" fn end_the_loop(cpu: *mut vmmate_x86::CpuState) -> u64 {
    // SAFETY: the running thread's own state, at a safe point.
    let c = unsafe { &mut *cpu };
    if SAFE_CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
        SAFE_RIP.store(c.rip, Ordering::SeqCst);
        c.gpr[1] = 1;
    }
    c.set_pending_byte(0, 0);
    0
}

/// A request (a suspend, a SetThreadContext) that arrives while a unit runs an inner loop whose
/// head lies below the translation's entry is taken at that head's safe point, with RIP = the
/// head, and what the hook changed there is what the loop reads. Without the head's check the
/// request is never seen inside the unit, and the loop runs its 2^36 rounds and fails.
#[test]
fn a_request_is_taken_at_an_inner_loop_heads_safe_point() {
    use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
    use vmmate_x86::{CpuState, jit::SAFE_POINT};
    fault::install_guest_faults();
    let _g = testkit::lock();
    let obj = assemble(
        "jmp 9f; .globl _h; _h:; 1: dec %rcx; jnz 1b; jmp 8f; 9: nop; .globl _s; _s:; \
         test %rcx,%rcx; jnz 1b; 8: nop",
    );
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let at = |l: &str| w.code + (obj.sym(l) - obj.sym("p")) as u64;
    let end = w.code + code.len() as u64;
    for (name, cfg) in [("off", off()), ("unit", unit(jit::UNIT_CAP_DEFAULT))] {
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        emu.add_exit(end);
        let mut cpu = CpuState::new();
        cpu.rip = at("s");
        cpu.gpr[1] = 1 << 36;
        cpu.gpr[4] = w.data + 0x8000;
        SAFE_CALLS.store(0, SeqCst);
        SAFE_RIP.store(0, SeqCst);
        SAFE_POINT.store(end_the_loop as *const () as usize, SeqCst);
        let u0 = jit::UNITS_FORMED.load(Ordering::Relaxed);
        let byte0 = (&raw mut cpu.pending) as usize;
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            // SAFETY: byte 0 of the running thread's pending word, which outlives the run
            // (joined below); written as a single byte, as suspend requests are.
            unsafe { (*(byte0 as *const AtomicU8)).store(1, SeqCst) };
        });
        // SAFETY: code and stack live in the window.
        let exit = unsafe { emu.run(&mut cpu) };
        t.join().unwrap();
        SAFE_POINT.store(0, SeqCst);
        assert_eq!(exit, Exit::Boundary(end), "{name}: exit");
        assert_eq!(SAFE_CALLS.load(SeqCst), 1, "{name}: requests taken");
        assert_eq!(
            SAFE_RIP.load(SeqCst),
            at("h"),
            "{name}: taken at the loop's head"
        );
        assert_eq!(cpu.gpr[1], 0, "{name}: RCX");
        if cfg.unit_cap != 0 {
            assert!(
                jit::UNITS_FORMED.load(Ordering::Relaxed) > u0,
                "{name}: no unit formed"
            );
        }
    }
}

/// A unit whose body passes the host-code limit, whose finished code (tails included) passes the
/// branches' reach (each set to 64 bytes on this thread), or one of whose B.cond/CBZ fixups lands
/// out of reach (the reach set to 4 words: `Asm::lost_reach`) is translated again as blocks: the
/// run ends where the interpreter ends and the fallback counts as `Cap`.
#[test]
fn a_unit_too_large_for_its_branches_falls_back_to_blocks() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; 1: mov $5,%r8d; 2: lea (%rdx,%r8,2),%rdx; test $3,%r8b; jnz 3f; \
               xor $0x55,%rdx; 3: dec %r8d; jnz 2b; ror $3,%rdx; dec %rcx; jnz 1b; xor %eax,%eax";
    let want = run(src, 17, Mode::Interp, off(), None, None);
    for (max, reach, fixup) in [(64, 0, 0), (usize::MAX, 64, 0), (usize::MAX, 0, 4)] {
        // (UNIT_REFUSED's index of Refuse::Cap)
        let c0 = jit::UNIT_REFUSED[6].load(Ordering::Relaxed);
        jit::set_unit_host_max(max);
        jit::set_unit_host_reach(reach);
        jit::set_unit_fixup_reach(fixup);
        let got = run(src, 17, Mode::Jit, unit(jit::UNIT_CAP_DEFAULT), None, None);
        jit::set_unit_host_max(0);
        jit::set_unit_host_reach(0);
        jit::set_unit_fixup_reach(0);
        assert_eq!(got.0, want.0, "exit ({max}, {reach})");
        let d = testkit::diff(&(want.1, want.3.clone()), &(got.1, got.3.clone()), 0);
        assert!(d.is_empty(), "({max}, {reach}) {d}");
        assert_eq!(got.2, want.2, "rip ({max}, {reach})");
        assert!(
            jit::UNIT_REFUSED[6].load(Ordering::Relaxed) > c0,
            "no unit fell back ({max}, {reach})"
        );
    }
}

// ---- i386 (WoW64) guests ----

fn code32(body: &str) -> Vec<u8> {
    testkit::assemble(&format!(
        ".code32\n_p:\n{}\n_e:\n",
        body.replace("; ", "\n")
    ))
    .expect("assemble")
    .func("p")
    .to_vec()
}

/// Run 32-bit `body` from ECX = `iters`, EBX = the data, ESP = a stack in the data window.
fn run32(body: &str, iters: u64, mode: Mode, cfg: Config) -> (Result<(Snap, Vec<u8>), Fault>, u64) {
    let w = testkit::window32();
    let code = code32(body);
    let mut snap = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    snap.gpr[1] = iters;
    snap.gpr[3] = w.data;
    snap.gpr[4] = w.data + 0x8000;
    let data = vec![0u8; 0x1000];
    let case = testkit::Case {
        name: "unit32",
        code: &code,
        data: &data,
        snap,
        flag_mask: fl::ARITH,
    };
    let r = testkit::run_emulated32(&case, mode, cfg);
    (r, testkit::last_state().rip)
}

fn arms32() -> Vec<(&'static str, Config)> {
    let b32 = |c: Config| Config { bits32: true, ..c };
    vec![
        ("off", b32(off())),
        ("unit 64", b32(unit(64))),
        ("unit 512", b32(unit(jit::UNIT_CAP_DEFAULT))),
        ("unit 2048", b32(unit(jit::UNIT_CAP_MAX))),
        (
            "every,ic,fault_flags,unit",
            b32(Config::default()
                .with_levers("every,ic,fault_flags,unit")
                .unwrap()),
        ),
    ]
}

/// i386 kernels: the interpreter's end state in every arm, and units formed where they are on.
#[test]
fn i386_kernels_match_the_interpreter() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let kernels = [
        (
            "diamond in a loop",
            "xor %edx,%edx; 1: test $1,%cl; jz 3f; add $3,%edx; jmp 2f; 3: sub $1,%edx; \
             2: dec %ecx; jnz 1b; xor %eax,%eax",
        ),
        (
            "nested loops",
            "xor %edx,%edx; 1: mov $5,%esi; 2: lea (%edx,%esi,2),%edx; test $3,%esi; jnz 3f; \
             xor $0x55,%edx; 3: dec %esi; jnz 2b; ror $3,%edx; dec %ecx; jnz 1b; xor %eax,%eax",
        ),
        (
            "early returns",
            "xor %edx,%edx; 1: call Lf; add %eax,%edx; dec %ecx; jnz 1b; jmp 9f; \
             Lf: mov %ecx,%eax; test $1,%al; jz 2f; ret; 2: cmp $8,%eax; jb 3f; add $5,%eax; ret; \
             3: shl $2,%eax; ret; 9: xor %eax,%eax",
        ),
        (
            "flags across joins",
            "xor %edx,%edx; 1: mov %ecx,%eax; cmp $7,%eax; jb 3f; lea 1(%edx),%edx; jmp 2f; \
             3: lea 2(%edx),%edx; 2: adc $0,%edx; setbe %al; movzbl %al,%eax; add %eax,%edx; \
             lahf; movzbl %ah,%eax; add %eax,%edx; dec %ecx; jnz 1b; xor %eax,%eax",
        ),
        (
            "a head below the entry",
            "xor %edx,%edx; jmp 2f; 1: add %ecx,%edx; imul $3,%edx,%edx; dec %ecx; jnz 1b; \
             jmp 9f; 2: cmp $0,%ecx; jne 1b; 9: xor %eax,%eax",
        ),
    ];
    for (what, body) in kernels {
        let (want, _) = run32(
            body,
            23,
            Mode::Interp,
            Config {
                bits32: true,
                ..off()
            },
        );
        let want = want.unwrap_or_else(|f| panic!("{what}: interpreter faulted: {f:?}"));
        for (name, cfg) in arms32() {
            let u0 = jit::UNITS_FORMED.load(Ordering::Relaxed);
            let (got, _) = run32(body, 23, Mode::Jit, cfg);
            let got = got.unwrap_or_else(|f| panic!("{what} [{name}]: JIT faulted: {f:?}"));
            let d = testkit::diff(&want, &got, 0);
            assert!(d.is_empty(), "{what} [{name}]: {d}");
            if cfg.unit_cap != 0 {
                assert!(
                    jit::UNITS_FORMED.load(Ordering::Relaxed) > u0,
                    "{what} [{name}]: no unit formed"
                );
            }
        }
    }
}

/// i386: a load from the null page at a join and in an inner loop faults with the state of the
/// switch-off translation (tier 1, exact per instruction), flags included.
#[test]
fn i386_faults_inside_a_unit_match_tier_1() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let kernels = [
        "xor %edx,%edx; 1: cmp $5,%ecx; jb 3f; add $1,%edx; jmp 2f; 3: add $2,%edx; \
         2: cmp $3,%ecx; jne 4f; mov 0x10,%eax; 4: adc $1,%edx; dec %ecx; jnz 1b; xor %eax,%eax",
        "xor %edx,%edx; 1: mov $3,%esi; 2: add %esi,%edx; cmp $2,%ecx; jne 4f; cmp $1,%esi; \
         jne 4f; mov 0x20,%edi; 4: adc $0,%edx; dec %esi; jnz 2b; dec %ecx; jnz 1b; xor %eax,%eax",
    ];
    for body in kernels {
        let arms = arms32();
        let (want, want_rip) = run32(body, 9, Mode::Jit, arms[0].1);
        assert!(want.is_err(), "{body}: no fault");
        let want_state = testkit::last_state();
        for (name, cfg) in &arms[1..] {
            let (got, rip) = run32(body, 9, Mode::Jit, *cfg);
            assert_eq!(got.as_ref().err(), want.as_ref().err(), "{name}: fault");
            assert_eq!(rip, want_rip, "{name}: rip");
            let s = testkit::last_state();
            assert_eq!(s.gpr, want_state.gpr, "{name}: registers");
            let f = |c: &vmmate_x86::CpuState| Snap::from_cpu(c).rflags & fl::ARITH;
            assert_eq!(f(&s), f(&want_state), "{name}: flags at the fault");
        }
    }
}

// ---- ARM64EC: a unit's calls into ARM64EC code (Config::inline_ec) ----

// ec_call (jit::build_stubs) enters the thunk with x9 = the function, x30 = the guest return
// address and sp = RSP; the thunk returns through `CpuState::resume` (as tests/tier2_ec.rs).
// vmm_unitec_inc: [x27] += 1 (x27 is RBX in the ARM64EC mapping). On macOS the function is an
// alternate entry of the thunk's atom, so ld keeps it at its offset word (as tests/tier2_ec.rs).
macro_rules! native_code {
    ($p:literal, $alt:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!(".globl ", $p, "vmm_unitec_thunk"),
            concat!($p, "vmm_unitec_thunk:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_unitec_inc) + 1"),
            concat!(".globl ", $p, "vmm_unitec_inc"),
            $alt,
            concat!($p, "vmm_unitec_inc:"),
            "stp x29, x30, [sp, #-16]!",
            "ldr x10, [x27]",
            "add x10, x10, #1",
            "str x10, [x27]",
            "ldp x29, x30, [sp], #16",
            "ret",
            resume = const std::mem::offset_of!(vmmate_x86::CpuState, resume),
        );
    };
}
#[cfg(target_os = "macos")]
native_code!("_", ".alt_entry _vmm_unitec_inc");
#[cfg(not(target_os = "macos"))]
native_code!("", "");

unsafe extern "C" {
    fn vmm_unitec_inc();
}

/// A loop with a join around an indirect call into ARM64EC code (entered inline through its entry
/// thunk, `call_cont` going on after it inside the unit): every call is made once, and the state
/// across the boundary (RDX's sum, which the loop carries around the call, RSP, the counter) is
/// the switch-off translation's.
#[test]
fn calls_into_arm64ec_code_from_a_unit() {
    ec_calls_from_a_unit(false);
}

/// A direct CALL rel32 to the ARM64EC callee (the guest code mapped within 2 GiB of it): the
/// inline EC call ends its segment and the unit leaves after it.
#[test]
fn a_direct_call_into_arm64ec_code_from_a_unit() {
    ec_calls_from_a_unit(true);
}

/// A fresh mapping of `len` bytes within 1 GiB of `f`.
fn near(f: u64, len: usize) -> u64 {
    for k in 1..64u64 {
        for hint in [f.wrapping_sub(k << 24), f.wrapping_add(k << 24)] {
            // SAFETY: a fresh anonymous mapping at a hint (no MAP_FIXED).
            let p = unsafe {
                libc::mmap(
                    (hint & !0xffff) as *mut libc::c_void,
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_ANON | libc::MAP_PRIVATE,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                continue;
            }
            if (p as u64).abs_diff(f) < 1 << 30 {
                return p as u64;
            }
            // SAFETY: the mapping just made.
            unsafe { libc::munmap(p, len) };
        }
    }
    panic!("no mapping within 1 GiB of {f:#x}");
}

fn ec_calls_from_a_unit(direct: bool) {
    use vmmate_x86::CpuState;
    use vmmate_x86::state::reg;
    fault::install_guest_faults();
    let _g = testkit::lock();
    let f = vmm_unitec_inc as *const () as usize as u64;
    const N: u64 = 101;
    let len = (1usize << 48) >> 15;
    // SAFETY: a fresh anonymous mapping (the EC code map), unmapped below.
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
    let call = if direct {
        ".byte 0xe8,0,0,0,0"
    } else {
        "call *8(%rbx)"
    };
    let body = format!(
        "mov ${N},%r12d; xor %edx,%edx; 0: test $1,%r12b; jz 1f; add $3,%rdx; jmp 2f; \
         1: sub $1,%rdx; 2: {call}; cmp $50,%r12d; jne 3f; add $100,%rdx; 3: dec %r12d; \
         jnz 0b; nop"
    );
    let obj = assemble(&body);
    let mut code = obj.text[obj.sym("p")..obj.sym("e")].to_vec();
    let w = testkit::window();
    const NEAR: usize = 0x10000;
    let base = if direct { near(f, NEAR) } else { w.code };
    if direct {
        let calls: Vec<usize> = (0..code.len() - 4)
            .filter(|&k| code[k..k + 5] == [0xe8, 0, 0, 0, 0])
            .collect();
        assert_eq!(calls.len(), 1, "the CALL rel32 placeholder");
        let c = calls[0];
        let rel = f.wrapping_sub(base + c as u64 + 5) as i64;
        let rel = i32::try_from(rel).expect("within 2 GiB");
        code[c + 1..c + 5].copy_from_slice(&rel.to_le_bytes());
    }
    // SAFETY: the window is ours while the testkit lock is held; the near mapping is ours.
    unsafe {
        let limit = if direct { NEAR } else { testkit::CODE_LIMIT };
        std::ptr::write_bytes(base as *mut u8, 0xcc, limit);
        std::ptr::copy_nonoverlapping(code.as_ptr(), base as *mut u8, code.len());
    }
    let end = base + code.len() as u64 - 1;
    let mut results = Vec::new();
    for (name, levers) in [
        ("off", "every,ic,fault_flags"),
        ("unit", "every,ic,fault_flags,unit"),
    ] {
        let cfg = Config {
            inline_ec: true,
            ..Config::default().with_levers(levers).unwrap()
        };
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        emu.add_exit(end);
        emu.set_ec_bitmap(map as u64);
        emu.set_native_check(move |a| a >> 12 == f >> 12);
        let counter = w.data + 0x1000;
        // SAFETY: the window's data region, ours under the testkit lock.
        unsafe { *(counter as *mut [u64; 2]) = [0, f] };
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = base;
        cpu.gpr[reg::RBX] = counter;
        let sp = w.data + 0x8000;
        cpu.gpr[reg::RSP] = sp;
        let u0 = jit::UNITS_FORMED.load(Ordering::Relaxed);
        loop {
            // SAFETY: code, data and stack live in the window; the callee is this binary's.
            let exit = unsafe { emu.run(&mut cpu) };
            let rsp = cpu.gpr[reg::RSP];
            match exit {
                Exit::Boundary(a) if a == end => break,
                // (a call tier 1 has not linked yet goes to the host: made as native_call would)
                Exit::Boundary(a) if a == f => {
                    // SAFETY: the window's data region and stack.
                    unsafe {
                        *(counter as *mut u64) += 1;
                        cpu.rip = *(rsp as *const u64);
                    }
                    cpu.gpr[reg::RSP] = rsp + 8;
                }
                e => panic!("{name}: {e:?} at rip {:#x}", cpu.rip),
            }
        }
        // SAFETY: as above.
        let calls = unsafe { *(counter as *const u64) };
        assert_eq!((calls, cpu.gpr[reg::RSP]), (N, sp), "{name}: calls and RSP");
        if name == "unit" {
            assert!(
                jit::UNITS_FORMED.load(Ordering::Relaxed) > u0,
                "no unit formed"
            );
        }
        results.push((cpu.gpr[reg::RDX], cpu.gpr[12]));
    }
    assert_eq!(results[0], results[1], "the state after the loop");
    assert_eq!(results[0].0, 3 * 51 - 50 + 100);
    // SAFETY: the mappings made above, which the emulators no longer read.
    unsafe {
        libc::munmap(map, len);
        if direct {
            libc::munmap(base as *mut libc::c_void, NEAR);
        }
    }
}

// ---- qemu counts (scripts: CF-bench style) ----

/// The unit bench kernels, one text for both modes (`B` is EBX/RBX), each looping RCX/ECX times
/// from the label `_s`: `nest` (an inner loop under an if, inside an outer loop: the inner back
/// edge is not the translation's entry), `below` (the same loop entered above, its head below the
/// entry), `joins` (two diamonds per round, flags read after the second join), `tree` and
/// `cfloop` (as xcodegen's region kernels).
fn bench_source(name: &str, bits32: bool) -> String {
    let body = match name {
        "nest" => {
            "_s: xor %edx,%edx; 1: mov $4,%esi; test $1,%cl; jz 4f; 2: lea 3(%edx,%esi),%edx; \
             dec %esi; jnz 2b; jmp 3f; 4: add $7,%edx; 3: dec %ecx; jnz 1b"
        }
        "below" => {
            "jmp _s; 1: mov $4,%esi; test $1,%cl; jz 4f; 2: lea 3(%edx,%esi),%edx; dec %esi; \
             jnz 2b; jmp 3f; 4: add $7,%edx; 3: dec %ecx; jnz 1b; jmp 9f; \
             _s: xor %edx,%edx; test %ecx,%ecx; jnz 1b; 9:"
        }
        "joins" => {
            "_s: xor %edx,%edx; 1: mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jne 3f; add $5,%edx; \
             jmp 2f; 3: sub $1,%edx; 2: test $4,%cl; jz 5f; xor $0x11,%edx; jmp 6f; 5: rol $1,%edx; \
             6: cmp $9,%edx; adc $0,%edx; dec %ecx; jnz 1b"
        }
        "tree" => {
            "_s: xor %edx,%edx; 1: mov %ecx,%eax; and $7,%eax; cmp $3,%eax; je 4f; jl 5f; \
             cmp $5,%eax; je 6f; jg 3f; lea 5(%edx),%edx; jmp 2f; 4: lea 1(%edx),%edx; jmp 2f; \
             5: lea 2(%edx),%edx; jmp 2f; 6: lea 3(%edx),%edx; jmp 2f; 3: lea 4(%edx),%edx; \
             2: dec %ecx; jnz 1b"
        }
        "cfloop" => {
            "_s: xor %edx,%edx; 1: mov %ecx,%eax; shl $28,%eax; add %eax,%edi; jc 3f; inc %esi; \
             3: adc $0,%edx; dec %ecx; jnz 1b"
        }
        _ => panic!("unit bench: no kernel {name}"),
    };
    // (one text: 32-bit operations in x64 code too; its LEA takes an address-size prefix there)
    let _ = bits32;
    format!(".globl _s\n{}", body.replace("; ", "\n"))
}

/// One bench kernel in a loop of `UNIT_BENCH_ITERS` rounds (`UNIT_BENCH_KERNEL`,
/// `UNIT_BENCH_BITS` 32 or 64, `UNIT_BENCH_LEVERS`), for qemu's TCG plugin counts (the
/// per-round host instructions are the difference of two runs). Prints the result, which must
/// not depend on the levers, the host bytes translated and the units formed.
#[test]
#[ignore]
fn unit_bench() {
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let iters: u64 = env("UNIT_BENCH_ITERS", "1000")
        .parse()
        .expect("UNIT_BENCH_ITERS");
    let kernel = env("UNIT_BENCH_KERNEL", "nest");
    let bits32 = env("UNIT_BENCH_BITS", "64") == "32";
    if bits32 && testkit::skip_i386() {
        return;
    }
    let levers = env("UNIT_BENCH_LEVERS", "");
    // (UNIT_BENCH_NODUP=1: no join copied, translate/unit.rs tail_dup)
    jit::set_unit_tail_dup(env("UNIT_BENCH_NODUP", "0") != "1");
    let cfg = Config {
        bits32,
        ..Config {
            unit_cap: 0,
            ..Config::default()
        }
        .with_levers(&levers)
        .expect("levers")
    };
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = bench_source(&kernel, bits32);
    let obj = testkit::assemble(&format!(
        "{}_p:\n{}\n_e:\n",
        if bits32 { ".code32\n" } else { "" },
        src
    ))
    .expect("assemble");
    let code = obj.text[obj.sym("p")..obj.sym("e")].to_vec();
    let start = (obj.sym("s") - obj.sym("p")) as u64;
    let w = if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    };
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let data = vec![0u8; 0x1000];
    let case = testkit::Case {
        name: "unit_bench",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: 0,
    };
    let u0 = jit::UNITS_FORMED.load(Ordering::Relaxed);
    let t0 = std::time::Instant::now();
    let (s, st) = if bits32 {
        let (s, _) = testkit::run_emulated32_with(&case, Mode::Jit, cfg, |_, c| c.rip += start)
            .expect("run");
        (s, testkit::last_stats())
    } else {
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        let (s, _) =
            testkit::run_emulated_on(&mut emu, true, &case, Mode::Jit, cfg, |c| c.rip += start)
                .expect("run");
        (s, emu.jit_stats())
    };
    let ns = t0.elapsed().as_nanos();
    let st = st.expect("jit stats");
    eprintln!(
        "unit_bench {kernel} bits {} iters {iters} levers [{levers}]: result {:#x} host_bytes {} blocks {} dispatches {} units {} ns {ns}",
        if bits32 { 32 } else { 64 },
        s.gpr[2],
        st.host_bytes,
        st.blocks,
        st.dispatches,
        jit::UNITS_FORMED.load(Ordering::Relaxed) - u0
    );
}
