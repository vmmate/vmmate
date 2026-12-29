//! RMWPEND at a fault under the engine's own configuration (x64_config: the NZCV
//! carrier, FLAGS2, STATEMAP and every lever as the engine ships them): an INC/DEC of memory
//! faulting after a rotate by a zero immediate (DOA-FUZZ-GRANULE-40M class C, seeds
//! 1795944400514 and 1795944418912) shows the flags of the record before it, as the interpreter
//! helper does. RDI = 0x10: every access through it faults.

use vmmate_x86::jit::{Config, fault};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const BODIES: &[&str] = &[
    "xorw $0xc610,%r11w; pushq %rcx; popq %rax; rorw $0,%si; incb (%rdi)",
    "cmpl $0xe158e68a,%r11d; movl $0x46f4ffb,%ecx; lahf; rolq $0,%r14; incb (%rdi)",
    "cmp %ecx,%eax; rolq $0,%r14; decw 2(%rdi)",
    "xorw $0x10,%r11w; roll $0,%edx; incl (%rdi)",
    "sub $0x81,%cl; rorb $32,%cl; decb (%rdi)",
    "cmp $0x7158e68a,%r11d; rolq $0,%r14; incq (%rdi)",
];

fn exec(code: &[u8], mode: Mode, cfg: Config) -> (Exit, CpuState) {
    let w = testkit::window();
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: the window is mapped read/write for the life of the process, and the testkit lock
    // makes this test its only user.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let mut c = CpuState::new();
    c.gpr[0] = 100;
    c.gpr[1] = 7;
    c.gpr[3] = w.data + 0x1000;
    c.gpr[4] = w.data + 0x8000;
    c.gpr[5] = w.data + 0x4000;
    c.gpr[6] = w.data + 0x2000;
    c.gpr[7] = 0x10;
    c.gpr[8..16].copy_from_slice(&[
        0x7fff_ffff_ffff_ffff,
        1,
        0x8000_0000,
        0xffff_ffff,
        u64::MAX,
        0x0123_4567_89ab_cdef,
        0xfedc_ba98_7654_3210,
        0x8000_0000_0000_0000,
    ]);
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = Box::new(c);
    cpu.rip = w.code;
    // SAFETY: the snippet's code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    (exit, *cpu)
}

#[test]
fn rmw_fault_flags_under_the_engine_config() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let cfg = vmmate_xtajit::x64_config();
    assert!(
        cfg.rmw_pend && cfg.fault_flags,
        "RMWPEND or fault_flags off in the engine config"
    );
    let oracle = Config {
        interp_only: true,
        ..Config::default()
    };
    let mut bad = Vec::new();
    for body in BODIES {
        let src = format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"));
        let obj = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}\n{src}"));
        let (ie, i) = exec(obj.func("p"), Mode::Jit, oracle);
        let (je, j) = exec(obj.func("p"), Mode::Jit, cfg);
        assert!(matches!(ie, Exit::Fault(_)), "{body}: {ie:x?}");
        if ie != je || i.rip != j.rip || i.rflags() & 0xcd5 != j.rflags() & 0xcd5 || i.gpr != j.gpr
        {
            bad.push(format!(
                "{body}: exit {ie:x?}/{je:x?} rip {:#x}/{:#x} rflags oracle {:#x} engine {:#x}",
                i.rip,
                j.rip,
                i.rflags(),
                j.rflags()
            ));
        }
    }
    assert!(bad.is_empty(), "{} failed:\n{}", bad.len(), bad.join("\n"));
}
