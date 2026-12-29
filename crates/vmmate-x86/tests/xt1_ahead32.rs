//! Ahead-of-time translation of i386 image functions (x86-emulator.md 10.50,
//! `VMMATE_X86_AHEAD=1`): a PE32 image (no .pdata) at a low address, whose only starts are its
//! entry point and the trigger; the worker finds the chain heads the entry calls by following
//! its call targets, stages them, and the entry then runs with no translation on the guest
//! thread and the results a translation gives. Runs where the window below 4 GiB can be
//! mapped, on macOS in the signed runner. Its own test binary: the cache and the worker are
//! process-wide, and the cache's codegen key is fixed by the first Jit's width.

#[path = "xt1/common.rs"]
mod common;

use common::*;
use vmmate_x86::jit::{Config, ahead, exec};
use vmmate_x86::{CpuState, Emulator, Exit, Mode, testkit};

const G: usize = 8;
const N: usize = 256;
/// The image (64 KiB aligned) and the stack, in the low 4 GiB, where WoW64 guests live
/// (above testkit::window32()'s 0x3000_0000..0x3060_0000 range, which skip_i386 maps).
const LOW: u64 = 0x3100_0000;
const STACK: u64 = 0x3080_0000;
/// The entry: calls every chain head in turn and returns the sum of their results.
const ENTRY: u32 = 0x30000;

fn stack() -> u64 {
    static S: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *S.get_or_init(|| map_at(STACK, 0x10000))
}

fn emulator32(base: u64) -> Emulator {
    let mut e = Emulator::with_config(
        Mode::Jit,
        Config {
            bits32: true,
            ..Config::default()
        },
    );
    e.add_exit(base + EXIT as u64);
    e
}

/// Call the i386 function at `rva` with ecx = `ecx`; its eax.
fn call32(emu: &mut Emulator, base: u64, rva: u32, ecx: u64) -> u64 {
    let sp = stack() + 0x8000;
    // SAFETY: our own low stack mapping.
    unsafe { *(sp as *mut u32) = (base + EXIT as u64) as u32 };
    let mut cpu = CpuState::new();
    cpu.bits32 = 1;
    cpu.rip = base + rva as u64;
    cpu.gpr[1] = ecx;
    cpu.gpr[4] = sp;
    // SAFETY: code and stack are ours, below 4 GiB.
    let e = unsafe { emu.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(base + EXIT as u64));
    cpu.gpr[0] & 0xffff_ffff
}

/// The corpus (no unwind data) and the entry: push ebx; xor ebx, ebx; for each chain head:
/// call it, add ebx, eax; then mov eax, ebx; pop ebx; ret.
fn funs() -> Vec<Fun> {
    let mut f: Vec<Fun> = corpus(N, G)
        .into_iter()
        .map(|f| Fun {
            unwind: Unwind::None,
            ..f
        })
        .collect();
    let mut c = vec![0x53, 0x31, 0xdb];
    for h in (0..N).step_by(G) {
        let at = ENTRY + c.len() as u32;
        c.push(0xe8);
        c.extend((head_rva(h) as i32 - (at + 5) as i32).to_le_bytes());
        c.extend([0x01, 0xc3]);
    }
    c.extend([0x89, 0xd8, 0x5b, 0xc3]);
    f.push(Fun {
        rva: ENTRY,
        code: c,
        unwind: Unwind::None,
    });
    f
}

fn want() -> u64 {
    (0..N)
        .step_by(G)
        .map(|h| expect(h, G))
        .fold(0u64, |s, v| (s + v) & 0xffff_ffff)
}

#[test]
fn i386_functions_found_by_descent_run_with_their_results() {
    if testkit::skip_i386() {
        return;
    }
    let _s = serial();
    setup("1");
    fresh(true, false);
    let base = image_with(0x5eed_0301, &funs(), &[], ENTRY, true, &[], Some(LOW));
    let mut emu = emulator32(base);
    assert_eq!(call32(&mut emu, base, TRIGGER, 0), 1);
    assert!(ahead::test_idle(std::time::Duration::from_secs(300)));
    let (staged, ..) = ahead::test_counts();
    let (found, _) = ahead::test_found();
    // every chain head lies below the entry, outside its range: found by following its calls
    assert!(
        found >= (N / G) as u64,
        "found {found}: {}",
        ahead::test_summary()
    );
    // four blocks per calling function, one per chain end
    assert!(
        staged >= (N / G * (4 * (G - 1) + 1)) as u64,
        "staged {staged}: {}",
        ahead::test_summary()
    );
    let before = emu.jit_stats().expect("a JIT").compiled;
    assert_eq!(call32(&mut emu, base, ENTRY, 1), want());
    assert_eq!(
        emu.jit_stats().expect("a JIT").compiled - before,
        0,
        "every block was staged: {}",
        ahead::test_summary()
    );
    let (_, used, ..) = ahead::test_counts();
    assert!(used >= staged * 9 / 10, "used {used} of {staged}");
}

/// A `call esi` block is not staged (a guest translation predicts its target from the
/// registers); the rest of its function is.
#[test]
fn i386_register_calls_are_left_to_the_guest() {
    if testkit::skip_i386() {
        return;
    }
    let _s = serial();
    setup("1");
    fresh(true, false);
    // entry: mov esi, head 0; call esi; ret
    let mut c = vec![0xbe];
    c.extend(((LOW + 0x10_0000) as u32 + head_rva(0)).to_le_bytes());
    let mut f: Vec<Fun> = corpus(G, G)
        .into_iter()
        .map(|f| Fun {
            unwind: Unwind::None,
            ..f
        })
        .collect();
    c.extend([0xff, 0xd6, 0xc3]);
    f.push(Fun {
        rva: ENTRY,
        code: c,
        unwind: Unwind::None,
    });
    let base = image_with(
        0x5eed_0302,
        &f,
        &[],
        ENTRY,
        true,
        &[],
        Some(LOW + 0x10_0000),
    );
    let mut emu = emulator32(base);
    assert_eq!(call32(&mut emu, base, TRIGGER, 0), 1);
    assert!(ahead::test_idle(std::time::Duration::from_secs(300)));
    assert!(
        !ahead::test_staged(base + ENTRY as u64),
        "{}",
        ahead::test_summary()
    );
    // (the call's continuation is)
    assert!(
        ahead::test_staged(base + ENTRY as u64 + 7),
        "{}",
        ahead::test_summary()
    );
    assert_eq!(call32(&mut emu, base, ENTRY, 1), expect(0, G));
}

#[test]
fn i386_switch_off_stages_nothing() {
    if testkit::skip_i386() {
        return;
    }
    let _s = serial();
    setup("1");
    fresh(false, false);
    let base = image_with(
        0x5eed_0303,
        &funs(),
        &[],
        ENTRY,
        true,
        &[],
        Some(LOW + 0x20_0000),
    );
    let mut emu = emulator32(base);
    assert_eq!(call32(&mut emu, base, TRIGGER, 0), 1);
    assert!(ahead::test_idle(std::time::Duration::from_secs(10)));
    assert_eq!(ahead::test_counts().0, 0);
    assert_eq!(call32(&mut emu, base, ENTRY, 1), want());
}

/// Starts from base relocations, staged and run: a vtable in .rdata naming every chain head and
/// a switch function, and the switch's jump table in .text (its cases are starts; the table
/// itself, which the switch's instruction relocates, is not). Nothing is translated on the guest
/// thread afterwards.
#[test]
fn i386_relocation_starts_run_with_their_results() {
    if testkit::skip_i386() {
        return;
    }
    let _s = serial();
    setup("1");
    fresh(true, false);
    const SW: u32 = 0x20000;
    const CASES: u32 = 0x20100;
    const TABLE: u32 = 0x20800;
    let mut f: Vec<Fun> = corpus(N, G)
        .into_iter()
        .map(|f| Fun {
            unwind: Unwind::None,
            ..f
        })
        .collect();
    // jmp dword [ecx*4 + TABLE] (the table's address relocated at SW + 3)
    let base_at = LOW + 0x30_0000;
    let mut sw = vec![0xff, 0x24, 0x8d];
    sw.extend(((base_at as u32) + TABLE).to_le_bytes());
    f.push(Fun {
        rva: SW,
        code: sw,
        unwind: Unwind::None,
    });
    for k in 0..4u32 {
        let mut c = vec![0xb8];
        c.extend((0x700 + k).to_le_bytes());
        c.push(0xc3);
        f.push(Fun {
            rva: CASES + 16 * k,
            code: c,
            unwind: Unwind::None,
        });
    }
    let vt = RDATA + 0x1000;
    let mut relocs: Vec<(u32, u32)> = (0..N / G)
        .map(|k| (vt + 4 * k as u32, head_rva(k * G)))
        .collect();
    relocs.push((vt + 4 * (N / G) as u32, SW));
    relocs.push((SW + 3, TABLE));
    relocs.extend((0..4u32).map(|k| (TABLE + 4 * k, CASES + 16 * k)));
    let base = image_with(0x5eed_0304, &f, &[], 0, true, &relocs, Some(base_at));
    assert_eq!(base, base_at);
    let mut emu = emulator32(base);
    assert_eq!(call32(&mut emu, base, TRIGGER, 0), 1);
    assert!(ahead::test_idle(std::time::Duration::from_secs(300)));
    // the table is not a start; its cases are
    assert!(!ahead::test_staged(base + TABLE as u64));
    assert!(
        ahead::test_staged(base + CASES as u64),
        "{}",
        ahead::test_summary()
    );
    let before = emu.jit_stats().expect("a JIT").compiled;
    for h in (0..N).step_by(G) {
        assert_eq!(call32(&mut emu, base, head_rva(h), 1), expect(h, G));
    }
    for k in 0..4u64 {
        assert_eq!(call32(&mut emu, base, SW, k), 0x700 + k);
    }
    assert_eq!(
        emu.jit_stats().expect("a JIT").compiled - before,
        0,
        "every block was staged: {}",
        ahead::test_summary()
    );
}

/// With execute checks on, i386 staged blocks are not published by eager batches before their
/// pages are verified, and the guest's misses verify and use them (10.49's rule, for i386).
#[test]
fn i386_with_execute_checks_staged_blocks_verify_their_pages() {
    if testkit::skip_i386() {
        return;
    }
    let _s = serial();
    setup("1");
    fresh(true, true);
    let base = image_with(
        0x5eed_0305,
        &funs(),
        &[],
        ENTRY,
        true,
        &[],
        Some(LOW + 0x40_0000),
    );
    exec::test_set_enabled(true);
    let mut emu = emulator32(base);
    exec::allow(base + TRIGGER as u64);
    assert_eq!(call32(&mut emu, base, TRIGGER, 0), 1);
    assert!(ahead::test_idle(std::time::Duration::from_secs(300)));
    let (staged, used, eager, ..) = ahead::test_counts();
    assert!(staged > 0, "{}", ahead::test_summary());
    // (eager batches may publish the entry's own blocks: they share the trigger's verified
    // page; nothing on the chains' pages, which no guest ran)
    assert_eq!(used, eager, "{}", ahead::test_summary());
    for h in (0..N).step_by(G) {
        assert!(
            ahead::test_staged(base + head_rva(h) as u64),
            "head {h}: {}",
            ahead::test_summary()
        );
    }
    assert!(!exec::verified(base + TEXT as u64 + 0x1000));
    let before = emu.jit_stats().expect("a JIT").compiled;
    assert_eq!(call32(&mut emu, base, ENTRY, 1), want());
    assert!(exec::verified(base + TEXT as u64 + 0x1000));
    exec::test_set_enabled(false);
    // (open, x86-emulator.md 10.50: the three call continuations whose callee starts a new page
    // read that page for the call's flag liveness; under execute checks the guest loads them
    // before the callee's page is verified, the record waits (Pages) and the guest translates
    // them: 3 of the 961 here)
    let compiled = emu.jit_stats().expect("a JIT").compiled - before;
    let (_, used, ..) = ahead::test_counts();
    assert!(
        compiled * 100 <= used,
        "compiled {compiled}: {}",
        ahead::test_summary()
    );
}
