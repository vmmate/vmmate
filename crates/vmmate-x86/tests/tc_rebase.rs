//! Translations that survive ASLR (docs/designs/x86-tso-cache.md): blocks saved while an image
//! was mapped at one base load in a later process that maps the same image at another base,
//! with their rip-derived addresses (RIP-relative operands, return addresses, exits) moved
//! there. A block whose bytes hold an absolute address the loader relocated (a fixup) differs
//! at the other base and is refused there (translated), and still loads at its own base. Its
//! own test binary: the cache mode is process-wide (`VMMATE_X86_TC`).

use vmmate_x86::jit::{Config, smc};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const SIZE: u64 = 0x20000;

/// A fake PE32+ image at a fresh 64 KiB boundary, its ImageBase field set to where it is (as
/// the loader does), `fix` applied: (rva, value - base) written as base-relative 64-bit fixups.
fn image(code: &[(u64, &[u8])], fix: &[(u64, u64)]) -> u64 {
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
        std::ptr::write_bytes(p.add(0x1000), 0xcc, 0x8000);
        *p = b'M';
        *p.add(1) = b'Z';
        *(p.add(60) as *mut u32) = 0x80;
        let pe = p.add(0x80);
        pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
        *(pe.add(8) as *mut u32) = 0x5eed_0002;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = SIZE as u32;
        for (rva, bytes) in code {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(*rva as usize), bytes.len());
        }
        for &(rva, off) in fix {
            (p.add(rva as usize) as *mut u64).write_unaligned(base + off);
        }
        // data the RIP-relative load reads
        *(p.add(0xa000) as *mut u32) = 30;
    }
    assert_eq!(
        // SAFETY: our own mapping.
        unsafe { libc::mprotect(base as *mut libc::c_void, SIZE as usize, libc::PROT_READ) },
        0
    );
    base
}

/// Run from `rip` to the exit at `exit` (rax back).
fn run(emu: &mut Emulator, rip: u64, exit: u64, stack: &mut [u64]) -> u64 {
    emu.add_exit(exit);
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 4);
    // SAFETY: code and stack are ours.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(exit));
    cpu.gpr[0]
}

fn fresh(exits: &[u64]) -> Emulator {
    vmmate_x86::jit::tc_test_reset();
    let mut e = Emulator::with_config(Mode::Jit, Config::default());
    for &x in exits {
        e.add_exit(x);
    }
    e
}

#[test]
fn blocks_load_at_another_base() {
    let root = std::env::temp_dir().join(format!("vmm-tcrebase-{}", std::process::id()));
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
    vmmate_x86::jit::fault::install();
    // 0x1000: mov eax, 7; add eax, 5 (then the exit at 0x1008)
    let plain: &[u8] = &[0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];
    // 0x2000: call 0x3000; add eax, [rip + 0x7ff3] (0xa000's 30); then the exit at 0x200b
    //   (e8 rel32 = 0xffb, next = 0x2005; 03 05 disp32: next 0x200b + 0x7ff5 = 0xa000)
    // 0x3000: mov eax, 12; ret
    let call: &[u8] = &[0xe8, 0xfb, 0x0f, 0, 0, 0x03, 0x05, 0xf5, 0x7f, 0, 0];
    let callee: &[u8] = &[0xb8, 12, 0, 0, 0, 0xc3];
    // 0x4000: movabs rax, <base + 0xa000> (a relocated fixup at 0x4002); mov eax, [rax];
    // then the exit at 0x400c
    let fixup: &[u8] = &[0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0x8b, 0x00];
    let code = [
        (0x1000, plain),
        (0x2000, call),
        (0x3000, callee),
        (0x4000, fixup),
    ];
    let fix = [(0x4002, 0xa000)];
    let mut stack = vec![0u64; 512];
    let exits = |b: u64| [b + 0x1008, b + 0x200b, b + 0x400c];
    let all = |emu: &mut Emulator, b: u64, stack: &mut Vec<u64>| {
        assert_eq!(run(emu, b + 0x1000, b + 0x1008, stack), 12);
        assert_eq!(run(emu, b + 0x2000, b + 0x200b, stack), 42);
        assert_eq!(run(emu, b + 0x4000, b + 0x400c, stack), 30);
    };

    let a = image(&code, &fix);
    let mut emu = fresh(&exits(a));
    all(&mut emu, a, &mut stack);
    vmmate_x86::jit::tc_finish();
    let name = vmmate_x86::jit::tc_test_file_name(a).expect("image");

    // the same image at another base: one file for both (named without the base)
    let b = image(&code, &fix);
    assert_ne!(a, b);
    assert_eq!(vmmate_x86::jit::tc_test_file_name(b).as_ref(), Some(&name));
    let mut emu = fresh(&exits(b));
    all(&mut emu, b, &mut stack);
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    // plain, the call block, its callee and the call's continuation load at the new base
    // (and run right: 42 needs the moved return address and RIP-relative operand); the
    // fixup block's bytes differ there: refused for its bytes, translated (and right: 30)
    assert_eq!(loaded & 0xffff_ffff, 4, "refused: {refused:?}");
    assert_eq!(
        refused[3], 1,
        "the fixup block refused for its bytes: {refused:?}"
    );
    vmmate_x86::jit::tc_finish();

    // back at the first base everything loads, the fixup block too
    let mut emu = fresh(&exits(a));
    all(&mut emu, a, &mut stack);
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    // (the counters are per process: cumulative here)
    assert_eq!(loaded & 0xffff_ffff, 4 + 5, "refused: {refused:?}");
    assert_eq!(
        refused.iter().sum::<u64>(),
        1,
        "nothing refused now: {refused:?}"
    );

    // a code change at the new base is still caught by the byte check
    let c = image(
        &[
            (0x1000, &[0xb8, 8, 0, 0, 0, 0x83, 0xc0, 5]),
            (0x2000, call),
            (0x3000, callee),
            (0x4000, fixup),
        ],
        &fix,
    );
    let mut emu = fresh(&exits(c));
    assert_eq!(run(&mut emu, c + 0x1000, c + 0x1008, &mut stack), 13);
    let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
    assert_eq!(loaded & 0xffff_ffff, 9);
    assert_eq!(refused[3], 2, "{refused:?}");
    let _ = std::fs::remove_dir_all(&root);
}
