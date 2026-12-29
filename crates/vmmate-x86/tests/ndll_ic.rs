//! Polymorphic i386 NDLL direct-call learning via the mismatch-path IC (`direct_native`,
//! `ic_calls`, `ic_callinl`): guarded second native target, fallback cap, unbind/SMC invalidation,
//! and flag/carrier preservation. Needs the i386 window (`testkit::window32`).
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use vmmate_x86::jit::native::{Intrinsic, NativeBind, WINDOW_PRE};
use vmmate_x86::jit::{Config, SharedJit, fault, ic};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

const F1_OFF: usize = 0x200;
const F2_OFF: usize = 0x300;
const F3_OFF: usize = 0x400;

const DECOY_F1: u32 = 0x1111_1111;
const DECOY_F2: u32 = 0x2222_2222;
const RET_F3: u32 = 0x3333_3333;
const PATCHED_F1: u32 = 0x5555_5555;
const PATCHED_F2: u32 = 0x4444_4444;

const STR_B_OFF: usize = 0x100;
const STR_A_OFF: usize = 0x120;
const TARGETS_OFF: usize = 0x400;
const OUT_OFF: usize = 0x800;
const STACK_OFF: usize = 0x8000;

/// Tight loop calling through `call *(%ebx)` with cdecl args `(s_b, s_a, 0)` already on stack.
const LOOP_MEM_SRC: &str = ".code32\n_p:\n1:\ncall *(%ebx)\nmov %eax,(%edi)\nadd $4,%ebx\n\
    add $4,%edi\ndec %ecx\njnz 1b\nnop\n_e:\n";

/// Tight loop calling through `call *%eax` loaded from `(%ebx)`.
const LOOP_REG_SRC: &str = ".code32\n_p:\n1:\nmov (%ebx),%eax\ncall *%eax\nmov %eax,(%edi)\n\
    add $4,%ebx\nadd $4,%edi\ndec %ecx\njnz 1b\nnop\n_e:\n";

/// Same as `LOOP_MEM_SRC` with a flag producer (`cmp $2, %eax` on `1` -> CF|PF|AF|SF = 0x095)
/// right before `call *(%ebx)` to verify guard compares preserve guest flags and NZCV carrier.
const LOOP_FLAGS_SRC: &str = ".code32\n_p:\n1:\nmov $1,%eax\ncmp $2,%eax\ncall *(%ebx)\n\
    mov %eax,(%edi)\nadd $4,%ebx\nadd $4,%edi\ndec %ecx\njnz 1b\nnop\n_e:\n";

/// Same as `LOOP_FLAGS_SRC` with an x87 op before the call (`fld1; fadd %st(0),%st; fstp %st(0)`)
/// so an x87 zone stays open across `call *(%ebx)` when `direct_continue = true, call_cont = false`.
const LOOP_X87_DECLINE_SRC: &str = ".code32\n_p:\n1:\nfld1\nfadd %st(0),%st\nfstp %st(0)\n\
    mov $1,%eax\ncmp $2,%eax\ncall *(%ebx)\nmov %eax,(%edi)\nadd $4,%ebx\n\
    add $4,%edi\ndec %ecx\njnz 1b\nnop\n_e:\n";

#[derive(Clone, Copy, Debug)]
struct IndCounts {
    ring_pushes: u64,
    ring_pops: u64,
    hits: u64,
    probes: u64,
    stub_probes: u64,
}

impl IndCounts {
    fn snap() -> Self {
        Self {
            ring_pushes: ic::RING_PUSHES.load(Relaxed),
            ring_pops: ic::RING_POPS.load(Relaxed),
            hits: ic::HITS.load(Relaxed),
            probes: ic::PROBES.load(Relaxed),
            stub_probes: ic::STUB_PROBES.load(Relaxed),
        }
    }

    fn delta(&self) -> Self {
        let now = Self::snap();
        Self {
            ring_pushes: now.ring_pushes - self.ring_pushes,
            ring_pops: now.ring_pops - self.ring_pops,
            hits: now.hits - self.hits,
            probes: now.probes - self.probes,
            stub_probes: now.stub_probes - self.stub_probes,
        }
    }
}

fn write_mov_eax_ret(mem: &mut [u8], off: usize, imm: u32) {
    let b = imm.to_le_bytes();
    mem[off..off + 6].copy_from_slice(&[0xb8, b[0], b[1], b[2], b[3], 0xc3]);
}

fn bind_at(mem: &[u8], off: usize, intrinsic: Intrinsic) -> NativeBind {
    let lo = off - WINDOW_PRE as usize;
    let head = u128::from_le_bytes(mem[lo..lo + 16].try_into().unwrap());
    NativeBind {
        f: None,
        ctx: 0,
        intrinsic,
        leaf: false,
        head,
        keep: u128::MAX,
        aux: 0,
        thunk: 0,
        thunk_expect: 0,
        stable_id: 0,
    }
}

fn setup_code(w: &testkit::Window, src: &str, f3_flags: bool) -> (u64, u64, u32, u32, u32) {
    let code = testkit::assemble(src).expect("assemble").func("p").to_vec();
    assert!(code.len() < F1_OFF - 16);
    // SAFETY: `testkit::window32()` is mapped RW for the life of the process and serialized by
    // `testkit::lock()`.
    let mem = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, 0x1000) };
    mem.fill(0xcc);
    mem[..code.len()].copy_from_slice(&code);
    // Decoy x86 bodies: only the T0 native intrinsics return 1 (`strcmp("hello","a")`) and 5
    // (`strlen("hello")`).
    write_mov_eax_ret(mem, F1_OFF, DECOY_F1);
    write_mov_eax_ret(mem, F2_OFF, DECOY_F2);
    if f3_flags {
        // `pushf; pop %eax; ret`
        mem[F3_OFF..F3_OFF + 3].copy_from_slice(&[0x9c, 0x58, 0xc3]);
    } else {
        write_mov_eax_ret(mem, F3_OFF, RET_F3);
    }
    let entry = w.code;
    let end = w.code + code.len() as u64;
    let f1 = (w.code + F1_OFF as u64) as u32;
    let f2 = (w.code + F2_OFF as u64) as u32;
    let f3 = (w.code + F3_OFF as u64) as u32;
    (entry, end, f1, f2, f3)
}

fn run_targets(
    emu: &mut Emulator,
    w: &testkit::Window,
    entry: u64,
    end: u64,
    targets: &[u32],
) -> Vec<u32> {
    run_targets_ex(emu, w, entry, end, targets, 0, 0x1f80)
}

fn run_targets_ex(
    emu: &mut Emulator,
    w: &testkit::Window,
    entry: u64,
    end: u64,
    targets: &[u32],
    arg2: u32,
    mxcsr: u32,
) -> Vec<u32> {
    assert!(targets.len() <= 128);
    // SAFETY: `w.data` is mapped RW and owned under `testkit::lock()`.
    let data = unsafe { std::slice::from_raw_parts_mut(w.data as *mut u8, 0x10000) };
    data[STR_B_OFF..STR_B_OFF + 6].copy_from_slice(b"hello\0");
    data[STR_A_OFF..STR_A_OFF + 2].copy_from_slice(b"a\0");
    for (idx, &t) in targets.iter().enumerate() {
        let off = TARGETS_OFF + idx * 4;
        data[off..off + 4].copy_from_slice(&t.to_le_bytes());
    }
    data[OUT_OFF..OUT_OFF + targets.len() * 4].fill(0);
    // cdecl arguments on stack: [esp+0] = "hello", [esp+4] = "a", [esp+8] = arg2.
    let s_b = (w.data + STR_B_OFF as u64) as u32;
    let s_a = (w.data + STR_A_OFF as u64) as u32;
    data[STACK_OFF..STACK_OFF + 4].copy_from_slice(&s_b.to_le_bytes());
    data[STACK_OFF + 4..STACK_OFF + 8].copy_from_slice(&s_a.to_le_bytes());
    data[STACK_OFF + 8..STACK_OFF + 12].copy_from_slice(&arg2.to_le_bytes());

    let esp = w.data + STACK_OFF as u64;
    let mut cpu = CpuState::new();
    cpu.bits32 = 1;
    cpu.rip = entry;
    cpu.gpr[4] = esp;
    cpu.gpr[3] = w.data + TARGETS_OFF as u64; // EBX = target pointer array
    cpu.gpr[7] = w.data + OUT_OFF as u64; // EDI = result array
    cpu.gpr[1] = targets.len() as u64; // ECX = iteration count
    cpu.mxcsr = mxcsr;
    // SAFETY: code, stack, and data all live inside `testkit::window32()`.
    let exit = unsafe { emu.run(&mut cpu) };
    assert_eq!(exit, Exit::Boundary(end));
    assert_eq!(
        cpu.gpr[4] & 0xffff_ffff,
        esp,
        "stack pointer drifted across indirect calls"
    );

    (0..targets.len())
        .map(|idx| {
            let off = OUT_OFF + idx * 4;
            u32::from_le_bytes(data[off..off + 4].try_into().unwrap())
        })
        .collect()
}

fn ic_cfg(direct_continue: bool, call_cont: bool, nzcv_carrier: bool) -> Config {
    Config {
        bits32: true,
        direct_native: true,
        direct_continue,
        link: true,
        ic_calls: true,
        ic_callinl: true,
        ic_miss_trim: call_cont,
        call_cont,
        nzcv_carrier,
        count_ind: true,
        unit_cap: 0,
        tier2: 0,
        ..Config::default()
    }
}

fn host_of(emu: &Emulator, rip: u64) -> Option<usize> {
    emu.jit_block_hosts()
        .into_iter()
        .find(|&(g, _, _)| g == rip)
        .map(|(_, h, _)| h)
}

#[test]
fn polymorphic_call_mem_learns_second_native_and_keeps_fallback() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let (entry, end, f1, f2, f3) = setup_code(&w, LOOP_MEM_SRC, false);
    // SAFETY: `w.code` is mapped readable under `testkit::lock()`.
    let mem = unsafe { std::slice::from_raw_parts(w.code as *const u8, 0x1000) };
    let nb1 = bind_at(mem, F1_OFF, Intrinsic::Strcmp);
    let nb2 = bind_at(mem, F2_OFF, Intrinsic::Strlen);

    let mut emu = Emulator::with_config(Mode::Jit, ic_cfg(true, true, false));
    emu.add_exit(end);
    assert!(emu.bind_native(u64::from(f1), nb1));
    assert!(emu.bind_native(u64::from(f2), nb2));

    // Phase 1: first call predicts `f1`, then two calls to `f2` compile `f2` and fill the
    // mismatch-path IC, triggering one-shot promotion to two guarded direct native arms.
    let warm = run_targets(&mut emu, &w, entry, end, &[f1, f2, f2, f1, f2]);
    assert_eq!(warm, vec![1, 5, 5, 1, 5]);
    assert!(
        emu.jit_stats().unwrap().ic_fills >= 1,
        "expected mismatch-path IC fill on second native target"
    );
    let promoted_host = host_of(&emu, entry).expect("caller block must be live");

    // Phase 2: 64 alternating calls to `f1` and `f2` must stay 100% on the direct native fast
    // path (0 ring pushes/pops, 0 IC hits, 0 table probes, 0 locked dispatches).
    let mut alt = Vec::with_capacity(64);
    let mut want = Vec::with_capacity(64);
    for k in 0..64 {
        if k % 2 == 0 {
            alt.push(f1);
            want.push(1);
        } else {
            alt.push(f2);
            want.push(5);
        }
    }
    let ind0 = IndCounts::snap();
    let disp0 = emu.jit_stats().unwrap().dispatches;
    let got = run_targets(&mut emu, &w, entry, end, &alt);
    let d = ind0.delta();
    let disp = emu.jit_stats().unwrap().dispatches - disp0;
    assert_eq!(got, want, "both bound targets must run native, not decoys");
    assert_eq!(
        d.ring_pushes, 0,
        "expected 0 ring pushes on 2-target fast path"
    );
    assert_eq!(d.ring_pops, 0, "expected 0 ring pops on 2-target fast path");
    assert_eq!(d.hits, 0, "expected 0 IC hits on 2-target fast path");
    assert_eq!(d.probes, 0, "expected 0 table probes on 2-target fast path");
    assert_eq!(
        d.stub_probes, 0,
        "expected 0 stub probes on 2-target fast path"
    );
    assert_eq!(disp, 0, "expected 0 locked dispatches on warm caller run");

    // Phase 3: a third target `f3` uses the ordinary fallback without triggering a second
    // recompile (one-recompile cap), and `f1`/`f2` keep hitting the direct fast path after it.
    let ind1 = IndCounts::snap();
    let mix = run_targets(&mut emu, &w, entry, end, &[f1, f3, f2, f3, f1, f2, f3, f3]);
    assert_eq!(mix, vec![1, RET_F3, 5, RET_F3, 1, 5, RET_F3, RET_F3]);
    assert!(
        ind1.delta().ring_pushes >= 4,
        "third target must execute through the ordinary fallback"
    );
    assert_eq!(
        host_of(&emu, entry),
        Some(promoted_host),
        "third target must not trigger a second recompile"
    );

    let ind2 = IndCounts::snap();
    let after = run_targets(&mut emu, &w, entry, end, &[f1, f2, f1, f2, f1, f2]);
    assert_eq!(after, vec![1, 5, 1, 5, 1, 5]);
    assert_eq!(
        ind2.delta().ring_pushes,
        0,
        "f1 and f2 must stay on the direct fast path after third-target fallback"
    );
}

#[test]
fn polymorphic_call_reg_promotes_from_unpredicted_initial_compile() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let (entry, end, f1, _f2, f3) = setup_code(&w, LOOP_REG_SRC, false);
    // SAFETY: `w.code` is mapped readable under `testkit::lock()`.
    let mem = unsafe { std::slice::from_raw_parts(w.code as *const u8, 0x1000) };
    let nb1 = bind_at(mem, F1_OFF, Intrinsic::Strcmp);

    let mut emu = Emulator::with_config(Mode::Jit, ic_cfg(true, true, false));
    emu.add_exit(end);
    assert!(emu.bind_native(u64::from(f1), nb1));

    // On entry `eax` is 0 (not bound) and call 0 goes to unbound `f3`, so the initial block is a
    // plain `Op::CallInd` IC rather than `direct_call_body`. Subsequent calls to bound `f1` fill
    // that IC and promote the site to a guarded direct native call without needing `pred_gpr`.
    let warm = run_targets(&mut emu, &w, entry, end, &[f3, f1, f1, f1]);
    assert_eq!(warm, vec![RET_F3, 1, 1, 1]);
    assert!(emu.jit_stats().unwrap().ic_fills >= 1);

    let ind0 = IndCounts::snap();
    let fast = run_targets(&mut emu, &w, entry, end, &[f1; 16]);
    let d = ind0.delta();
    assert_eq!(fast, vec![1; 16]);
    assert_eq!(
        d.ring_pushes, 0,
        "promoted call reg must hit direct fast path"
    );
    assert_eq!(d.hits, 0);
    assert_eq!(d.probes, 0);

    // Unbound `f3` still executes via the fallback.
    let fb = run_targets(&mut emu, &w, entry, end, &[f3, f1, f3]);
    assert_eq!(fb, vec![RET_F3, 1, RET_F3]);
}

#[test]
fn polymorphic_unbind_and_smc_invalidate_both_targets() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let (entry, end, f1, f2, _f3) = setup_code(&w, LOOP_MEM_SRC, false);
    // SAFETY: `w.code` is mapped readable under `testkit::lock()`.
    let mem = unsafe { std::slice::from_raw_parts(w.code as *const u8, 0x1000) };
    let nb1 = bind_at(mem, F1_OFF, Intrinsic::Strcmp);
    let nb2 = bind_at(mem, F2_OFF, Intrinsic::Strlen);

    let mut emu = Emulator::with_config(Mode::Jit, ic_cfg(true, true, false));
    emu.add_exit(end);
    assert!(emu.bind_native(u64::from(f1), nb1));
    assert!(emu.bind_native(u64::from(f2), nb2));

    assert_eq!(
        run_targets(&mut emu, &w, entry, end, &[f1, f2, f2, f1, f2]),
        vec![1, 5, 5, 1, 5]
    );
    let ind0 = IndCounts::snap();
    assert_eq!(
        run_targets(&mut emu, &w, entry, end, &[f1, f2, f1, f2]),
        vec![1, 5, 1, 5]
    );
    assert_eq!(ind0.delta().ring_pushes, 0);

    // 1. Unbinding the learned second target drops the caller block so `f2` runs its x86 body.
    emu.unbind_native(u64::from(f2));
    assert_eq!(
        host_of(&emu, entry),
        None,
        "unbinding learned second target must drop caller block"
    );
    assert_eq!(
        run_targets(&mut emu, &w, entry, end, &[f1, f2, f1, f2]),
        vec![1, DECOY_F2, 1, DECOY_F2]
    );

    // 2. Rebinding `f2` invalidates `f2`'s translation and restores native execution even when
    // the caller's mismatch-path IC already filled with unbound `f2` (`cur != EMPTY`).
    assert!(emu.bind_native(u64::from(f2), nb2));
    assert_eq!(
        run_targets(&mut emu, &w, entry, end, &[f1, f2, f1, f2]),
        vec![1, 5, 1, 5]
    );

    // 3. Unbinding the primary target drops its direct arm so `f1` runs its x86 decoy body.
    emu.unbind_native(u64::from(f1));
    assert_eq!(
        host_of(&emu, entry),
        None,
        "unbinding primary target must drop caller block"
    );
    assert_eq!(
        run_targets(&mut emu, &w, entry, end, &[f1, f2, f1, f2]),
        vec![DECOY_F1, 5, DECOY_F1, 5]
    );

    // 4. Separate fresh emulator: explicitly verify SMC invalidation of a freshly promoted
    // two-native IC (not dependent on any prior unbound IC fill).
    let (entry, end, f1, f2, _f3) = setup_code(&w, LOOP_MEM_SRC, false);
    // SAFETY: `w.code` is mapped readable under `testkit::lock()`.
    let mem = unsafe { std::slice::from_raw_parts(w.code as *const u8, 0x1000) };
    let nb1 = bind_at(mem, F1_OFF, Intrinsic::Strcmp);
    let nb2 = bind_at(mem, F2_OFF, Intrinsic::Strlen);

    let mut emu2 = Emulator::with_config(Mode::Jit, ic_cfg(true, true, false));
    emu2.add_exit(end);
    assert!(emu2.bind_native(u64::from(f1), nb1));
    assert!(emu2.bind_native(u64::from(f2), nb2));

    assert_eq!(
        run_targets(&mut emu2, &w, entry, end, &[f1, f2, f2, f1, f2]),
        vec![1, 5, 5, 1, 5]
    );
    assert!(emu2.jit_stats().unwrap().ic_fills >= 1);

    let ind1 = IndCounts::snap();
    let disp1 = emu2.jit_stats().unwrap().dispatches;
    assert_eq!(
        run_targets(&mut emu2, &w, entry, end, &[f1, f2, f1, f2]),
        vec![1, 5, 1, 5]
    );
    let d1 = ind1.delta();
    assert_eq!(d1.ring_pushes, 0);
    assert_eq!(d1.ring_pops, 0);
    assert_eq!(d1.hits, 0);
    assert_eq!(d1.probes, 0);
    assert_eq!(d1.stub_probes, 0);
    assert_eq!(emu2.jit_stats().unwrap().dispatches - disp1, 0);

    // Patch `f2`'s entry window: `Block::deps` and `window_matches` must drop the two-native
    // caller and execute the patched x86 body instead of stale native `Strlen`.
    {
        // SAFETY: `w.code` is mapped RW under `testkit::lock()`, and `emu2` is idle here.
        let mem_mut = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, 0x1000) };
        write_mov_eax_ret(mem_mut, F2_OFF, PATCHED_F2);
    }
    emu2.invalidate(u64::from(f2), 6);
    assert_eq!(
        host_of(&emu2, entry),
        None,
        "SMC on learned second target must drop caller block"
    );
    assert_eq!(
        run_targets(&mut emu2, &w, entry, end, &[f1, f2, f1, f2]),
        vec![1, PATCHED_F2, 1, PATCHED_F2]
    );

    // Patch `f1`'s entry window too: primary direct arm must also drop and run patched x86.
    {
        // SAFETY: `w.code` is mapped RW under `testkit::lock()`, and `emu2` is idle here.
        let mem_mut = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, 0x1000) };
        write_mov_eax_ret(mem_mut, F1_OFF, PATCHED_F1);
    }
    emu2.invalidate(u64::from(f1), 6);
    assert_eq!(
        host_of(&emu2, entry),
        None,
        "SMC on primary target must drop caller block"
    );
    assert_eq!(
        run_targets(&mut emu2, &w, entry, end, &[f1, f2]),
        vec![PATCHED_F1, PATCHED_F2]
    );
}

#[test]
fn polymorphic_preserves_flags_carrier_and_non_continuing_blocks() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();

    // Test `(direct_continue, call_cont, nzcv_carrier)` across continuing-with-call_cont,
    // continuing-without-call_cont (IC continuation word path), and non-continuing blocks.
    for (direct_continue, call_cont, nzcv_carrier) in [
        (true, true, true),
        (true, false, true),
        (false, false, true),
    ] {
        let (entry, end, f1, f2, f3) = setup_code(&w, LOOP_FLAGS_SRC, true);
        // SAFETY: `w.code` is mapped readable under `testkit::lock()`.
        let mem = unsafe { std::slice::from_raw_parts(w.code as *const u8, 0x1000) };
        let nb1 = bind_at(mem, F1_OFF, Intrinsic::Strcmp);
        let nb2 = bind_at(mem, F2_OFF, Intrinsic::Strlen);

        let mut emu =
            Emulator::with_config(Mode::Jit, ic_cfg(direct_continue, call_cont, nzcv_carrier));
        emu.add_exit(end);
        assert!(emu.bind_native(u64::from(f1), nb1));
        assert!(emu.bind_native(u64::from(f2), nb2));

        let warm = run_targets(&mut emu, &w, entry, end, &[f1, f2, f2, f1, f2]);
        assert_eq!(warm, vec![1, 5, 5, 1, 5]);
        assert!(emu.jit_stats().unwrap().ic_fills >= 1);

        let ind0 = IndCounts::snap();
        let disp0 = emu.jit_stats().unwrap().dispatches;
        let fast = run_targets(&mut emu, &w, entry, end, &[f1, f2, f1, f2, f1, f2]);
        let d = ind0.delta();
        let disp = emu.jit_stats().unwrap().dispatches - disp0;
        assert_eq!(fast, vec![1, 5, 1, 5, 1, 5]);
        assert_eq!(
            d.ring_pushes, 0,
            "({direct_continue},{call_cont},{nzcv_carrier}): expected 0 ring pushes on 2-target fast path"
        );
        assert_eq!(d.ring_pops, 0);
        assert_eq!(d.hits, 0);
        assert_eq!(d.probes, 0);
        assert_eq!(d.stub_probes, 0);
        assert_eq!(disp, 0);

        // `cmp $2, %eax` on `1` sets CF(0x1)|PF(0x4)|AF(0x10)|SF(0x80) = 0x095 (ZF=0, OF=0).
        // `f3` (`pushf; pop %eax; ret`) returns the flags it saw on entry across table miss,
        // IC fill, and IC hit, proving guard compares and carrier handoff preserve guest EFLAGS.
        let flags_res = run_targets(&mut emu, &w, entry, end, &[f1, f3, f2, f3, f3]);
        assert_eq!(flags_res[0], 1);
        assert_eq!(flags_res[2], 5);
        for &idx in &[1usize, 3, 4] {
            assert_eq!(
                flags_res[idx] & 0x8d5,
                0x095,
                "({direct_continue},{call_cont},{nzcv_carrier}) call {idx}: guard miss clobbered incoming EFLAGS"
            );
        }
    }
}

#[test]
fn polymorphic_alt_t0_decline_guest_body_flags_and_x87_zone() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let (entry, end, f1, f2, f3) = setup_code(&w, LOOP_X87_DECLINE_SRC, true);
    // Replace `f2`'s guest body with `pushf; pop %eax; ret` before capturing its binding window:
    // `Intrinsic::Memchr0` returns 0 in T0 when `arg2 == 0` and declines without touching flags
    // when `arg2 != 0`, continuing via `body_slot(f2)` into this x86 body.
    {
        // SAFETY: `w.code` is mapped RW under `testkit::lock()`, and no emulator is running yet.
        let mem_mut = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, 0x1000) };
        mem_mut[F2_OFF..F2_OFF + 3].copy_from_slice(&[0x9c, 0x58, 0xc3]);
    }
    // SAFETY: `w.code` is mapped readable under `testkit::lock()`.
    let mem = unsafe { std::slice::from_raw_parts(w.code as *const u8, 0x1000) };
    let nb1 = bind_at(mem, F1_OFF, Intrinsic::Strcmp);
    let nb2 = bind_at(mem, F2_OFF, Intrinsic::Memchr0);

    // `direct_continue = true, call_cont = false, nzcv_carrier = true`: x87 zone stays open across
    // `call *(%ebx)`, and directed rounding MXCSR forces real FPCR switches around guest calls.
    let mxcsr = 0x1f80 | (1 << 13);
    let mut emu = Emulator::with_config(Mode::Jit, ic_cfg(true, false, true));
    emu.add_exit(end);
    assert!(emu.bind_native(u64::from(f1), nb1));
    assert!(emu.bind_native(u64::from(f2), nb2));

    // Phase 1: warmup with `arg2 = 0` (`f2` T0 succeeds returning 0) promotes both guarded arms
    // and publishes `body_slot(f2)`.
    let warm = run_targets_ex(&mut emu, &w, entry, end, &[f1, f2, f2, f1, f2], 0, mxcsr);
    assert_eq!(warm, vec![1, 0, 0, 1, 0]);
    assert!(emu.jit_stats().unwrap().ic_fills >= 1);

    // Phase 2: steady-state fast path inside the open x87 zone (`arg2 = 0`).
    let ind0 = IndCounts::snap();
    let disp0 = emu.jit_stats().unwrap().dispatches;
    let fast = run_targets_ex(
        &mut emu,
        &w,
        entry,
        end,
        &[f1, f2, f1, f2, f1, f2],
        0,
        mxcsr,
    );
    let d0 = ind0.delta();
    assert_eq!(fast, vec![1, 0, 1, 0, 1, 0]);
    assert_eq!(d0.ring_pushes, 0);
    assert_eq!(d0.ring_pops, 0);
    assert_eq!(d0.hits, 0);
    assert_eq!(d0.probes, 0);
    assert_eq!(d0.stub_probes, 0);
    assert_eq!(emu.jit_stats().unwrap().dispatches - disp0, 0);

    // Phase 3: `arg2 = 1` triggers T0 decline in the alternate guard (`f2`) into `body_slot(f2)`
    // (`pushf; pop %eax; ret`) across an open x87 zone, plus `f3` on the mismatch fallback.
    let ind1 = IndCounts::snap();
    let decl = run_targets_ex(&mut emu, &w, entry, end, &[f1, f2, f3, f2], 1, mxcsr);
    assert_eq!(decl[0], 1);
    assert_eq!(
        decl[1] & 0x8d5,
        0x095,
        "alt guard T0 decline via guest body must preserve incoming EFLAGS"
    );
    assert_eq!(
        decl[2] & 0x8d5,
        0x095,
        "mismatch fallback across open x87 zone must preserve incoming EFLAGS"
    );
    assert_eq!(
        decl[3] & 0x8d5,
        0x095,
        "repeated alt guard T0 decline via guest body must preserve incoming EFLAGS"
    );
    assert!(
        ind1.delta().ring_pushes >= 3,
        "alt declines and fallback must take guest return-ring paths"
    );

    // Phase 4: returning to `arg2 = 0` stays on the direct fast path.
    let ind2 = IndCounts::snap();
    let after = run_targets_ex(&mut emu, &w, entry, end, &[f1, f2, f1, f2], 0, mxcsr);
    assert_eq!(after, vec![1, 0, 1, 0]);
    assert_eq!(ind2.delta().ring_pushes, 0);
}

#[test]
fn polymorphic_faulting_operand_load_exact_restart() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    fault::install_guest_faults();
    let w = testkit::window32();
    let code = testkit::assemble(LOOP_FLAGS_SRC)
        .expect("assemble")
        .func("p")
        .to_vec();
    let call_off = code
        .windows(2)
        .position(|b| b == [0xff, 0x13])
        .expect("call *(%ebx) opcode");
    let (entry, end, f1, f2, _f3) = setup_code(&w, LOOP_FLAGS_SRC, false);
    let call_addr = entry + call_off as u64;
    // SAFETY: `w.code` is mapped readable under `testkit::lock()`.
    let mem = unsafe { std::slice::from_raw_parts(w.code as *const u8, 0x1000) };
    let nb1 = bind_at(mem, F1_OFF, Intrinsic::Strcmp);
    let nb2 = bind_at(mem, F2_OFF, Intrinsic::Strlen);

    let cfg = Config {
        fault_flags: true,
        ..ic_cfg(true, true, true)
    };
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(end);
    assert!(emu.bind_native(u64::from(f1), nb1));
    assert!(emu.bind_native(u64::from(f2), nb2));

    // Promote to the two-native guarded direct block and confirm fast-path execution.
    assert_eq!(
        run_targets(&mut emu, &w, entry, end, &[f1, f2, f2, f1, f2]),
        vec![1, 5, 5, 1, 5]
    );
    let ind0 = IndCounts::snap();
    assert_eq!(
        run_targets(&mut emu, &w, entry, end, &[f1, f2, f1, f2]),
        vec![1, 5, 1, 5]
    );
    assert_eq!(ind0.delta().ring_pushes, 0);

    // Prepare stack/data for a single iteration whose `call *(%ebx)` faults on unmapped `0x1000`.
    let bad_ptr = 0x1000u64;
    {
        // SAFETY: `w.data` is mapped RW under `testkit::lock()`.
        let data = unsafe { std::slice::from_raw_parts_mut(w.data as *mut u8, 0x10000) };
        data[TARGETS_OFF..TARGETS_OFF + 4].copy_from_slice(&f2.to_le_bytes());
        data[OUT_OFF..OUT_OFF + 4].fill(0);
    }
    let esp = w.data + STACK_OFF as u64;
    let mut cpu = CpuState::new();
    cpu.bits32 = 1;
    cpu.rip = entry;
    cpu.gpr[4] = esp;
    cpu.gpr[3] = bad_ptr; // EBX = unmapped operand pointer
    cpu.gpr[7] = w.data + OUT_OFF as u64;
    cpu.gpr[1] = 1;
    cpu.mxcsr = 0x1f80;
    // SAFETY: code and stack live in `testkit::window32()`, guest faults handler is installed.
    let exit = unsafe { emu.run(&mut cpu) };
    assert_eq!(exit, Exit::Fault(Fault::PageFault));
    assert_eq!(
        cpu.rip, call_addr,
        "faulting call *(%ebx) must report exact call RIP"
    );
    assert_eq!(cpu.fault_addr, bad_ptr);
    assert_eq!(
        cpu.gpr[4] & 0xffff_ffff,
        esp,
        "return address must not be pushed before faulting operand load"
    );
    assert_eq!(cpu.gpr[0] & 0xffff_ffff, 1);
    assert_eq!(
        cpu.rflags() & 0x8d5,
        0x095,
        "pre-call arithmetic flags must be exact on faulting operand load"
    );

    // Exact restart: fix `EBX` to point at `f2` and resume at `call_addr`.
    cpu.gpr[3] = w.data + TARGETS_OFF as u64;
    // SAFETY: code, stack, and repaired operand pointer all live in `testkit::window32()`.
    let exit2 = unsafe { emu.run(&mut cpu) };
    assert_eq!(exit2, Exit::Boundary(end));
    assert_eq!(cpu.gpr[4] & 0xffff_ffff, esp);
    // SAFETY: `w.data` is mapped readable under `testkit::lock()`.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, 0x10000) };
    let out = u32::from_le_bytes(data[OUT_OFF..OUT_OFF + 4].try_into().unwrap());
    assert_eq!(out, 5, "restarted call must execute bound f2 natively");
}

#[test]
fn polymorphic_shared_jit_concurrent_bind_unbind_invalidate() {
    if testkit::skip_i386() {
        return;
    }
    let _g = testkit::lock();
    let w = testkit::window32();
    let (entry, end, f1, f2, _f3) = setup_code(&w, LOOP_MEM_SRC, false);
    // SAFETY: `w.code` is mapped readable under `testkit::lock()`.
    let mem = unsafe { std::slice::from_raw_parts(w.code as *const u8, 0x1000) };
    let nb1 = bind_at(mem, F1_OFF, Intrinsic::Strcmp);
    let nb2 = bind_at(mem, F2_OFF, Intrinsic::Strlen);

    let shared = SharedJit::new(ic_cfg(true, true, true));
    let mut emu_main = Emulator::with_shared(shared.clone());
    emu_main.add_exit(end);
    assert!(emu_main.bind_native(u64::from(f1), nb1));
    assert!(emu_main.bind_native(u64::from(f2), nb2));

    // Warm and promote the two-target loop before spawning Thread A.
    let warm = run_targets(&mut emu_main, &w, entry, end, &[f1, f2, f2, f1, f2]);
    assert_eq!(warm, vec![1, 5, 5, 1, 5]);
    assert!(emu_main.jit_stats().unwrap().ic_fills >= 1);

    let stop = Arc::new(AtomicBool::new(false));
    let runs = Arc::new(AtomicUsize::new(0));
    let runs_during = Arc::new(AtomicUsize::new(0));
    let inv_done = Arc::new(AtomicUsize::new(0));

    // While Thread A is alive, only Thread A accesses `w.data`; the main thread only calls the
    // JIT bind/unbind/invalidate API through `emu_main`.
    let stop_a = stop.clone();
    let runs_a = runs.clone();
    let runs_during_a = runs_during.clone();
    let inv_done_a = inv_done.clone();
    let shared_a = shared.clone();
    let targets = [f1, f2, f1, f2, f1, f2, f1, f2];
    let worker = std::thread::spawn(move || {
        let mut emu_a = Emulator::with_shared(shared_a);
        emu_a.add_exit(end);
        while !stop_a.load(Ordering::Acquire) {
            let inv_before = inv_done_a.load(Ordering::Acquire);
            let got = run_targets(&mut emu_a, &w, entry, end, &targets);
            let inv_after = inv_done_a.load(Ordering::Acquire);
            for (idx, &v) in got.iter().enumerate() {
                if idx % 2 == 0 {
                    assert_eq!(v, 1, "f1 must always run native (iter {idx})");
                } else {
                    assert!(
                        v == 5 || v == DECOY_F2,
                        "f2 must return 5 (native) or DECOY_F2 (x86), got {v:#x}"
                    );
                }
            }
            runs_a.fetch_add(1, Ordering::Release);
            if inv_before > 0 || inv_after > 0 {
                runs_during_a.fetch_add(1, Ordering::Release);
            }
        }
    });

    // Wait until Thread A is executing before starting invalidation rounds.
    while runs.load(Ordering::Acquire) == 0 && !worker.is_finished() {
        std::thread::yield_now();
    }

    const ROUNDS: usize = 64;
    for r in 0..ROUNDS {
        emu_main.unbind_native(u64::from(f2));
        inv_done.fetch_add(1, Ordering::Release);
        std::thread::yield_now();

        emu_main.bind_native(u64::from(f2), nb2);
        inv_done.fetch_add(1, Ordering::Release);
        std::thread::yield_now();

        emu_main.invalidate(u64::from(f2), 6);
        inv_done.fetch_add(1, Ordering::Release);
        std::thread::yield_now();

        if r == 0 {
            // Ensure Thread A completes at least one run after invalidations start and while
            // remaining rounds are still ahead (no sleeps, no timing assumptions).
            while runs_during.load(Ordering::Acquire) == 0 && !worker.is_finished() {
                std::thread::yield_now();
            }
        }
    }
    stop.store(true, Ordering::Release);
    worker.join().expect("worker thread panicked");

    assert!(
        runs.load(Ordering::Acquire) >= 2,
        "worker must run before and during invalidations"
    );
    assert!(
        runs_during.load(Ordering::Acquire) >= 1,
        "worker must run while invalidations happen"
    );
    assert_eq!(inv_done.load(Ordering::Acquire), ROUNDS * 3);

    // After joining: unbound `f2` must run its x86 decoy and rebound `f2` must run native again.
    emu_main.unbind_native(u64::from(f2));
    assert_eq!(
        run_targets(&mut emu_main, &w, entry, end, &[f1, f2, f1, f2]),
        vec![1, DECOY_F2, 1, DECOY_F2]
    );
    assert!(emu_main.bind_native(u64::from(f2), nb2));
    assert_eq!(
        run_targets(&mut emu_main, &w, entry, end, &[f1, f2, f1, f2]),
        vec![1, 5, 1, 5]
    );
}
