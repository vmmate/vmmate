//! Windows-faithful faults and traps (x86-faults lane; tests/probes/faithful/faithful.c, the expected
//! answers from Wine's ntdll:exception tables and the Intel SDM), in the interpreter and the JIT:
//! - #GP (STATUS_PRIVILEGED_INSTRUCTION) for RDMSR/WRMSR/INVD/WBINVD/CLTS/SWAPGS at the instruction;
//! - ICEBP (F1): a single-step trap after it;
//! - LSL/LAR/VERR/VERW: Windows' GDT values, ZF only;
//! - the trap flag on REP string instructions: one trap per iteration;
//! - debug registers: execute breakpoints (fault, RF), data breakpoints (trap after the access);
//! - RDTSC after LFENCE: never below a value another thread published with an ordered read.
//!
//! Its own test binary: the guest-fault handlers are process-wide.

use vmmate_x86::jit::{Config, fault};
use vmmate_x86::state::{DebugRegs, RF, fl};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

const MODES: [Mode; 2] = [Mode::Interp, Mode::Jit];

/// Run `code` (64-bit) from the testkit window in a fresh emulator until it leaves at its end or
/// stops; `prep` edits the state and the emulator first. Returns the exit, the final state and
/// the emulator (for its debug registers).
fn run(
    mode: Mode,
    code: &[u8],
    prep: impl FnOnce(&mut CpuState, &mut Emulator),
) -> (Exit, CpuState, Emulator) {
    let w = testkit::window();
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
    prep(&mut cpu, &mut emu);
    // SAFETY: code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    (exit, cpu, emu)
}

/// Run on from where `cpu` stopped.
fn resume(emu: &mut Emulator, cpu: &mut CpuState) -> Exit {
    // SAFETY: as in run.
    unsafe { emu.run(cpu) }
}

#[test]
fn cpl0_instructions_raise_gp_at_the_instruction() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    for code in [
        &[0x0f, 0x32][..],   // rdmsr
        &[0x0f, 0x30],       // wrmsr
        &[0x0f, 0x08],       // invd
        &[0x0f, 0x09],       // wbinvd
        &[0x0f, 0x06],       // clts
        &[0x0f, 0x01, 0xf8], // swapgs
    ] {
        for mode in MODES {
            // nop; <instruction>; nop
            let mut c = vec![0x90];
            c.extend_from_slice(code);
            c.push(0x90);
            let (exit, cpu, _) = run(mode, &c, |_, _| {});
            assert_eq!(
                exit,
                Exit::Fault(Fault::GeneralProtection),
                "{code:02x?} {mode:?}"
            );
            assert_eq!(
                cpu.rip,
                w.code + 1,
                "{code:02x?} {mode:?}: RIP at the instruction"
            );
        }
    }
}

#[test]
fn icebp_is_a_single_step_trap_after_it() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    for mode in MODES {
        // nop; icebp; nop; nop
        let (exit, mut cpu, mut emu) = run(mode, &[0x90, 0xf1, 0x90, 0x90], |_, _| {});
        assert_eq!(exit, Exit::Fault(Fault::SingleStep), "{mode:?}");
        assert_eq!(cpu.rip, w.code + 2, "{mode:?}: RIP past F1 (Wine table 37)");
        // resuming there runs on to the end
        assert_eq!(
            resume(&mut emu, &mut cpu),
            Exit::Boundary(w.code + 4),
            "{mode:?}"
        );
    }
}

/// `mov ecx, sel; mov eax, 0x5e5e5e5e; stc; <op>` with the flags captured: (rax, ZF, CF).
fn selector_query(mode: Mode, op: &[u8], sel: u32) -> (u64, bool, bool) {
    let mut code = vec![0xb9];
    code.extend_from_slice(&sel.to_le_bytes());
    code.extend_from_slice(&[0xb8, 0x5e, 0x5e, 0x5e, 0x5e, 0xf9]);
    code.extend_from_slice(op);
    let case = Case {
        name: "selector",
        code: &code,
        data: &[0; 16],
        snap: Snap::default(),
        flag_mask: 0,
    };
    let (s, _) = testkit::run_emulated(&case, mode, Config::default()).expect("no fault");
    (s.gpr[0], s.rflags & fl::ZF != 0, s.rflags & fl::CF != 0)
}

#[test]
fn lsl_lar_verr_verw_report_windows_gdt() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    const LSL: &[u8] = &[0x0f, 0x03, 0xc1]; // lsl eax, ecx
    const LAR: &[u8] = &[0x0f, 0x02, 0xc1]; // lar eax, ecx
    const LSL16: &[u8] = &[0x66, 0x0f, 0x03, 0xc1]; // lsl ax, cx
    const VERR: &[u8] = &[0x0f, 0x00, 0xe1]; // verr cx
    const VERW: &[u8] = &[0x0f, 0x00, 0xe9]; // verw cx
    for mode in MODES {
        // (selector, LSL, LAR, readable, writable); None: invalid at CPL 3
        type Row = (u32, Option<(u64, u64)>, bool, bool);
        let table: [Row; 9] = [
            (0x23, Some((0xffff_ffff, 0x00c0_fb00)), true, false),
            (0x2b, Some((0xffff_ffff, 0x00c0_f300)), true, true),
            (0x28, Some((0xffff_ffff, 0x00c0_f300)), true, true), // RPL 0 is fine at DPL 3
            (0x33, Some((0, 0x0020_fb00)), true, false),
            (0x53, Some((0x3c00, 0x0040_f300)), true, true),
            (0x00, None, false, false),
            (0x10, None, false, false), // kernel code, DPL 0
            (0x2f, None, false, false), // TI = 1: no LDT
            (0x63, None, false, false),
        ];
        for (sel, lim_ar, r, wr) in table {
            let (lsl, zl, cf) = selector_query(mode, LSL, sel);
            let (lar, za, _) = selector_query(mode, LAR, sel);
            assert!(cf, "{mode:?} {sel:#x}: CF kept");
            match lim_ar {
                Some((lim, ar)) => {
                    assert_eq!((lsl, zl), (lim, true), "{mode:?} lsl {sel:#x}");
                    assert_eq!((lar, za), (ar, true), "{mode:?} lar {sel:#x}");
                }
                None => {
                    assert_eq!((lsl, zl), (0x5e5e_5e5e, false), "{mode:?} lsl {sel:#x}");
                    assert_eq!((lar, za), (0x5e5e_5e5e, false), "{mode:?} lar {sel:#x}");
                }
            }
            assert_eq!(
                selector_query(mode, VERR, sel).1,
                r,
                "{mode:?} verr {sel:#x}"
            );
            assert_eq!(
                selector_query(mode, VERW, sel).1,
                wr,
                "{mode:?} verw {sel:#x}"
            );
        }
        // 16-bit LSL writes the low word only
        assert_eq!(selector_query(mode, LSL16, 0x53).0, 0x5e5e_3c00, "{mode:?}");
    }
}

/// Step `code` with the trap flag, re-arming TF after each trap (as the probe's handler does);
/// returns the offsets the traps reported, until the code's end.
fn trace_tf(mode: Mode, code: &[u8], prep: impl FnOnce(&mut CpuState)) -> Vec<u64> {
    let w = testkit::window();
    let (mut exit, mut cpu, mut emu) = run(mode, code, |c, _| {
        prep(c);
        c.flags.rflags |= fl::TF;
    });
    let mut ips = Vec::new();
    while exit == Exit::Fault(Fault::SingleStep) && ips.len() < 64 {
        ips.push(cpu.rip - w.code);
        cpu.flags.rflags |= fl::TF;
        exit = resume(&mut emu, &mut cpu);
    }
    assert_eq!(exit, Exit::Boundary(w.code + code.len() as u64), "{mode:?}");
    ips
}

#[test]
fn trap_flag_traps_after_each_rep_iteration() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    for mode in MODES {
        // nop; rep movsb; nop: traps at 1 (after nop), 1, 1 (iterations 1, 2), 3 (after the
        // last), 4 (after the nop) = faithful.c tf.single_step's L2, L3, L3, L3, END pattern
        let ips = trace_tf(mode, &[0x90, 0xf3, 0xa4, 0x90], |c| {
            c.gpr[1] = 3;
            c.gpr[6] = w.data;
            c.gpr[7] = w.data + 0x100;
        });
        assert_eq!(ips, [1, 1, 1, 3, 4], "{mode:?}");
        // a count of 0: the instruction completes with no iteration, one trap after it
        let ips = trace_tf(mode, &[0xf3, 0xaa, 0x90], |c| {
            c.gpr[1] = 0;
            c.gpr[7] = w.data;
        });
        assert_eq!(ips, [2, 3], "{mode:?}");
        // repe cmpsb stops at the first difference (iteration 2 of 4)
        // SAFETY: the window's data region.
        unsafe {
            std::ptr::copy_nonoverlapping(b"abcd".as_ptr(), w.data as *mut u8, 4);
            std::ptr::copy_nonoverlapping(b"axcd".as_ptr(), (w.data + 0x100) as *mut u8, 4);
        }
        let ips = trace_tf(mode, &[0xf3, 0xa6, 0x90], |c| {
            c.gpr[1] = 4;
            c.gpr[6] = w.data;
            c.gpr[7] = w.data + 0x100;
        });
        assert_eq!(ips, [0, 2, 3], "{mode:?}");
    }
}

fn dbg(dr: [u64; 4], dr7: u64) -> DebugRegs {
    DebugRegs { dr, dr6: 0, dr7 }
}

#[test]
fn execute_breakpoint_faults_before_the_instruction_once_with_rf() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    for mode in MODES {
        // nop; nop; mov eax, 7; nop
        let code = [0x90, 0x90, 0xb8, 7, 0, 0, 0, 0x90];
        let (exit, mut cpu, mut emu) = run(mode, &code, |_, e| {
            e.set_debug_regs(dbg([w.code + 2, 0, 0, 0], 1)); // L0, execute
        });
        assert_eq!(exit, Exit::Fault(Fault::SingleStep), "{mode:?}");
        assert_eq!(
            cpu.rip,
            w.code + 2,
            "{mode:?}: a fault, the instruction did not run"
        );
        assert_eq!(cpu.gpr[0], 0, "{mode:?}");
        assert_eq!(emu.debug_regs().dr6 & 0xf, 1, "{mode:?}: DR6.B0");
        // resumed with RF (DR7 kept): the instruction runs, no second breakpoint
        cpu.flags.rflags |= RF;
        assert_eq!(
            resume(&mut emu, &mut cpu),
            Exit::Boundary(w.code + 8),
            "{mode:?}"
        );
        assert_eq!(cpu.gpr[0], 7, "{mode:?}");
        assert_eq!(
            cpu.flags.rflags & RF,
            0,
            "{mode:?}: RF cleared after the instruction"
        );
        // a disabled slot or a data slot at the same address does not fire
        let (exit, ..) = run(mode, &code, |_, e| {
            e.set_debug_regs(dbg([w.code + 2, w.code + 2, 0, 0], 1 << 2 | 1 << 20));
        });
        assert_eq!(exit, Exit::Boundary(w.code + 8), "{mode:?}");
        // on a REP string instruction it fires once, not again between iterations (RF set
        // while iterations remain): nop; mov ecx, 3; rep stosb; nop
        let rep = [0x90, 0xb9, 3, 0, 0, 0, 0xf3, 0xaa, 0x90];
        let (exit, mut cpu, mut emu) = run(mode, &rep, |c, e| {
            c.gpr[7] = w.data + 0x80;
            e.set_debug_regs(dbg([w.code + 6, 0, 0, 0], 1));
        });
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 6),
            "{mode:?}"
        );
        cpu.flags.rflags |= RF;
        assert_eq!(
            resume(&mut emu, &mut cpu),
            Exit::Boundary(w.code + 9),
            "{mode:?}: one breakpoint"
        );
        assert_eq!(
            (cpu.gpr[1], cpu.gpr[7]),
            (0, w.data + 0x83),
            "{mode:?}: all 3 iterations ran"
        );
        assert_eq!(
            cpu.flags.rflags & RF,
            0,
            "{mode:?}: RF cleared when the instruction completes"
        );
    }
}

#[test]
fn data_breakpoints_trap_after_the_access() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let var = w.data + 0x40;
    // DR1 = var, L1, R/W 01 (write), LEN 11 (4 bytes)
    let write4 = dbg([0, var, 0, 0], 1 << 2 | 1 << 20 | 3 << 22);
    // DR1 = var, L1, R/W 11 (read or write), LEN 00 (1 byte)
    let rw1 = dbg([0, var + 2, 0, 0], 1 << 2 | 3 << 20);
    for mode in MODES {
        let prep = |d: DebugRegs| {
            move |c: &mut CpuState, e: &mut Emulator| {
                c.gpr[6] = var;
                c.gpr[0] = 0x1234;
                e.set_debug_regs(d);
            }
        };
        // mov [rsi], eax; nop; nop: a trap after the store, DR6.B1
        let (exit, cpu, emu) = run(mode, &[0x89, 0x06, 0x90, 0x90], prep(write4));
        assert_eq!(exit, Exit::Fault(Fault::SingleStep), "{mode:?}");
        assert_eq!(cpu.rip, w.code + 2, "{mode:?}: after the store");
        assert_eq!(emu.debug_regs().dr6 & 0xf, 2, "{mode:?}: DR6.B1");
        // SAFETY: the window's data region.
        let stored = unsafe { *(var as *const u32) };
        assert_eq!(stored, 0x1234, "{mode:?}: the store happened");
        // a read does not fire a write breakpoint; a byte store next to it neither
        let (exit, ..) = run(mode, &[0x8b, 0x06, 0x88, 0x46, 0x04, 0x90], prep(write4));
        assert_eq!(exit, Exit::Boundary(w.code + 6), "{mode:?}");
        // a read/write breakpoint fires on a read overlapping its byte
        let (exit, cpu, _) = run(mode, &[0x90, 0x8b, 0x06, 0x90], prep(rw1));
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 3),
            "{mode:?}"
        );
        // a PUSH onto the watched slot (RSP = var + 8)
        let (exit, cpu, _) = run(mode, &[0x50, 0x90], |c, e| {
            prep(write4)(c, e);
            c.gpr[4] = var + 8;
        });
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 1),
            "{mode:?}"
        );
        // rep stosb over it: the trap comes after the iteration that wrote var (RDI = var - 2)
        let (exit, cpu, _) = run(mode, &[0xf3, 0xaa, 0x90], |c, e| {
            prep(write4)(c, e);
            c.gpr[1] = 8;
            c.gpr[7] = var - 2;
        });
        assert_eq!(exit, Exit::Fault(Fault::SingleStep), "{mode:?}");
        assert_eq!(cpu.rip, w.code, "{mode:?}: still inside the REP");
        assert_eq!(
            (cpu.gpr[7], cpu.gpr[1]),
            (var + 1, 5),
            "{mode:?}: 3 iterations ran"
        );
        // DR7 = 0 runs on unchanged
        let (exit, ..) = run(mode, &[0x89, 0x06, 0x90], prep(dbg([0, var, 0, 0], 0)));
        assert_eq!(exit, Exit::Boundary(w.code + 3), "{mode:?}");
    }
}

#[test]
fn lfence_rdtsc_is_ordered_after_another_threads_published_value() {
    use std::sync::atomic::{AtomicBool, Ordering};
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let publ = w.data + 0x80;
    // loop: mov rbx, [rsi]; lfence; rdtsc; shl rdx, 32; or rax, rdx; cmp rax, rbx;
    //       jae ok; inc r8; ok: dec rcx; jnz loop
    let code = [
        0x48, 0x8b, 0x1e, 0x0f, 0xae, 0xe8, 0x0f, 0x31, 0x48, 0xc1, 0xe2, 0x20, 0x48, 0x09, 0xd0,
        0x48, 0x39, 0xd8, 0x73, 0x03, 0x49, 0xff, 0xc0, 0x48, 0xff, 0xc9, 0x75, 0xe4,
    ];
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let writer = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            // SAFETY: an aligned u64 in the window's data region, read by the guest only.
            let p = unsafe { &*(publ as *const std::sync::atomic::AtomicU64) };
            while !stop.load(Ordering::Relaxed) {
                p.store(vmmate_x86::interp::rdtsc(), Ordering::Release);
            }
        })
    };
    let mut backs = Vec::new();
    for mode in MODES {
        let (exit, cpu, _) = run(mode, &code, |c, _| {
            c.gpr[6] = publ;
            c.gpr[1] = 2_000_000;
            c.gpr[8] = 0;
        });
        assert_eq!(exit, Exit::Boundary(w.code + code.len() as u64), "{mode:?}");
        backs.push((mode, cpu.gpr[8]));
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    for (mode, b) in backs {
        assert_eq!(
            b, 0,
            "{mode:?}: reads below the other thread's published value"
        );
    }
}

#[test]
fn data_breakpoints_tell_reads_from_writes_for_x87_xlat_and_stack_forms() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let var = w.data + 0x40;
    // DR1 = var, L1, R/W 01 (write), LEN 11 (4 bytes)
    let write4 = dbg([0, var, 0, 0], 1 << 2 | 1 << 20 | 3 << 22);
    // DR1 = var + 2, L1, R/W 11 (read or write), LEN 00 (1 byte)
    let rw1 = dbg([0, var + 2, 0, 0], 1 << 2 | 3 << 20);
    for mode in MODES {
        let prep = |d: DebugRegs| {
            move |c: &mut CpuState, e: &mut Emulator| {
                c.gpr[6] = var;
                c.gpr[3] = var;
                e.set_debug_regs(d);
            }
        };
        // SAFETY: the window's data region.
        unsafe { *(var as *mut f32) = 1.5 };
        // the x87 loads and arithmetic only read their operand: fld dword [rsi];
        // fild dword [rsi]; fadd dword [rsi]; fstp st0; fstp st0
        let reads = [0xd9, 0x06, 0xdb, 0x06, 0xd8, 0x06, 0xdd, 0xd8, 0xdd, 0xd8];
        let (exit, ..) = run(mode, &reads, prep(write4));
        assert_eq!(exit, Exit::Boundary(w.code + 10), "{mode:?}: x87 reads");
        // the stores write it: fld dword [rsi]; fstp dword [rsi] (trap after the FSTP)
        let (exit, cpu, _) = run(mode, &[0xd9, 0x06, 0xd9, 0x1e, 0x90], prep(write4));
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 4),
            "{mode:?}: fstp m32"
        );
        // fld dword [rsi]; fistp dword [rsi]
        let (exit, cpu, _) = run(mode, &[0xd9, 0x06, 0xdb, 0x1e, 0x90], prep(write4));
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 4),
            "{mode:?}: fistp m32"
        );
        // fnstenv [rsi] (28 bytes over var)
        let (exit, cpu, _) = run(mode, &[0xd9, 0x36, 0x90], prep(write4));
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 2),
            "{mode:?}: fnstenv"
        );
        // XLAT reads [rbx + al]: no write breakpoint, but a read/write one on that byte
        let (exit, ..) = run(mode, &[0xd7, 0x90], |c, e| {
            prep(write4)(c, e);
            c.gpr[0] = 0;
        });
        assert_eq!(exit, Exit::Boundary(w.code + 2), "{mode:?}: xlat read");
        let (exit, cpu, _) = run(mode, &[0xd7, 0x90], |c, e| {
            prep(rw1)(c, e);
            c.gpr[0] = 2;
        });
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 1),
            "{mode:?}: xlat rw"
        );
        // PUSHF writes its stack slot (RSP = var + 8)
        let (exit, cpu, _) = run(mode, &[0x9c, 0x90], |c, e| {
            prep(write4)(c, e);
            c.gpr[4] = var + 8;
        });
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 1),
            "{mode:?}: pushf"
        );
    }
}

#[test]
fn dr6_reports_each_debug_exceptions_own_conditions() {
    use vmmate_x86::state::{DR6_BS, DR6_INIT};
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let var = w.data + 0x40;
    for mode in MODES {
        // the trap flag alone: DR6.BS
        let (exit, _, emu) = run(mode, &[0x90, 0x90], |c, _| c.flags.rflags |= fl::TF);
        assert_eq!(exit, Exit::Fault(Fault::SingleStep), "{mode:?}");
        assert_eq!(emu.debug_regs().dr6, DR6_INIT | DR6_BS, "{mode:?}: BS");
        // an execute breakpoint (B0), then a data breakpoint (B1): the second #DB reports B1
        // alone (no B0 left from the first, no BS)
        // nop; mov [rsi], eax; nop
        let code = [0x90, 0x89, 0x06, 0x90];
        let both = dbg([w.code + 1, var, 0, 0], 1 | 1 << 2 | 1 << 20 | 3 << 22);
        let (exit, mut cpu, mut emu) = run(mode, &code, |c, e| {
            c.gpr[6] = var;
            e.set_debug_regs(both);
        });
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 1),
            "{mode:?}"
        );
        assert_eq!(emu.debug_regs().dr6, DR6_INIT | 1, "{mode:?}: B0");
        cpu.flags.rflags |= RF;
        assert_eq!(resume(&mut emu, &mut cpu), Exit::Fault(Fault::SingleStep));
        assert_eq!(cpu.rip, w.code + 3, "{mode:?}: after the store");
        assert_eq!(
            emu.debug_regs().dr6,
            DR6_INIT | 2,
            "{mode:?}: B1 replaces B0"
        );
        // a data breakpoint under the trap flag: one #DB with B1 and BS
        let (exit, cpu, emu) = run(mode, &[0x89, 0x06, 0x90], |c, e| {
            c.gpr[6] = var;
            c.flags.rflags |= fl::TF;
            e.set_debug_regs(dbg([0, var, 0, 0], 1 << 2 | 1 << 20 | 3 << 22));
        });
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 2),
            "{mode:?}"
        );
        assert_eq!(
            emu.debug_regs().dr6,
            DR6_INIT | DR6_BS | 2,
            "{mode:?}: B1 + BS"
        );
        assert_eq!(cpu.flags.rflags & fl::TF, 0, "{mode:?}: TF cleared");
    }
}

#[test]
fn io_breakpoints_alone_keep_the_fast_path_and_a_shared_handle_sets_dr7() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    // L0 with R/W 10 (I/O): never fires in user mode, not active
    let io = dbg([w.code + 1, 0, 0, 0], 1 | 2 << 16);
    assert!(!io.active());
    assert!(dbg([0; 4], 1).active());
    assert!(dbg([0; 4], 1).exec_only());
    assert!(!dbg([0; 4], 1 << 2 | 1 << 20).exec_only());
    for mode in MODES {
        let (exit, ..) = run(mode, &[0x90, 0x90, 0x90], |_, e| e.set_debug_regs(io));
        assert_eq!(
            exit,
            Exit::Boundary(w.code + 3),
            "{mode:?}: I/O slot ignored"
        );
        // the handle a host keeps (Emulator::debug_cell) loads DR7 the run loop sees
        let (exit, cpu, emu) = run(mode, &[0x90, 0x90, 0x90], |_, e| {
            e.debug_cell().store(dbg([w.code + 1, 0, 0, 0], 1));
        });
        assert_eq!(
            (exit, cpu.rip),
            (Exit::Fault(Fault::SingleStep), w.code + 1),
            "{mode:?}"
        );
        assert_eq!(
            emu.debug_cell().load().dr6 & 0xf,
            1,
            "{mode:?}: B0 in the handle"
        );
    }
}
