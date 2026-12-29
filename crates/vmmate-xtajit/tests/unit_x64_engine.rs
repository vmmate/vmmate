//! OPT-X64 Slice 1 engine-config tests: verifies `x64_config()` leaves units opt-in
//! (`unit_cap = 0`) while keeping `unit_flags2` and `unit_heat` ON by default (with carrier OFF),
//! preserves 1-block self-loops on LOOPSTEADY/ycache_loop and forms heat-gated units on hot
//! multi-block x64 loops when units are opted in, and keeps `i386_config()` completely unchanged
//! (`unit_cap = 512`, `unit_flags2 = false`, `unit_heat = 0`, carrier ON).

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{
    self, Config, LOOP_STEADY, SharedJit, Tso, UNIT_CAP_DEFAULT, UNIT_HEAT_DEFAULT, fault, smc,
    unitrt,
};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

fn x64_engine_cfg() -> Config {
    let mut c = vmmate_xtajit::x64_config();
    if c.tso == Tso::Hardware && !jit::enable_hw_tso() {
        c.tso = Tso::Rcpc;
    }
    c
}

fn fake_pe(chunks: &[(u64, &[u8])], stamp: u32, size: u64) -> u64 {
    // SAFETY: anonymous mapping for fake read-only PE image.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (size + 0x10000) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    assert_ne!(m, libc::MAP_FAILED as u64);
    let base = (m + 0xffff) & !0xffff;
    // SAFETY: inside mapping.
    unsafe {
        let p = base as *mut u8;
        std::ptr::write_bytes(p.add(0x1000), 0xcc, (size - 0x1000) as usize);
        *p = b'M';
        *p.add(1) = b'Z';
        *(p.add(60) as *mut u32) = 0x80;
        let pe = p.add(0x80);
        pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
        *(pe.add(8) as *mut u32) = stamp;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = size as u32;
        for (rva, bytes) in chunks {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(*rva as usize), bytes.len());
        }
    }
    assert_eq!(
        // SAFETY: own mapping.
        unsafe { libc::mprotect(base as *mut libc::c_void, size as usize, libc::PROT_READ) },
        0
    );
    base
}

/// x64_config() leaves units opt-in (`unit_cap == 0`) with `unit_flags2` on and `unit_heat` at 16;
/// with units enabled (`unit_cap = UNIT_CAP_DEFAULT`), it keeps 1-block self-loops on LOOPSTEADY
/// and unitizes hot multi-block loops only past heat 16.
#[test]
fn x64_config_units_opt_in_flags2_and_heat_and_preserves_self_loops() {
    if std::env::vars().any(|(k, _)| k.starts_with("VMMATE_X86_")) {
        return;
    }
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _lock = testkit::lock();

    let mut cfg = x64_engine_cfg();
    assert_eq!(cfg.unit_cap, 0, "x64 unit_cap default off (opt-in)");
    assert!(cfg.unit_flags2, "x64 unit_flags2 default on");
    assert_eq!(cfg.unit_heat, UNIT_HEAT_DEFAULT, "x64 unit_heat default 16");
    assert!(!cfg.nzcv_carrier, "x64 nzcv_carrier default off");
    assert!(cfg.statemap && cfg.flags2 && cfg.fault_flags && cfg.loop_steady);
    cfg.unit_cap = UNIT_CAP_DEFAULT;

    // 1. 1-block self-loop stays LOOPSTEADY (not a 1-block unit) under x64_config() with units on
    let sl = testkit::assemble(
        ".globl _p\n_p:\n1:\nmov 8(%rbp,%rcx,4),%edx\nadd %edx,%eax\nsub $1,%ecx\njnz 1b\nnop\n.globl _e\n_e:\n",
    )
    .expect("asm");
    let sl_code = &sl.text[sl.sym("p")..sl.sym("e")];
    let w = testkit::window();
    // SAFETY: testkit::lock held; window code region is owned by this test.
    unsafe {
        libc::mprotect(
            w.code as *mut libc::c_void,
            testkit::CODE_REGION,
            libc::PROT_READ | libc::PROT_WRITE,
        );
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(sl_code.as_ptr(), w.code as *mut u8, sl_code.len());
    }
    let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
    let s0 = LOOP_STEADY.load(Relaxed);
    let mut c_no_t2 = cfg;
    c_no_t2.tier2 = 0; // isolate tier-1 self-loop vs unit decision
    let mut emu = Emulator::with_config(Mode::Jit, c_no_t2);
    emu.add_exit(w.code + sl_code.len() as u64);
    let mut cpu = CpuState::new();
    cpu.rip = w.code;
    cpu.gpr[0] = 0;
    cpu.gpr[1] = 32;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.gpr[5] = w.data + 0x4000;
    cpu.set_rflags(0x202);
    assert_eq!(
        // SAFETY: guest code, stack, and data live in the testkit window.
        unsafe { emu.run(&mut cpu) },
        Exit::Boundary(w.code + sl_code.len() as u64)
    );
    assert!(
        LOOP_STEADY.load(Relaxed) > s0,
        "1-block self-loop must use LOOPSTEADY under x64_config with units enabled"
    );
    assert_eq!(
        unitrt::UNITS_PUBLISHED.load(Relaxed),
        u0,
        "1-block self-loop must not publish a unit under x64_config with units enabled"
    );

    // 2. Heat gate + multi-block unit under x64_config() with units on (and unit_hot=true, as
    // process_jit).
    // Outer loop with an inner 2-trip loop + diamond: tier-1 REGION cannot swallow an inner loop,
    // so the outer back edge always hits Jit::link (heat 1..16 -> 1 unit), while the inner 1-block
    // self-loop hits Refuse::Single and never forms its own unit.
    let loop_obj = testkit::assemble(
        ".globl _p\n_p:\n1:\nmov $2,%edx\n2:\nadd $1,%eax\ndec %edx\njnz 2b\ntest $1,%cl\njz 3f\nadd $3,%eax\n3:\ndec %ecx\njnz 1b\nret\n.globl _e\n_e:\n",
    )
    .expect("asm");
    let loop_body = &loop_obj.text[loop_obj.sym("p")..loop_obj.sym("e")];
    let want_sum = |n: u64| -> u64 { (1..=n).map(|k| 2 + if k & 1 != 0 { 3 } else { 0 }).sum() };
    let exit_rva = 0x1000u64;
    let mut chunks: Vec<(u64, &[u8])> = (0..32u64)
        .map(|k| (0x2000 + k * 0x100, loop_body))
        .collect();
    let hot_rva = 0x8000u64;
    chunks.push((hot_rva, loop_body));
    let base = fake_pe(&chunks, 0x9930_0002, 0x10000);

    let j = SharedJit::new(c_no_t2);
    j.lock().set_unit_hot(true);
    j.lock().set_unit_t2_stop(true);
    let mut emu = Emulator::with_shared(j.clone());
    emu.add_exit(base + exit_rva);

    let call_loop = |emu: &mut Emulator, rva: u64, iters: u64| -> u64 {
        let mut stack = vec![0u64; 128];
        let sp = stack.as_mut_ptr() as u64 + 8 * 120;
        // SAFETY: sp points inside `stack` (`120 < 128`, 8-byte aligned).
        unsafe { *(sp as *mut u64) = base + exit_rva };
        let mut cpu = CpuState::new();
        cpu.rip = base + rva;
        cpu.gpr[0] = 0;
        cpu.gpr[1] = iters;
        cpu.gpr[4] = sp;
        cpu.set_rflags(0x202);
        assert_eq!(
            // SAFETY: guest code lives in `fake_pe` and stack lives in `stack`.
            unsafe { emu.run(&mut cpu) },
            Exit::Boundary(base + exit_rva)
        );
        cpu.gpr[0]
    };

    let u1 = unitrt::UNITS_PUBLISHED.load(Relaxed);
    for k in 0..32u64 {
        assert_eq!(call_loop(&mut emu, 0x2000 + k * 0x100, 2), want_sum(2));
    }
    assert_eq!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) - u1,
        0,
        "32 cold 1-trip loops must form 0 units under x64_config with units enabled"
    );
    assert_eq!(call_loop(&mut emu, hot_rva, 24), want_sum(24));
    assert_eq!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) - u1,
        1,
        "hot multi-block loop past heat 16 must form 1 unit under x64_config with units enabled"
    );
}

/// i386_config() stays unchanged: bits32=true, unit_cap=512, unit_flags2=false, unit_heat=0,
/// nzcv_carrier=true (with FlagM).
#[test]
fn i386_config_unchanged_defaults() {
    if std::env::vars().any(|(k, _)| k.starts_with("VMMATE_X86_")) {
        return;
    }
    let c = vmmate_xtajit::i386_config();
    assert!(c.bits32, "i386 bits32");
    assert_eq!(c.unit_cap, UNIT_CAP_DEFAULT, "i386 unit_cap unchanged");
    assert!(!c.unit_flags2, "i386 unit_flags2 stays off");
    assert_eq!(c.unit_heat, 0, "i386 unit_heat stays 0 (immediate)");
    assert!(c.nzcv_carrier, "i386 nzcv_carrier stays on");
}
