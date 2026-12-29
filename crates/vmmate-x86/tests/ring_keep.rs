//! RING-KEEP (`Config::ring_keep`): a run starts on the return ring the last
//! run left when the ring's top entry predicts the address the run starts at, as after a WoW64
//! system call, whose RET the host emulates (wowcpu.c BTCpuSimulate: EIP = [ESP], ESP += 4).
//! A loop calls two functions deep into a "system call" (an indirect CALL to a registered exit
//! address), and the host returns from it the same way; with the switch the two returns after
//! every exit hit the ring, without it both miss. After an invalidation, a context change (the
//! host resumes somewhere else) or a state that comes from another thread handle, the results
//! stay the interpreter's.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::sync::atomic::Ordering::SeqCst;
use vmmate_x86::jit::{self, Config, fault};
use vmmate_x86::testkit::{self, Snap, Window};
use vmmate_x86::{Emulator, Exit, Mode};

const ITERS: u64 = 1000;
/// The "system call": an exit address in the code region, past the snippet.
const BOP_OFF: u64 = 0x800;

fn levers(names: &str) -> Config {
    Config::default()
        .with_levers(names)
        .unwrap_or_else(|| panic!("unknown lever in {names}"))
}

/// ECX rounds of `call Lf`; Lf calls Ls and counts in EDX after it returns; Ls makes the system
/// call through EBX.
fn kernel(bits32: bool) -> Vec<u8> {
    let (dec, inc, call, code32) = if bits32 {
        ("dec %ecx", "inc %edx", "call *%ebx", ".code32\n")
    } else {
        ("dec %rcx", "inc %rdx", "call *%rbx", "")
    };
    let src = format!(
        "xor %edx,%edx; 1: call Lf; {dec}; jnz 1b; jmp 7f; Lf: call Ls; {inc}; ret; Ls: {call}; ret; 7: xor %eax,%eax"
    );
    testkit::assemble(&format!("{code32}_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble")
        .func("p")
        .to_vec()
}

/// What the host does at the system call: `Ret` returns as wowcpu.c does; `SkipFrame` resumes
/// one frame further out (Ls's caller, past Ls's RET), as a context load would.
#[derive(Clone, Copy, PartialEq)]
enum Host {
    Ret,
    SkipFrame,
}

struct Out {
    snap: Snap,
    probes: u64,
    kept: u64,
}

fn window(bits32: bool) -> Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

fn emulator(mode: Mode, mut cfg: Config, bits32: bool, end: u64) -> Emulator {
    cfg.bits32 = bits32;
    cfg.count_ind = true;
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(end);
    emu.add_exit(window(bits32).code + BOP_OFF);
    emu
}

/// Run the kernel to its end, the host serving each system call as `host` says; `between`
/// runs before each re-entry (given the emulator and the system call count) and may replace
/// the emulator.
fn run(
    mode: Mode,
    cfg: Config,
    bits32: bool,
    host: Host,
    mut between: impl FnMut(&mut Emulator, u64),
) -> Out {
    let w = window(bits32);
    let code = kernel(bits32);
    // SAFETY: the window is mapped read/write for the life of the process; testkit::lock
    // holders are its only users.
    unsafe {
        let c = std::slice::from_raw_parts_mut(w.code as *mut u8, 0x1000);
        c.fill(0xcc);
        c[..code.len()].copy_from_slice(&code);
        std::slice::from_raw_parts_mut(w.data as *mut u8, 0x10000).fill(0);
    }
    let end = w.code + code.len() as u64;
    let mut emu = emulator(mode, cfg, bits32, end);
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = ITERS;
    s.gpr[3] = w.code + BOP_OFF;
    s.gpr[4] = w.data + 0x8000;
    let mut cpu = Box::new(s.to_cpu(w.code));
    if bits32 {
        cpu.bits32 = 1;
    }
    let width = if bits32 { 4 } else { 8 };
    let p0 = jit::ic::STUB_PROBES.load(SeqCst);
    let k0 = jit::RING_KEPT.load(SeqCst);
    let mut calls = 0;
    loop {
        // SAFETY: the kernel's code and stack live in the window.
        match unsafe { emu.run(&mut cpu) } {
            Exit::Boundary(a) if a == end => break,
            Exit::Boundary(a) if a == w.code + BOP_OFF => {
                let skip = if host == Host::SkipFrame { width } else { 0 };
                let sp = cpu.gpr[4] + skip;
                // SAFETY: the guest stack, in the window's data region.
                let ret = unsafe {
                    if bits32 {
                        (sp as *const u32).read_unaligned() as u64
                    } else {
                        (sp as *const u64).read_unaligned()
                    }
                };
                cpu.rip = ret;
                cpu.gpr[4] = sp + width;
                calls += 1;
                between(&mut emu, calls);
            }
            e => panic!("unexpected exit {e:?}"),
        }
    }
    assert_eq!(calls, ITERS, "system calls");
    Out {
        snap: Snap::from_cpu(&cpu),
        probes: jit::ic::STUB_PROBES.load(SeqCst) - p0,
        kept: jit::RING_KEPT.load(SeqCst) - k0,
    }
}

fn same(want: &Out, got: &Out, what: &str) {
    let mut g = got.snap;
    g.mxcsr &= !testkit::NO_DE;
    let d = testkit::diff(&(want.snap, Vec::new()), &(g, Vec::new()), 0);
    assert!(d.is_empty(), "{what}: {d}");
}

const BASES: [&str; 3] = [
    "call_cont",
    "call_cont,dispatch2",
    "call_cont,dispatch2,ringfault",
];

fn ring_survives(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let want = run(
        Mode::Interp,
        Config::default(),
        bits32,
        Host::Ret,
        |_, _| {},
    );
    assert_eq!(want.snap.gpr[2], ITERS, "the kernel did nothing");
    for base in BASES {
        let off = run(Mode::Jit, levers(base), bits32, Host::Ret, |_, _| {});
        let on = run(
            Mode::Jit,
            levers(&format!("{base},ringkeep")),
            bits32,
            Host::Ret,
            |_, _| {},
        );
        same(&want, &off, &format!("[{base}] bits32 {bits32}"));
        same(&want, &on, &format!("[{base},ringkeep] bits32 {bits32}"));
        assert_eq!(
            off.kept, 0,
            "[{base}] bits32 {bits32}: kept without the switch"
        );
        assert_eq!(
            on.kept, ITERS,
            "[{base},ringkeep] bits32 {bits32}: every re-entry keeps the ring"
        );
        // the two returns after each system call: both miss on an empty ring, both hit on the
        // kept one (the rest, the indirect system call and translation exits, is the same).
        // Without dispatch2 the wrapping ring's cursor restarts at the same slot every run, so
        // the last run's entries there already predict these two returns: no fewer probes,
        // and none more
        let saved = if base.contains("dispatch2") {
            2 * ITERS
        } else {
            0
        };
        assert!(
            off.probes + 16 >= on.probes + saved,
            "[{base}] bits32 {bits32}: indirect-stub entries {} without, {} with the switch",
            off.probes,
            on.probes
        );
    }
}

#[test]
fn ring_survives_x64() {
    ring_survives(false);
}

#[test]
fn ring_survives_i386() {
    if testkit::skip_i386() {
        return;
    }
    ring_survives(true);
}

/// Translations dropped between runs (every 7th system call: the kernel's code invalidated):
/// the kept cursor's entries are emptied with the epoch change before any block runs, so the
/// returns miss and the results stay exact.
fn invalidate_resets(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let want = run(
        Mode::Interp,
        Config::default(),
        bits32,
        Host::Ret,
        |_, _| {},
    );
    let w = window(bits32);
    for base in BASES {
        let names = format!("{base},ringkeep");
        let clean = run(Mode::Jit, levers(&names), bits32, Host::Ret, |_, _| {});
        let got = run(Mode::Jit, levers(&names), bits32, Host::Ret, |emu, n| {
            if n % 7 == 0 {
                emu.invalidate(w.code, 0x100);
            }
        });
        same(
            &want,
            &got,
            &format!("[{names}] bits32 {bits32} invalidated"),
        );
        // each invalidation costs its two returns at least
        assert!(
            got.probes >= clean.probes + 2 * (ITERS / 7),
            "[{names}] bits32 {bits32}: {} indirect-stub entries invalidated, {} not",
            got.probes,
            clean.probes
        );
    }
}

#[test]
fn invalidate_resets_x64() {
    invalidate_resets(false);
}

#[test]
fn invalidate_resets_i386() {
    if testkit::skip_i386() {
        return;
    }
    invalidate_resets(true);
}

/// The host resumes the thread somewhere the ring does not predict (a context load, exception
/// dispatch, an APC): the run starts on the empty ring, as without the switch, and the results
/// stay exact.
fn context_change_resets(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let want = run(
        Mode::Interp,
        Config::default(),
        bits32,
        Host::SkipFrame,
        |_, _| {},
    );
    assert_eq!(want.snap.gpr[2], ITERS, "the kernel did nothing");
    for base in BASES {
        let names = format!("{base},ringkeep");
        let got = run(
            Mode::Jit,
            levers(&names),
            bits32,
            Host::SkipFrame,
            |_, _| {},
        );
        same(
            &want,
            &got,
            &format!("[{names}] bits32 {bits32} skip frame"),
        );
        assert_eq!(
            got.kept, 0,
            "[{names}] bits32 {bits32}: kept after a context change"
        );
    }
}

#[test]
fn context_change_resets_x64() {
    context_change_resets(false);
}

#[test]
fn context_change_resets_i386() {
    if testkit::skip_i386() {
        return;
    }
    context_change_resets(true);
}

/// A state that last ran on another thread handle (every 5th system call the thread goes on in
/// a new emulator, whose ring is another mapping): the cursor is not in the new ring, so that
/// run starts on its empty ring; the results stay exact.
fn foreign_cursor_resets(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let want = run(
        Mode::Interp,
        Config::default(),
        bits32,
        Host::Ret,
        |_, _| {},
    );
    let w = window(bits32);
    let end = w.code + kernel(bits32).len() as u64;
    for base in BASES {
        let names = format!("{base},ringkeep");
        let got = run(Mode::Jit, levers(&names), bits32, Host::Ret, |emu, n| {
            if n % 5 == 0 {
                *emu = emulator(Mode::Jit, levers(&names), bits32, end);
            }
        });
        same(
            &want,
            &got,
            &format!("[{names}] bits32 {bits32} new handle"),
        );
        assert_eq!(
            got.kept,
            ITERS - ITERS / 5,
            "[{names}] bits32 {bits32}: kept on every re-entry but each new handle's first"
        );
    }
}

#[test]
fn foreign_cursor_resets_x64() {
    foreign_cursor_resets(false);
}

#[test]
fn foreign_cursor_resets_i386() {
    if testkit::skip_i386() {
        return;
    }
    foreign_cursor_resets(true);
}
