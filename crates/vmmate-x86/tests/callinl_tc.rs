//! `Config::call_inline` and the persistent cache. A process that saves
//! blocks holding inlined calls (switch on) and one that loads with the switch off: the codegen
//! key differs, so the second translates its own (no inlined call loads into it), and a third
//! process with the switch on again loads the saved blocks and runs them right. Its own test
//! binary: the cache mode is process-wide (`VMMATE_X86_TC`).

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{CALLINL_SITES, Config, fault, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// A fake PE32+ image at a 64 KiB boundary (as flags_calls_tc.rs), read-only after the copy:
/// its base.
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
        *(pe.add(8) as *mut u32) = 0x5eed_0442;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = SIZE as u32;
        for (rva, bytes) in code {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(*rva as usize), bytes.len());
        }
    }
    assert_eq!(
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(base as *mut libc::c_void, SIZE as usize, libc::PROT_READ) },
        0
    );
    base
}

/// A new process, as far as the cache knows (tc_load.rs).
fn fresh(call_inline: bool, exit: u64) -> Emulator {
    vmmate_x86::jit::tc_test_reset();
    let cfg = Config {
        call_inline,
        ..Config::default()
    };
    let mut e = Emulator::with_config(Mode::Jit, cfg);
    e.add_exit(exit);
    e
}

/// Runs the caller with rax 5, rbx 7, rcx 1: returns rax and rcx.
fn go(emu: &mut Emulator, rip: u64, exit: u64) -> (u64, u64) {
    let mut stack = vec![0u64; 512];
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[0] = 5;
    cpu.gpr[3] = 7;
    cpu.gpr[1] = 1;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 256 * 8;
    cpu.set_rflags(0x202);
    // SAFETY: the code lies in our image; it touches only the stack above.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(exit));
    (cpu.gpr[0], cpu.gpr[1])
}

#[test]
fn a_cache_saved_with_inlined_calls_is_not_loaded_with_the_switch_off() {
    let root = std::env::temp_dir().join(format!("vmm-tccallinl-{}", std::process::id()));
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
    fault::install_guest_faults();
    // at 0x1000: call 0x2000; add ecx, 1 (then the exit at 0x1008); at 0x2000:
    // lea rax, [rax + rbx]; ret
    let caller: &[u8] = &[0xe8, 0xfb, 0x0f, 0, 0, 0x83, 0xc1, 0x01];
    let callee: &[u8] = &[0x48, 0x8d, 0x04, 0x18, 0xc3];
    let base = image(&[(0x1000, caller), (0x2000, callee)]);
    let (entry, end) = (base + 0x1000, base + 0x1008);

    let sites = CALLINL_SITES.load(Relaxed);
    let mut emu = fresh(true, end);
    assert_eq!(go(&mut emu, entry, end), (12, 2));
    assert!(
        CALLINL_SITES.load(Relaxed) > sites,
        "the call was not inlined"
    );
    vmmate_x86::jit::tc_finish();

    let mut emu = fresh(false, end);
    assert_eq!(go(&mut emu, entry, end), (12, 2));
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    assert_eq!(
        loaded & 0xffff_ffff,
        0,
        "switch off loaded a block: {refused:?}"
    );

    let sites = CALLINL_SITES.load(Relaxed);
    let mut emu = fresh(true, end);
    assert_eq!(go(&mut emu, entry, end), (12, 2));
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    assert!(
        loaded & 0xffff_ffff >= 1,
        "switch on again loaded nothing: {refused:?}"
    );
    assert_eq!(
        CALLINL_SITES.load(Relaxed),
        sites,
        "the loaded caller was translated again"
    );
    let _ = std::fs::remove_dir_all(&root);
}
