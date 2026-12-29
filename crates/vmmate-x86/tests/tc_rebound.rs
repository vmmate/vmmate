//! Blocks that cannot move between image bases (docs/designs/x86-tso-cache.md 6.4): a base-bound
//! block (an exit outside the image) and a block whose bytes hold a relocated absolute address
//! (refused at another base for its bytes) are saved by every base that translates them, so the
//! second start at a new base loads them instead of translating them again. Its own test binary:
//! the cache mode is process-wide (`VMMATE_X86_TC`).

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
fn base_bound_blocks_cached_per_base() {
    let root = std::env::temp_dir().join(format!("vmm-tcrebound-{}", std::process::id()));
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
    // 0x1000: mov eax, 7; add eax, 5 (then the exit at 0x1008): position-independent
    let plain: &[u8] = &[0xb8, 7, 0, 0, 0, 0x83, 0xc0, 5];
    // 0x4000: movabs rax, <base + 0xa000> (a relocated fixup at 0x4002); mov eax, [rax];
    // then the exit at 0x400c
    let fixup: &[u8] = &[0x48, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0x8b, 0x00];
    // 0x5000: mov eax, 3; jmp rva 0x30000 (past the image's end: an exit there): base-bound
    //   (e9 rel32 = 0x30000 - 0x500a)
    let bound: &[u8] = &[0xb8, 3, 0, 0, 0, 0xe9, 0xf6, 0xaf, 0x02, 0x00];
    let code = [(0x1000, plain), (0x4000, fixup), (0x5000, bound)];
    let fix = [(0x4002, 0xa000)];
    let mut stack = vec![0u64; 512];
    let exits = |b: u64| [b + 0x1008, b + 0x400c, b + 0x30000];
    let all = |emu: &mut Emulator, b: u64, stack: &mut Vec<u64>| {
        assert_eq!(run(emu, b + 0x1000, b + 0x1008, stack), 12);
        assert_eq!(run(emu, b + 0x4000, b + 0x400c, stack), 30);
        assert_eq!(run(emu, b + 0x5000, b + 0x30000, stack), 3);
    };
    let counts = || {
        let (loaded, refused, _, _) = vmmate_x86::jit::tc_test_counts();
        (loaded & 0xffff_ffff, refused.iter().sum::<u64>())
    };

    let a = image(&code, &fix);
    let b = image(&code, &fix);
    assert_ne!(a, b);
    // base A: all three translated and saved
    let mut emu = fresh(&exits(a));
    all(&mut emu, a, &mut stack);
    assert_eq!(counts().0, 0);
    vmmate_x86::jit::tc_finish();

    // base B, first start: plain loads (moved); the fixup block is refused for its bytes and the
    // base-bound one is A's: both translated here, and saved for B
    let (l0, r0) = counts();
    let mut emu = fresh(&exits(b));
    all(&mut emu, b, &mut stack);
    let (l1, r1) = counts();
    assert_eq!(
        l1 - l0,
        1,
        "only the position-independent block loads at B the first time"
    );
    vmmate_x86::jit::tc_finish();

    // base B, second start: every block loads, nothing is translated or refused
    let mut emu = fresh(&exits(b));
    all(&mut emu, b, &mut stack);
    let (l2, r2) = counts();
    assert_eq!(
        l2 - l1,
        3,
        "the second start at B translates 0 of its blocks (refused {})",
        r2 - r1
    );
    assert_eq!(r2, r1, "nothing refused at B's second start");
    vmmate_x86::jit::tc_finish();

    // back at A: A's records still load (B's did not replace them)
    let mut emu = fresh(&exits(a));
    all(&mut emu, a, &mut stack);
    let (l3, r3) = counts();
    assert_eq!(l3 - l2, 3);
    assert_eq!(r3, r2);
    vmmate_x86::jit::tc_finish();
    let _ = r0;
    let _ = std::fs::remove_dir_all(&root);
}
