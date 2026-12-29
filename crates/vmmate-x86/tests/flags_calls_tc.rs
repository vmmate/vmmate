//! A block loaded from the persistent cache keeps the runs its translation's
//! look-ahead read (`Block::ahead`, from the record): its Jcc target, on another page of the
//! image and never translated, rewritten by a plain store after the load drops it, and the
//! branch then reads the cmp's CF. Its own test binary: the cache mode is process-wide
//! (`VMMATE_X86_TC`).

use vmmate_x86::jit::{Config, fault, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// A fake PE32+ image at a 64 KiB boundary (as tc_load.rs): its base.
fn image(code: &[(u64, &[u8])]) -> u64 {
    const SIZE: u64 = 0x20000;
    // SAFETY: a fresh anonymous mapping, trimmed to a 64 KiB aligned image below.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (SIZE + 0x10000) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    assert_ne!(m, libc::MAP_FAILED as u64);
    let base = (m + 0xffff) & !0xffff;
    // SAFETY: inside the mapping.
    unsafe {
        let p = base as *mut u8;
        std::ptr::write_bytes(p.add(0x1000), 0xcc, 0xb000);
        *p = b'M';
        *p.add(1) = b'Z';
        *(p.add(60) as *mut u32) = 0x80;
        let pe = p.add(0x80);
        pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
        *(pe.add(8) as *mut u32) = 0x5eed_0843;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = SIZE as u32;
        for (rva, bytes) in code {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(*rva as usize), bytes.len());
        }
    }
    // the image read-only, but for the target's page (16 KiB, the host page on macOS)
    protect(base, SIZE, libc::PROT_READ);
    protect(base + 0x8000, 0x4000, libc::PROT_READ | libc::PROT_WRITE);
    base
}

fn protect(a: u64, len: u64, prot: i32) {
    assert_eq!(
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(a as *mut libc::c_void, len as usize, prot) },
        0
    );
}

/// A new process, as far as the cache knows (tc_load.rs).
fn fresh(exits: &[u64]) -> Emulator {
    vmmate_x86::jit::tc_test_reset();
    let mut e = Emulator::with_config(Mode::Jit, Config::default());
    for &x in exits {
        e.add_exit(x);
    }
    e
}

fn go(emu: &mut Emulator, rip: u64, rax: u64, rbx: u64) -> (Exit, CpuState) {
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[0] = rax;
    cpu.gpr[3] = rbx;
    cpu.set_rflags(0x202);
    // SAFETY: the code lies in our image; it touches no memory.
    let e = unsafe { emu.run(&mut cpu) };
    (e, cpu)
}

#[test]
fn a_cached_callers_look_ahead_target_rewritten_by_a_plain_store_drops_it() {
    let root = std::env::temp_dir().join(format!("vmm-tcahead-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "1");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_GROUP", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
    }
    smc::enable();
    // the write fault's handler: Linux reports a write to a write-protected page as SIGSEGV,
    // which `fault::install` (SIGBUS, macOS's signal for it) does not take
    fault::install_guest_faults();
    // at 0x1000: cmp rbx, rax; jne 0x9000; add ecx, 0 (then the exit at 0x100c); at 0x9000:
    // sub rsp, 0x28; add rsp, 0x28 (a full flag writer first: CF is dead at the Jcc's target)
    let caller: &[u8] = &[
        0x48, 0x39, 0xd8, 0x0f, 0x85, 0xf7, 0x7f, 0, 0, 0x83, 0xc1, 0,
    ];
    let target: &[u8] = &[0x48, 0x83, 0xec, 0x28, 0x48, 0x83, 0xc4, 0x28];
    let base = image(&[(0x1000, caller), (0x9000, target)]);
    let (entry, end, t) = (base + 0x1000, base + 0x100c, base + 0x9000);
    let exits = [end, t + 3];
    let mut emu = fresh(&exits);
    assert_eq!(go(&mut emu, entry, 5, 5).0, Exit::Boundary(end));
    vmmate_x86::jit::tc_finish();

    // a new process: the caller (the Jcc's block and its fall-through) loads, the branch not
    // taken
    let mut emu = fresh(&exits);
    assert_eq!(go(&mut emu, entry, 5, 5).0, Exit::Boundary(end));
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    assert_eq!(loaded & 0xffff_ffff, 2, "refused: {refused:?}");
    // setb %dl over the target's first instruction: a plain store (the page is protected
    // since the load: it faults, and drops the loaded caller through its runs)
    for (i, &c) in [0x0fu8, 0x92, 0xc2].iter().enumerate() {
        // SAFETY: inside our image's writable page.
        unsafe { std::ptr::write_volatile((t + i as u64) as *mut u8, c) };
    }
    let (e, cpu) = go(&mut emu, entry, 1, 2);
    assert_eq!(e, Exit::Boundary(t + 3));
    assert_eq!(
        cpu.gpr[2] & 0xff,
        1,
        "setb: the cmp's CF (0: the loaded caller's skipped store outlived its target's bytes)"
    );
    let _ = std::fs::remove_dir_all(&root);
}
