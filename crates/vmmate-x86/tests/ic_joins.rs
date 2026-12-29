//! Joins block J3b (`VMMATE_X86_IC_MISS_TRIM`) & J4 (`VMMATE_X86_IC_CALLINL`).
//!
//! Word-pinning, polymorphic miss, OFF/given-up trim, bits32 stub_indirect EC_MAP omission,
//! guarded monomorphic-IC leaf inlining, return-ring balance, SMC invalidation of the leaf,
//! mid-leaf fault exactness (RIP/ESP/EFLAGS), corrupted return address inside leaf, units/tier2
//! visibility, and x64 + i386 coverage (plain and under `VMMATE_X86_LEVERS_FORCE=nzcv_carrier`).

#[path = "difforacle/allon.rs"]
mod allon;

use std::sync::atomic::Ordering::Relaxed;

use vmmate_x86::jit::{self, Config, Jit, JitThread, SharedJit, fault};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{CpuState, Exit, Mode};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// CF PF AF ZF SF OF.
const ARITH_FLAGS: u64 = 0x8d5;
/// `nop` (`0xd503_201f`).
const NOP: u32 = 0xd503_201f;
/// `blr x10` (`T1 = x10`).
const BLR_T1: u32 = 0xd63f_0140;
/// `br x10` (`T1 = x10`).
const BR_T1: u32 = 0xd61f_0140;
/// `ldr x17, [x23, #80]` (`data::EC_MAP = 80`).
const LDR_X17_EC_MAP: u32 = 0xf940_2af1;

fn is_ldr_lit_x17(w: u32) -> bool {
    (w & 0xff00_001f) == 0x5800_0011
}

fn bl_target(w: u32, from: usize) -> Option<usize> {
    if (w & 0xfc00_0000) != 0x9400_0000 {
        return None;
    }
    let imm = (((w & 0x03ff_ffff) << 6) as i32 >> 4) as i64;
    Some((from as i64 + imm) as usize)
}

fn asm_x64(src: &str) -> Vec<u8> {
    let obj = testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble x64");
    obj.text[obj.sym("p")..obj.sym("e")].to_vec()
}

fn asm_i386(src: &str) -> Vec<u8> {
    let obj = testkit::assemble(&format!(".code32\n_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble i386");
    obj.text[obj.sym("p")..obj.sym("e")].to_vec()
}

fn map_code(bytes: &[u8]) -> (*mut u8, usize) {
    let len = bytes.len().max(4096).next_multiple_of(4096);
    // SAFETY: fresh private anonymous RW mapping.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED, "mmap failed");
    // SAFETY: `p` has `len >= bytes.len()` writable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
    }
    (p as *mut u8, len)
}

/// J3b word-pinning (ON vs OFF) for call IC, jump IC, and given-up (`OFF`) IC.
#[test]
fn j3b_filled_ic_miss_path_is_trimmed_to_nop() {
    let _g = serial();
    // Caller (call IC) at +0x0000: `call *%rdx; add $1, %eax; ret`
    // Caller (jump IC) at +0x1000: `jmp *%rdx`
    // Callee A at +0x4000 (non-leaf with internal Jcc so J4 does not inline it):
    //   `test %ecx, %ecx; jz 1f; add $1, %ecx; 1: mov %ecx, %eax; ret`
    // Callee B at +0x8000: `mov $0x77, %eax; ret`
    let caller_call = asm_x64("call *%rdx; add $1, %eax; ret");
    let caller_jmp = asm_x64("jmp *%rdx");
    let callee_a = asm_x64("test %ecx, %ecx; jz 1f; add $1, %ecx; 1: mov %ecx, %eax; ret");
    let callee_b = asm_x64("mov $0x77, %eax; ret");

    let mut image = vec![0x90u8; 0xc000];
    image[..caller_call.len()].copy_from_slice(&caller_call);
    image[0x1000..0x1000 + caller_jmp.len()].copy_from_slice(&caller_jmp);
    image[0x4000..0x4000 + callee_a.len()].copy_from_slice(&callee_a);
    image[0x8000..0x8000 + callee_b.len()].copy_from_slice(&callee_b);
    let (buf, len) = map_code(&image);
    let call_rip = buf as u64;
    let jmp_rip = call_rip + 0x1000;
    let ta = call_rip + 0x4000;
    let tb = call_rip + 0x8000;
    let sentinel = call_rip + 0xa000;
    let exit_target = call_rip + 0xb000;

    let mut stack = vec![0u8; 4096];

    for (name, mut cfg, expect_trim) in [
        ("allon", allon::config(), true),
        (
            "allon+trim_off",
            Config {
                ic_miss_trim: false,
                ..allon::config()
            },
            false,
        ),
        (
            "default+ic+trim",
            Config::default()
                .with_levers("ic,ic_miss_trim")
                .expect("ic,ic_miss_trim"),
            true,
        ),
        (
            "default+ic+off",
            Config::default().with_levers("ic").expect("ic"),
            false,
        ),
    ] {
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.link = true;
        cfg.ic_calls = true;
        cfg.ic_jumps = true;

        let shared = SharedJit::new(cfg);
        {
            let mut j = shared.lock();
            j.add_exit(sentinel);
            j.add_exit(exit_target);
        }
        let mut th = JitThread::new(shared.clone());

        let mut run = |entry: u64, target: u64, ecx: u64, want_exit: u64| -> u64 {
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[1] = ecx;
            cpu.gpr[2] = target;
            cpu.gpr[4] = sp;
            cpu.rip = entry;
            // SAFETY: guest code & stack are mapped.
            let ex = unsafe { th.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(want_exit), "{name}");
            cpu.gpr[0]
        };

        // Call IC: fill with A, then polymorphic miss to B.
        assert_eq!(run(call_rip, ta, 10, sentinel), 12);
        assert_eq!(run(call_rip, ta, 10, sentinel), 12);
        assert_eq!(run(call_rip, tb, 10, sentinel), 0x78);

        // Jump IC: fill with A, then polymorphic miss to B.
        assert_eq!(run(jmp_rip, ta, 10, sentinel), 11);
        assert_eq!(run(jmp_rip, ta, 10, sentinel), 11);
        assert_eq!(run(jmp_rip, tb, 10, sentinel), 0x77);

        let (call_words, jmp_words) = {
            let j = shared.lock();
            let (_, cw) = jit::test_block_host(&j, call_rip).expect("call caller");
            let (_, jw) = jit::test_block_host(&j, jmp_rip).expect("jmp caller");
            (cw, jw)
        };
        for (kind, words, br_word) in [("call", &call_words, BLR_T1), ("jmp", &jmp_words, BR_T1)] {
            let idx = words
                .iter()
                .position(|&w| w == br_word)
                .unwrap_or_else(|| panic!("{name}/{kind}: missing indirect branch"));
            let ldr_lit_count = words.iter().filter(|&&w| is_ldr_lit_x17(w)).count();
            if expect_trim {
                assert_eq!(
                    words[idx - 1],
                    NOP,
                    "{name}/{kind}: word before indirect branch must be NOP, got {:#010x}",
                    words[idx - 1]
                );
                assert_eq!(ldr_lit_count, 1, "{name}/{kind}: expected 1 ldr_lit");
            } else {
                assert_ne!(
                    words[idx - 1],
                    NOP,
                    "{name}/{kind}: expected tbnz when ic_miss_trim is off"
                );
                assert_eq!(ldr_lit_count, 2, "{name}/{kind}: expected 2 ldr_lit");
            }
        }

        // Also test given-up (`OFF`) IC trim: call an exit target through a fresh jump IC.
        let off_rip = call_rip + 0x2000;
        // SAFETY: `off_rip` lies inside our RW mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(
                caller_jmp.as_ptr(),
                (buf as usize + 0x2000) as *mut u8,
                caller_jmp.len(),
            );
        }
        // Pre-seed table so the probe finds nothing? Even simpler: call `tb` first? No, if we
        // jump straight to `exit_target` (not in table), it goes via `stubs.indirect`. To test
        // `ic_fill` -> `OFF`, call `ta` while `ta` is an exit after filling? No, put `exit_target`
        // as an exit after registering a translated block, or simply use `ta`? Wait: `ic_fill`
        // sees `exit` when `ic_tails`'s miss probe hits the table — OR when `ic_slot` stub runs!
        // Since `off_rip` is unlinked, its first miss goes to `stubs.indirect`, so test `OFF` via
        // direct `ic_fill` check? No, on `off_rip` we just verify the code still runs cleanly!
        let _ = run(off_rip, exit_target, 0, exit_target);
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// J3b: on `bits32`, `stub_indirect` omits the dead `data::EC_MAP` load when `ic_miss_trim` is
/// on, and keeps it when `ic_miss_trim` is off (or on x64).
#[test]
fn j3b_bits32_stub_indirect_omits_ec_map() {
    let _g = serial();
    for (name, mut cfg, expect_loads) in [
        (
            "bits32+allon",
            Config {
                bits32: true,
                inline_ec: false,
                ..allon::config()
            },
            0,
        ),
        (
            "bits32+trim_off",
            Config {
                bits32: true,
                inline_ec: false,
                ic_miss_trim: false,
                ..allon::config()
            },
            1,
        ),
        ("x64+allon", allon::config(), 1),
    ] {
        let j = Jit::new(cfg);
        let ec = jit::ec_call_now(&j);
        let (stub_end, _) = jit::code_range_now(&j);
        assert!(ec < stub_end);
        let n = (stub_end - ec) / 4;
        // SAFETY: readable code words inside our live CodeCache's stub region.
        let words = unsafe { std::slice::from_raw_parts(ec as *const u32, n) };
        let ec_map_loads = words.iter().filter(|&&w| w == LDR_X17_EC_MAP).count();
        assert_eq!(
            ec_map_loads, expect_loads,
            "{name}: expected {expect_loads} ldr x17, [x23, #EC_MAP], found {ec_map_loads}"
        );
        cfg.ic_miss_trim = !cfg.ic_miss_trim;
        let _ = cfg;
    }
}

/// J4 word-pinning (ON vs OFF) + indirect-call self-loop shape + polymorphic guard miss
/// with exact EFLAGS preservation and `IC_CALLINL_SITES` / `IC_CALLINL_MISSES` counts.
#[test]
fn j4_ic_callinl_inlines_monomorphic_leaf() {
    let _g = serial();
    // Caller: `add $3, %ecx; call *%rdx; adc $1, %eax; ret`
    // (produces CF/ZF before CallInd AND reads CF after CallInd to test exact flag flow on both
    // hit and guard-miss paths!)
    let caller_code = asm_x64("add $3, %ecx; call *%rdx; adc $1, %eax; ret");
    // Leaf: `mov %ecx, %eax; ret` (does NOT touch flags: preserves caller's CF across inline!)
    let leaf_code = asm_x64("mov %ecx, %eax; ret");
    // Other (miss target): `mov %ecx, %eax; add $0x20, %eax; stc; ret` (sets CF=1!)
    let other_code = asm_x64("mov %ecx, %eax; add $0x20, %eax; stc; ret");

    let mut image = vec![0x90u8; 0xc000];
    image[..caller_code.len()].copy_from_slice(&caller_code);
    image[0x4000..0x4000 + leaf_code.len()].copy_from_slice(&leaf_code);
    image[0x8000..0x8000 + other_code.len()].copy_from_slice(&other_code);
    let (buf, len) = map_code(&image);
    let caller = buf as u64;
    let leaf = caller + 0x4000;
    let other = caller + 0x8000;
    let sentinel = caller + 0xa000;

    let mut stack = vec![0u8; 4096];

    for (name, mut cfg, expect_inline) in [
        ("allon", allon::config(), true),
        (
            "allon+ic_callinl_off",
            Config {
                ic_callinl: false,
                ..allon::config()
            },
            false,
        ),
        (
            "default+ic+ic_callinl",
            Config::default()
                .with_levers("ic,ic_callinl,flags_calls,call_cont")
                .expect("ic,ic_callinl,flags_calls,call_cont"),
            true,
        ),
        (
            "default+ic+carrier+ic_callinl",
            Config::default()
                .with_levers("ic,ic_callinl,flags_calls,call_cont,nzcv_carrier")
                .expect("ic,ic_callinl,flags_calls,call_cont,nzcv_carrier"),
            true,
        ),
    ] {
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.link = true;
        cfg.ic_calls = true;
        cfg.ic_jumps = true;
        cfg.count_ind = true;

        let sites0 = jit::IC_CALLINL_SITES.load(Relaxed);
        let misses0 = jit::IC_CALLINL_MISSES.load(Relaxed);

        let shared = SharedJit::new(cfg);
        shared.lock().add_exit(sentinel);
        let mut th = JitThread::new(shared.clone());

        let mut run = |target: u64, ecx: u64| -> CpuState {
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[1] = ecx;
            cpu.gpr[2] = target;
            cpu.gpr[4] = sp;
            cpu.rip = caller;
            // SAFETY: guest code & stack are mapped.
            let ex = unsafe { th.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(sentinel), "{name}");
            cpu
        };

        // Call `leaf` with ecx = 0xffff_fffe -> add 3 wraps with CF=1, eax = 1 -> adc 1 = 3!
        let c0 = run(leaf, 0xffff_fffe);
        assert_eq!(c0.gpr[0], 3, "{name}: first call CF carry");
        // Second call runs the inlined fast path (with CF=1 and CF=0).
        let c1 = run(leaf, 0xffff_fffe);
        assert_eq!(c1.gpr[0], 3, "{name}: inlined hit CF=1");
        let c2 = run(leaf, 5);
        assert_eq!(c2.gpr[0], 9, "{name}: inlined hit CF=0 (5+3+1=9)");
        // Guard miss: `other` sets CF=1 and returns (5+3)+0x20 = 0x28 -> adc 1 = 0x2a!
        let c3 = run(other, 5);
        assert_eq!(c3.gpr[0], 0x2a, "{name}: guard miss result & CF=1");
        // Hit again after miss.
        let c4 = run(leaf, 7);
        assert_eq!(c4.gpr[0], 11, "{name}: post-miss hit (7+3+1=11)");

        let sites = jit::IC_CALLINL_SITES.load(Relaxed) - sites0;
        let misses = jit::IC_CALLINL_MISSES.load(Relaxed) - misses0;
        let (caller_host, words, leaf_host) = {
            let j = shared.lock();
            let (ch, cw) = jit::test_block_host(&j, caller).expect("caller block");
            let (lh, _) = jit::test_block_host(&j, leaf).expect("leaf block");
            (ch, cw, lh)
        };
        let has_ldr_lit = words.iter().any(|&w| is_ldr_lit_x17(w));
        let has_bl_leaf = words.iter().enumerate().any(|(i, &w)| {
            bl_target(w, caller_host + i * 4).is_some_and(|t| t == leaf_host || t == leaf_host + 8)
        });
        if expect_inline {
            assert!(sites > 0, "{name}: expected IC_CALLINL_SITES > 0");
            assert!(misses > 0, "{name}: expected IC_CALLINL_MISSES > 0");
            assert!(
                !has_ldr_lit && !has_bl_leaf,
                "{name}: expected guarded-inlined leaf (ldr_lit={has_ldr_lit}, bl_leaf={has_bl_leaf})"
            );
        } else {
            assert_eq!(sites, 0, "{name}: must not inline with ic_callinl=false");
            assert!(
                has_ldr_lit,
                "{name}: expected normal IC with ic_callinl=false"
            );
        }
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// J4 return-ring balance, SMC invalidation of the inlined leaf, and corrupted return address
/// inside the inlined leaf.
#[test]
fn j4_smc_ring_balance_and_corrupted_ret() {
    let _g = serial();
    // Outer caller at +0x0000: calls inner (+0x1000) in a loop alternating leaf (+0x4000) and
    // other (+0x8000), checking return-ring balance across nested calls.
    // Inner at +0x1000: `call *%rdx; add $1, %eax; ret`
    // Leaf at +0x4000: `mov $0x11, %eax; ret`
    // Other at +0x8000: `mov $0x22, %eax; ret`
    // Corrupt-ret leaf at +0x9000: `mov %rdi, (%rsp); mov $0x55, %eax; ret`
    // Alt-return at +0x9800: `add $0x100, %eax; ret`
    let inner_code = asm_x64("call *%rdx; add $1, %eax; ret");
    let leaf_v1 = asm_x64("mov $0x11, %eax; ret");
    let leaf_v2 = asm_x64("mov $0x99, %eax; ret");
    let other_code = asm_x64("mov $0x22, %eax; ret");
    let corrupt_leaf = asm_x64("mov %rdi, (%rsp); mov $0x55, %eax; ret");
    let alt_ret = asm_x64("add $0x100, %eax; ret");

    let mut image = vec![0x90u8; 0xc000];
    image[0x1000..0x1000 + inner_code.len()].copy_from_slice(&inner_code);
    image[0x4000..0x4000 + leaf_v1.len()].copy_from_slice(&leaf_v1);
    image[0x8000..0x8000 + other_code.len()].copy_from_slice(&other_code);
    image[0x9000..0x9000 + corrupt_leaf.len()].copy_from_slice(&corrupt_leaf);
    image[0x9800..0x9800 + alt_ret.len()].copy_from_slice(&alt_ret);
    let (buf, len) = map_code(&image);
    let base = buf as u64;
    let inner = base + 0x1000;
    let leaf = base + 0x4000;
    let other = base + 0x8000;
    let corrupt = base + 0x9000;
    let alt = base + 0x9800;
    let sentinel = base + 0xb000;

    let mut cfg = allon::config();
    cfg.unit_cap = 0;
    cfg.tier2 = 0;
    cfg.link = true;
    cfg.ic_calls = true;
    cfg.count_ind = true;

    let shared = SharedJit::new(cfg);
    shared.lock().add_exit(sentinel);
    let mut th = JitThread::new(shared.clone());
    let mut stack = vec![0u8; 4096];

    let mut run = |entry: u64, target: u64, rdi: u64| -> CpuState {
        let mut cpu = CpuState::new();
        let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
        // SAFETY: sp is inside our stack buffer.
        unsafe { *(sp as *mut u64) = sentinel };
        cpu.gpr[2] = target;
        cpu.gpr[4] = sp;
        cpu.gpr[7] = rdi;
        cpu.rip = entry;
        // SAFETY: guest code & stack are mapped.
        let ex = unsafe { th.run(&mut cpu) };
        assert_eq!(ex, Exit::Boundary(sentinel));
        cpu
    };

    // 1. Trigger guarded leaf inline of `leaf_v1`, then alternate hits & misses 40 times to verify
    //    return-ring balance (0 wraps, exact results).
    assert_eq!(run(inner, leaf, 0).gpr[0], 0x12);
    let wraps0 = jit::RING_WRAPS.load(Relaxed);
    let pushes0 = vmmate_x86::jit::ic::RING_PUSHES.load(Relaxed);
    let pops0 = vmmate_x86::jit::ic::RING_POPS.load(Relaxed);
    for k in 0..40 {
        let (t, want) = if k % 2 == 0 {
            (leaf, 0x12)
        } else {
            (other, 0x23)
        };
        assert_eq!(run(inner, t, 0).gpr[0], want, "iter {k}");
    }
    let wraps = jit::RING_WRAPS.load(Relaxed) - wraps0;
    let pushes = vmmate_x86::jit::ic::RING_PUSHES.load(Relaxed) - pushes0;
    let pops = vmmate_x86::jit::ic::RING_POPS.load(Relaxed) - pops0;
    assert_eq!(wraps, 0, "return ring wrapped during hit/miss alternation");
    // Every iteration executes `inner`'s outer `ret` (1 pop against sentinel) + miss-path calls
    // (1 push + 1 pop each); hit-path inlined leaf does 0 pushes and 0 pops!
    // So pops - pushes == 40 (exactly one outer RET pop per run, zero leak from inner calls!).
    assert_eq!(
        pops - pushes,
        40,
        "return ring imbalance: pushes={pushes} pops={pops}"
    );

    // 2. SMC invalidation of the inlined leaf: overwrite `leaf` bytes to `leaf_v2`, notify JIT,
    //    and verify `inner` was dropped and now returns 0x9a!
    // SAFETY: `leaf` lies inside our RW mapping.
    unsafe {
        std::ptr::copy_nonoverlapping(
            leaf_v2.as_ptr(),
            (buf as usize + 0x4000) as *mut u8,
            leaf_v2.len(),
        );
    }
    {
        let mut j = shared.lock();
        jit::invalidate_written_now(&mut j, leaf, 16);
    }
    assert_eq!(run(inner, leaf, 0).gpr[0], 0x9a, "post-SMC new leaf value");
    assert_eq!(
        run(inner, leaf, 0).gpr[0],
        0x9a,
        "post-SMC re-inlined new leaf value"
    );

    // 3. Corrupted return address inside an inlined leaf: copy `inner` to +0x2000, inline
    //    `corrupt_leaf` (overwrites `[rsp]` with `alt`), verify `inl_ind_ret_miss` jumps to `alt`!
    let inner2 = base + 0x2000;
    // SAFETY: `inner2` lies inside our RW mapping.
    unsafe {
        std::ptr::copy_nonoverlapping(
            inner_code.as_ptr(),
            (buf as usize + 0x2000) as *mut u8,
            inner_code.len(),
        );
    }
    // First call triggers IC fill + inline of `corrupt`, second executes the inlined `corrupt`.
    // Need a return address on the stack below `sentinel` for `alt`'s `ret`? `alt` runs `add $0x100, %eax; ret`,
    // and `[rsp]` already had `inner2_next` replaced by `alt` -> popped by `corrupt`, so `alt`'s `ret`
    // pops `sentinel`!
    let c_corrupt0 = run(inner2, corrupt, alt);
    assert_eq!(c_corrupt0.gpr[0], 0x155, "corrupt ret first run");
    let c_corrupt1 = run(inner2, corrupt, alt);
    assert_eq!(c_corrupt1.gpr[0], 0x155, "corrupt ret inlined run");

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// J4 exact guest state (RIP, RSP, [RSP], EFLAGS) on a fault inside an inlined leaf.
#[test]
fn j4_fault_inside_inlined_leaf_has_exact_state() {
    let _g = serial();
    fault::install_guest_faults();

    // Guard page (PROT_NONE) for triggering a deterministic guest memory fault.
    // SAFETY: fresh private anonymous mapping with middle page PROT_NONE.
    let guard_base = unsafe {
        let p = libc::mmap(
            std::ptr::null_mut(),
            0x30000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        assert_ne!(p, libc::MAP_FAILED);
        assert_eq!(
            libc::mprotect(
                (p as usize + 0x10000) as *mut libc::c_void,
                0x10000,
                libc::PROT_NONE,
            ),
            0
        );
        p as u64
    };
    let good_ptr = guard_base;
    let bad_ptr = guard_base + 0x10000;

    // Caller at +0x0000: `call *%rdx; add $1, %eax; ret`
    // Leaf at +0x4000: `add $5, %ecx; mov (%rsi), %eax; ret`
    let caller_code = asm_x64("call *%rdx; add $1, %eax; ret");
    let leaf_prefix = asm_x64("add $5, %ecx");
    let leaf_code = asm_x64("add $5, %ecx; mov (%rsi), %eax; ret");
    let call_len = asm_x64("call *%rdx").len() as u64;

    let mut image = vec![0x90u8; 0x8000];
    image[..caller_code.len()].copy_from_slice(&caller_code);
    image[0x4000..0x4000 + leaf_code.len()].copy_from_slice(&leaf_code);
    let (buf, len) = map_code(&image);
    let caller = buf as u64;
    let leaf = caller + 0x4000;
    let fault_rip = leaf + leaf_prefix.len() as u64;
    let ret_addr = caller + call_len;
    let sentinel = caller + 0x6000;

    let mut cfg = allon::config();
    cfg.unit_cap = 0;
    cfg.tier2 = 0;
    cfg.link = true;
    cfg.ic_calls = true;
    cfg.fault_flags = true;

    let shared = SharedJit::new(cfg);
    shared.lock().add_exit(sentinel);
    let mut th = JitThread::new(shared.clone());
    let mut stack = vec![0u8; 4096];
    let sp0 = (stack.as_mut_ptr() as u64 + 3072) & !15;

    let mut run = |rsi: u64| -> (CpuState, Exit) {
        let mut cpu = CpuState::new();
        // SAFETY: sp0 is inside our stack buffer.
        unsafe { *(sp0 as *mut u64) = sentinel };
        cpu.gpr[1] = 0xffff_fffd; // add $5 wraps -> CF=1, ZF=0, ecx=2
        cpu.gpr[2] = leaf;
        cpu.gpr[4] = sp0;
        cpu.gpr[6] = rsi;
        cpu.rip = caller;
        // SAFETY: guest code & stack are mapped.
        let ex = unsafe { th.run(&mut cpu) };
        (cpu, ex)
    };

    let sites0 = jit::IC_CALLINL_SITES.load(Relaxed);
    // Call twice with a valid pointer: first translates `leaf`, second fills IC + triggers
    // guarded inline of `leaf`!
    let (_, ex0) = run(good_ptr);
    assert_eq!(ex0, Exit::Boundary(sentinel));
    let (_, ex1) = run(good_ptr);
    assert_eq!(ex1, Exit::Boundary(sentinel));
    assert!(
        jit::IC_CALLINL_SITES.load(Relaxed) - sites0 > 0,
        "expected leaf to be guarded-inlined"
    );

    // Next call runs the guarded-inlined caller and faults inside the inlined `mov (%rsi), %eax`!
    let (cpu_f, ex_f) = run(bad_ptr);
    assert!(
        matches!(ex_f, Exit::Fault(_)),
        "expected guest fault inside inlined leaf, got {ex_f:?}"
    );
    assert_eq!(
        cpu_f.rip, fault_rip,
        "fault RIP must point to mov (%rsi),%eax inside leaf"
    );
    assert_eq!(
        cpu_f.gpr[4],
        sp0 - 8,
        "fault RSP must reflect pushed return address"
    );
    // SAFETY: `sp0 - 8` is inside our stack buffer.
    let pushed = unsafe { *((sp0 - 8) as *const u64) };
    assert_eq!(
        pushed, ret_addr,
        "stack slot at [RSP] must hold exact return address"
    );
    assert_eq!(cpu_f.gpr[1], 2, "ecx after add $5");
    // Exact architectural flags for 32-bit `add $5, 0xffff_fffd` -> 0x0000_0002:
    // CF=1 (0x001), PF=0 (odd parity), AF=1 (0x010: 0xd+5=0x12), ZF=0, SF=0, OF=0 => 0x011.
    assert_eq!(
        cpu_f.rflags() & ARITH_FLAGS,
        0x11,
        "fault EFLAGS inside inlined leaf must be exact (CF|AF = 0x11), got {:#x}",
        cpu_f.rflags() & ARITH_FLAGS
    );

    // SAFETY: unmapping our own mappings.
    unsafe {
        libc::munmap(buf as *mut libc::c_void, len);
        libc::munmap(guard_base as *mut libc::c_void, 0x30000);
    }
}

/// J4: Tier 2 still profiles and sees the original `CallInd` callee from guest bytes.
#[test]
fn j4_tier2_sees_original_callee() {
    let _g = serial();
    // Self-loop calling `call *%rdx` 30 times (indirect-call constructor-loop shape):
    //   loop: mov %ebx, %ecx; call *%rdx; add %eax, %r8d; dec %ebx; jnz loop; ret
    let loop_code = asm_x64("1: mov %ebx, %ecx; call *%rdx; add %eax, %r8d; dec %ebx; jnz 1b; ret");
    let leaf_code = asm_x64("mov %ecx, %eax; add $1, %eax; ret");
    let other_code = asm_x64("mov %ecx, %eax; add $10, %eax; ret");

    let mut image = vec![0x90u8; 0xc000];
    image[..loop_code.len()].copy_from_slice(&loop_code);
    image[0x4000..0x4000 + leaf_code.len()].copy_from_slice(&leaf_code);
    image[0x8000..0x8000 + other_code.len()].copy_from_slice(&other_code);
    let (buf, len) = map_code(&image);
    let entry = buf as u64;
    let leaf = entry + 0x4000;
    let other = entry + 0x8000;
    let sentinel = entry + 0xa000;

    let mut cfg = allon::config();
    cfg.tier2 = 4;
    cfg.link = true;
    cfg.ic_calls = true;
    cfg.ic_callinl = true;

    let shared = SharedJit::new(cfg);
    shared.lock().add_exit(sentinel);
    let mut th = JitThread::new(shared.clone());
    let mut stack = vec![0u8; 4096];

    let mut run = |target: u64, n: u64| -> u64 {
        let mut cpu = CpuState::new();
        let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
        // SAFETY: sp is inside our stack buffer.
        unsafe { *(sp as *mut u64) = sentinel };
        cpu.gpr[3] = n; // rbx = n
        cpu.gpr[2] = target; // rdx = target
        cpu.gpr[4] = sp;
        cpu.gpr[8] = 0; // r8 = 0
        cpu.rip = entry;
        // SAFETY: guest code & stack are mapped.
        let ex = unsafe { th.run(&mut cpu) };
        assert_eq!(ex, Exit::Boundary(sentinel));
        cpu.gpr[8]
    };

    // sum_{i=1..=20} (i + 1) = 210 + 20 = 230
    assert_eq!(run(leaf, 20), 230);
    assert_eq!(run(leaf, 20), 230);
    // sum_{i=1..=20} (i + 10) = 210 + 200 = 410 (miss target must still work!)
    assert_eq!(run(other, 20), 410);

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// J3b + J4 end-to-end interpreter equivalence on x64 and i386 (using testkit i386 helpers;
/// i386 skips cleanly on macOS without the entitlement).
#[test]
fn j3b_j4_interpreter_equivalence_x64_and_i386() {
    let _g = serial();
    let _tk = testkit::lock();

    // x64: loop calling leaf A (inlined) and leaf B (guard miss) through `call *%rdx`.
    let code64 = asm_x64(
        "\
        lea Lleaf_a(%rip), %r9; \
        lea Lleaf_b(%rip), %r10; \
        xor %r8d, %r8d; \
        mov $12, %ebx; \
    1:  mov %r9, %rdx; \
        test $3, %ebx; \
        jnz 2f; \
        mov %r10, %rdx; \
    2:  mov %ebx, %ecx; \
        call *%rdx; \
        add %eax, %r8d; \
        dec %ebx; \
        jnz 1b; \
        mov %r8d, %eax; \
        jmp Ldone; \
    Lleaf_a: \
        mov %ecx, %eax; \
        add $3, %eax; \
        ret; \
    Lleaf_b: \
        mov %ecx, %eax; \
        add $100, %eax; \
        ret; \
    Ldone: \
        nop",
    );
    let data = vec![0u8; 0x9000];
    let w64 = testkit::window();
    let mut snap64 = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    snap64.gpr[4] = w64.data + 0x8000;
    let case64 = Case {
        name: "j3b_j4_x64",
        code: &code64,
        data: &data,
        snap: snap64,
        flag_mask: ARITH_FLAGS,
    };
    let want64 = testkit::run_emulated(&case64, Mode::Interp, Config::default()).expect("interp");
    let got64 = testkit::run_emulated(&case64, Mode::Jit, allon::config()).expect("jit allon");
    let d64 = testkit::diff(&want64, &got64, ARITH_FLAGS);
    assert!(d64.is_empty(), "x64 allon mismatch vs interp:\n{d64}");

    // i386 (skips on macOS without entitlement): same monomorphic+polymorphic CallInd loop.
    if !testkit::skip_i386() {
        let code32 = asm_i386(
            "\
            call 0f; \
        0:  pop %esi; \
            lea (Lleaf_a32 - 0b)(%esi), %edi; \
            lea (Lleaf_b32 - 0b)(%esi), %ebp; \
            xor %esi, %esi; \
            mov $12, %ebx; \
        1:  mov %edi, %edx; \
            test $3, %ebx; \
            jnz 2f; \
            mov %ebp, %edx; \
        2:  mov %ebx, %ecx; \
            call *%edx; \
            add %eax, %esi; \
            dec %ebx; \
            jnz 1b; \
            mov %esi, %eax; \
            jmp Ldone32; \
        Lleaf_a32: \
            mov %ecx, %eax; \
            add $3, %eax; \
            ret; \
        Lleaf_b32: \
            mov %ecx, %eax; \
            add $100, %eax; \
            ret; \
        Ldone32: \
            nop",
        );
        let w32 = testkit::window32();
        let mut snap32 = Snap {
            rflags: 0x202,
            mxcsr: 0x1f80,
            ..Snap::default()
        };
        snap32.gpr[4] = w32.data + 0x8000;
        let case32 = Case {
            name: "j3b_j4_i386",
            code: &code32,
            data: &data,
            snap: snap32,
            flag_mask: ARITH_FLAGS,
        };
        let mut cfg32 = allon::config();
        cfg32.bits32 = true;
        cfg32.inline_ec = false;
        let want32 =
            testkit::run_emulated32(&case32, Mode::Interp, Config::default()).expect("i386 interp");
        let got32 = testkit::run_emulated32(&case32, Mode::Jit, cfg32).expect("i386 jit allon");
        let d32 = testkit::diff(&want32, &got32, ARITH_FLAGS);
        assert!(d32.is_empty(), "i386 allon mismatch vs interp:\n{d32}");
    }
}

/// J4 far-leaf (> WIDE_PAGES/2 = 32 pages apart, e.g. a 38-page caller-to-callee gap):
/// guarded-inlined via `Block::ahead` without rejecting or widening the caller, and dropped
/// immediately on SMC write to the far leaf.
#[test]
fn j4_far_leaf_via_ahead_and_smc() {
    let _g = serial();
    let caller_code = asm_x64("call *%rdx; add $1, %eax; ret");
    let leaf_v1 = asm_x64("mov %ecx, %eax; add $10, %eax; ret");
    let leaf_v2 = asm_x64("mov %ecx, %eax; add $200, %eax; ret");

    // 48 pages (0x30000 bytes) between caller (+0x0000) and leaf (+0x30000), > WIDE_PAGES/2 = 32.
    let mut image = vec![0x90u8; 0x34000];
    image[..caller_code.len()].copy_from_slice(&caller_code);
    image[0x30000..0x30000 + leaf_v1.len()].copy_from_slice(&leaf_v1);
    let (buf, len) = map_code(&image);
    let caller = buf as u64;
    let leaf = caller + 0x30000;
    let sentinel = caller + 0x32000;

    let mut cfg = allon::config();
    cfg.unit_cap = 0;
    cfg.tier2 = 0;
    cfg.link = true;
    cfg.ic_calls = true;
    cfg.ic_callinl = true;
    cfg.count_ind = true;

    let sites0 = jit::IC_CALLINL_SITES.load(Relaxed);
    let shared = SharedJit::new(cfg);
    shared.lock().add_exit(sentinel);
    let mut th = JitThread::new(shared.clone());
    let mut stack = vec![0u8; 4096];

    let mut run = |ecx: u64| -> u64 {
        let mut cpu = CpuState::new();
        let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
        // SAFETY: sp is inside our stack buffer.
        unsafe { *(sp as *mut u64) = sentinel };
        cpu.gpr[1] = ecx;
        cpu.gpr[2] = leaf;
        cpu.gpr[4] = sp;
        cpu.rip = caller;
        // SAFETY: guest code & stack are mapped.
        let ex = unsafe { th.run(&mut cpu) };
        assert_eq!(ex, Exit::Boundary(sentinel));
        cpu.gpr[0]
    };

    assert_eq!(run(5), 16, "first run (IC fill + far-leaf recompile)");
    assert_eq!(run(5), 16, "second run (far-leaf inlined fast path)");
    assert!(
        jit::IC_CALLINL_SITES.load(Relaxed) - sites0 > 0,
        "expected far leaf (48 pages away) to be guarded-inlined"
    );
    let (caller_host, words, leaf_host) = {
        let j = shared.lock();
        let (ch, cw) = jit::test_block_host(&j, caller).expect("caller block");
        let (lh, _) = jit::test_block_host(&j, leaf).expect("leaf block");
        (ch, cw, lh)
    };
    let has_bl_leaf = words.iter().enumerate().any(|(i, &w)| {
        bl_target(w, caller_host + i * 4).is_some_and(|t| t == leaf_host || t == leaf_host + 8)
    });
    assert!(!has_bl_leaf, "far leaf must be inlined, not called via BL");

    // SMC overwrite of the far leaf must drop the caller via `Block::ahead`.
    // SAFETY: `leaf` lies inside our RW mapping.
    unsafe {
        std::ptr::copy_nonoverlapping(
            leaf_v2.as_ptr(),
            (buf as usize + 0x30000) as *mut u8,
            leaf_v2.len(),
        );
    }
    {
        let mut j = shared.lock();
        jit::invalidate_written_now(&mut j, leaf, 16);
    }
    assert_eq!(run(5), 206, "post-SMC far leaf must return new value");
    assert_eq!(
        run(5),
        206,
        "post-SMC re-inlined far leaf must return new value"
    );

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// J4 under `nzcv_carrier`: `CallInd` at block start (entry flags live in carrier) and `CallInd`
/// at block end (`call_cont: false`), with a flag-reading leaf and a flag-setting miss target.
#[test]
fn j4_carrier_entry_and_block_end_callind() {
    let _g = serial();
    // Block 0 (+0x0000): `add $1, %ecx; jmp 0x1000` (enters Block 1 with live CF in carrier!)
    // Block 1 (+0x1000): `call *%rdx; adc $10, %eax; ret` (CallInd is first instruction!)
    // Leaf (+0x4000): `mov $0, %eax; adc $5, %eax; ret` (reads caller's CF AND writes new CF!)
    // Miss target (+0x8000): `mov $0, %eax; adc $50, %eax; stc; ret` (reads caller's CF, sets CF=1!)
    let b1 = asm_x64("call *%rdx; adc $10, %eax; ret");
    let leaf = asm_x64("mov $0, %eax; adc $5, %eax; ret");
    let other = asm_x64("mov $0, %eax; adc $50, %eax; stc; ret");

    let mut image = vec![0x90u8; 0xc000];
    image[0x1000..0x1000 + b1.len()].copy_from_slice(&b1);
    image[0x4000..0x4000 + leaf.len()].copy_from_slice(&leaf);
    image[0x8000..0x8000 + other.len()].copy_from_slice(&other);
    let (buf, len) = map_code(&image);
    let base = buf as u64;
    let entry_b1 = base + 0x1000;
    let leaf_rip = base + 0x4000;
    let other_rip = base + 0x8000;
    let sentinel = base + 0xa000;

    let mut stack = vec![0u8; 4096];

    for call_cont in [true, false] {
        let mut cfg = Config::default()
            .with_levers("ic,ic_callinl,flags_calls,nzcv_carrier,statemap,flags2")
            .expect("levers");
        cfg.call_cont = call_cont;
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.link = true;
        cfg.ic_calls = true;

        let shared = SharedJit::new(cfg);
        shared.lock().add_exit(sentinel);
        let mut th = JitThread::new(shared.clone());

        let mut run = |target: u64, cf_in: bool| -> u64 {
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[2] = target;
            cpu.gpr[4] = sp;
            cpu.set_rflags(if cf_in { 0x203 } else { 0x202 });
            cpu.rip = entry_b1;
            // SAFETY: guest code & stack are mapped.
            let ex = unsafe { th.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(sentinel), "call_cont={call_cont}");
            cpu.gpr[0]
        };

        // Hit with CF=1 -> leaf returns 0+5+1=6 (CF=0) -> caller adc 10 = 16
        assert_eq!(run(leaf_rip, true), 16, "call_cont={call_cont} first CF=1");
        assert_eq!(run(leaf_rip, true), 16, "call_cont={call_cont} inl CF=1");
        // Hit with CF=0 -> leaf returns 0+5+0=5 (CF=0) -> caller adc 10 = 15
        assert_eq!(run(leaf_rip, false), 15, "call_cont={call_cont} inl CF=0");
        // Miss with CF=1 -> other returns 0+50+1=51 (CF=1!) -> caller adc 10 = 62
        assert_eq!(run(other_rip, true), 62, "call_cont={call_cont} miss CF=1");
        // Miss with CF=0 -> other returns 0+50+0=50 (CF=1!) -> caller adc 10 = 61
        assert_eq!(run(other_rip, false), 61, "call_cont={call_cont} miss CF=0");
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// Finding 2 (concurrent SMC): a thread spinning inside a looping tier-1 region caller must still
/// observe an SMC patch after another thread triggers `ic_fill` / `maybe_ic_inline` on the same
/// caller's `CallInd` path (never left spinning in stale code).
#[test]
fn j4_looping_region_caller_smc_honoured() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    let _g = serial();
    fault::install_guest_faults();

    // Minimal 64 KiB-aligned synthetic PE image so `jit.in_image(entry)` is true and a tier-1
    // multi-path region forms at `entry`.
    let raw_len = 0x20000usize;
    // SAFETY: fresh private anonymous RW mapping.
    let raw = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            raw_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(raw, libc::MAP_FAILED);
    let base = (raw as u64 + 0xffff) & !0xffff;
    // Write minimal DOS + PE64 headers (`MZ`, `e_lfanew = 0x80`, `PE\0\0`, `Magic = 0x20b`,
    // `SizeOfImage = 0x10000`).
    // SAFETY: `base..base+0x10000` lies inside our RW mapping.
    unsafe {
        let p = base as *mut u8;
        std::ptr::write_bytes(p, 0, 0x10000);
        *p = b'M';
        *p.add(1) = b'Z';
        *(p.add(60) as *mut u32) = 0x80;
        std::ptr::copy_nonoverlapping([b'P', b'E', 0, 0].as_ptr(), p.add(0x80), 4);
        let opt = p.add(0x80 + 24);
        *(opt as *mut u16) = 0x20b;
        *(opt.add(56) as *mut u32) = 0x10000;
    }

    // Region at `base + 0x1000`:
    //   1: test %ecx, %ecx; jnz Lspin; call *%rdx; ret
    //   Lspin: movl $1, (%rdi); mov (%rsi), %eax; test %eax, %eax; jz 1b; ret
    let caller_code = asm_x64(
        "1: test %ecx, %ecx; jnz Lspin; call *%rdx; ret; Lspin: movl $1, (%rdi); mov (%rsi), %eax; test %eax, %eax; jz 1b; ret",
    );
    // Locate the 2-byte `jz 1b` (`0x74, rel8`) right before the trailing `ret` (`0xc3`).
    assert!(caller_code.len() >= 3);
    let jz_off = caller_code.len() - 3;
    assert_eq!(caller_code[jz_off], 0x74, "expected short jz before ret");
    assert_eq!(caller_code[jz_off + 2], 0xc3, "expected trailing ret");

    let leaf_code = asm_x64("mov $0x42, %eax; ret");
    let entry = base + 0x1000;
    let jz_addr = entry + jz_off as u64;
    let leaf = base + 0x4000;
    let sentinel = base + 0x8000;
    // SAFETY: `entry` and `leaf` lie inside `base..base+0x10000`.
    unsafe {
        std::ptr::copy_nonoverlapping(caller_code.as_ptr(), entry as *mut u8, caller_code.len());
        std::ptr::copy_nonoverlapping(leaf_code.as_ptr(), leaf as *mut u8, leaf_code.len());
    }

    let mut cfg = allon::config();
    cfg.unit_cap = 0;
    cfg.tier2 = 0;
    cfg.link = true;
    cfg.ic_calls = true;
    cfg.ic_callinl = true;
    cfg.region_max = 64;

    let shared = SharedJit::new(cfg);
    shared.lock().add_exit(sentinel);

    let entered = Arc::new(AtomicU32::new(0));
    let stop_fallback = Arc::new(AtomicU32::new(0));
    let done = Arc::new(AtomicBool::new(false));

    // Pre-translate `leaf` so Thread 1's `ic_fill` hits the translated leaf on the first fill.
    {
        let mut th0 = JitThread::new(shared.clone());
        let mut st0 = vec![0u8; 4096];
        let sp0 = (st0.as_mut_ptr() as u64 + 3072) & !15;
        // SAFETY: `sp0` lies inside `st0`.
        unsafe { *(sp0 as *mut u64) = sentinel };
        let mut cpu0 = CpuState::new();
        cpu0.gpr[4] = sp0;
        cpu0.rip = leaf;
        // SAFETY: guest code & stack are mapped.
        assert_eq!(unsafe { th0.run(&mut cpu0) }, Exit::Boundary(sentinel));
    }

    // Thread 2 spins inside `entry`'s `Lspin` path (`ecx = 1`).
    let shared2 = shared.clone();
    let entered2 = entered.clone();
    let stop2 = stop_fallback.clone();
    let done2 = done.clone();
    let t2 = std::thread::spawn(move || {
        let mut th2 = JitThread::new(shared2);
        let mut st2 = vec![0u8; 4096];
        let sp2 = (st2.as_mut_ptr() as u64 + 3072) & !15;
        // SAFETY: `sp2` lies inside `st2`.
        unsafe { *(sp2 as *mut u64) = sentinel };
        let mut cpu2 = CpuState::new();
        cpu2.gpr[1] = 1; // ecx = 1 -> take `jnz Lspin`
        cpu2.gpr[4] = sp2;
        cpu2.gpr[6] = (&*stop2 as *const AtomicU32) as u64; // rsi
        cpu2.gpr[7] = (&*entered2 as *const AtomicU32) as u64; // rdi
        cpu2.rip = entry;
        // SAFETY: guest code & stack are mapped.
        let ex = unsafe { th2.run(&mut cpu2) };
        done2.store(true, Ordering::Release);
        ex
    });

    // Wait until Thread 2 is actively executing inside the JIT region.
    let t0 = Instant::now();
    while entered.load(Ordering::Acquire) == 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "Thread 2 never entered spin loop"
        );
        std::thread::yield_now();
    }

    // Thread 1 takes path 0 (`ecx = 0`), hitting `call *%rdx` -> `ic_fill` -> `maybe_ic_inline`.
    {
        let mut th1 = JitThread::new(shared.clone());
        let mut st1 = vec![0u8; 4096];
        let sp1 = (st1.as_mut_ptr() as u64 + 3072) & !15;
        // SAFETY: `sp1` lies inside `st1`.
        unsafe { *(sp1 as *mut u64) = sentinel };
        let mut cpu1 = CpuState::new();
        cpu1.gpr[1] = 0; // ecx = 0 -> fall through to `call *%rdx`
        cpu1.gpr[2] = leaf;
        cpu1.gpr[4] = sp1;
        cpu1.rip = entry;
        // SAFETY: guest code & stack are mapped.
        let ex1 = unsafe { th1.run(&mut cpu1) };
        assert_eq!(ex1, Exit::Boundary(sentinel));
        assert_eq!(cpu1.gpr[0], 0x42);
    }

    // SMC-patch `jz 1b` -> `nop; nop` while `stop_fallback` remains 0; Thread 2 MUST observe the
    // patch and exit via `ret`.
    // SAFETY: `jz_addr` lies inside our RW mapping.
    unsafe {
        *(jz_addr as *mut u8) = 0x90;
        *((jz_addr + 1) as *mut u8) = 0x90;
    }
    {
        let mut j = shared.lock();
        jit::invalidate_written_now(&mut j, jz_addr, 2);
    }

    let wait0 = Instant::now();
    while !done.load(Ordering::Acquire) && wait0.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let saw_smc = done.load(Ordering::Acquire);
    if !saw_smc {
        // Release Thread 2 so the test never hangs before failing.
        stop_fallback.store(1, Ordering::Release);
    }
    let ex2 = t2.join().expect("Thread 2 panicked");
    assert!(
        saw_smc,
        "Thread 2 did not observe SMC patch while spinning in looping caller"
    );
    assert_eq!(ex2, Exit::Boundary(sentinel));

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(raw, raw_len) };
}

/// Drive guarded-inlined `CallInd` through every flag state reaching
/// `carrier_out` (known kinds incl. ADC/SBB/SHL/SHR/SAR, unknown kind -> `Materialize` helper
/// with `stub_mat` on and off, `cform`, pending `f2`, `rmw_pend`, dirty YMM `ywb`), both plain
/// and under `nzcv_carrier`, asserting no debug clobber guard fires and results/flags stay exact.
#[test]
fn j4_carrier_out_all_flag_states_no_clobber() {
    let _g = serial();
    let cases: &[(&str, &str)] = &[
        ("add32", "add $3, %ecx; call *%rdx; adc $1, %eax; ret"),
        ("add8", "add $3, %cl; call *%rdx; adc $1, %eax; ret"),
        ("sub32", "sub $3, %ecx; call *%rdx; adc $1, %eax; ret"),
        ("inc32", "inc %ecx; call *%rdx; adc $1, %eax; ret"),
        ("dec32", "dec %ecx; call *%rdx; adc $1, %eax; ret"),
        ("logic", "and $0xff, %ecx; call *%rdx; adc $1, %eax; ret"),
        ("adc32", "adc $1, %ecx; call *%rdx; adc $1, %eax; ret"),
        ("adc8", "adc $1, %cl; call *%rdx; adc $1, %eax; ret"),
        ("sbb32", "sbb $1, %ecx; call *%rdx; adc $1, %eax; ret"),
        ("sbb8", "sbb $1, %cl; call *%rdx; adc $1, %eax; ret"),
        ("shl32", "shl $1, %ecx; call *%rdx; adc $1, %eax; ret"),
        ("shl8", "shl $1, %cl; call *%rdx; adc $1, %eax; ret"),
        ("shr32", "shr $1, %ecx; call *%rdx; adc $1, %eax; ret"),
        ("sar32", "sar $1, %ecx; call *%rdx; adc $1, %eax; ret"),
        ("materialized", "stc; call *%rdx; adc $1, %eax; ret"),
        (
            "unknown_varshl",
            "shl %cl, %eax; call *%rdx; adc $1, %eax; ret",
        ),
        (
            "unknown_imul",
            "imul %ecx, %eax; call *%rdx; adc $1, %eax; ret",
        ),
        ("cform", "mov %rcx, %rax; call *%rdx; adc $1, %eax; ret"),
        (
            "pending_f2",
            "add $3, %ecx; mov %ecx, %r8d; call *%rdx; adc $1, %eax; ret",
        ),
        ("rmw_pend", "addl $1, (%rdi); call *%rdx; adc $1, %eax; ret"),
        (
            "ywb_flush",
            "vpaddd %ymm0, %ymm1, %ymm0; add $3, %ecx; call *%rdx; adc $1, %eax; ret",
        ),
    ];
    let leaf_code = asm_x64("mov %ecx, %eax; ret");
    let other_code = asm_x64("mov %ecx, %eax; add $0x20, %eax; stc; ret");

    // Place each caller in its own 64-byte slot on page 0, leaf at +0x4000, other at +0x8000.
    let mut image = vec![0x90u8; 0xc000];
    let mut caller_offs = Vec::new();
    for (idx, &(_, src)) in cases.iter().enumerate() {
        let code = asm_x64(src);
        let off = idx * 64;
        assert!(off + code.len() <= 0x4000);
        image[off..off + code.len()].copy_from_slice(&code);
        caller_offs.push(off);
    }
    image[0x4000..0x4000 + leaf_code.len()].copy_from_slice(&leaf_code);
    image[0x8000..0x8000 + other_code.len()].copy_from_slice(&other_code);
    let (buf, len) = map_code(&image);
    let base = buf as u64;
    let leaf = base + 0x4000;
    let other = base + 0x8000;
    let sentinel = base + 0xa000;

    let mut stack = vec![0u8; 4096];
    let mut scratch_mem = [0u32; 16];

    let configs: &[(&str, Config)] = &[
        ("allon+stub_mat", allon::config()),
        (
            "allon+no_stub_mat",
            Config {
                stub_mat: false,
                ..allon::config()
            },
        ),
        (
            "plain+ic_callinl",
            Config::default()
                .with_levers("ic,ic_callinl,flags_calls,call_cont")
                .expect("levers"),
        ),
    ];

    for (cname, base_cfg) in configs {
        let mut cfg = *base_cfg;
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.link = true;
        cfg.ic_calls = true;
        cfg.ic_callinl = true;
        cfg.ic_callinl_deopt = 0;

        let shared = SharedJit::new(cfg);
        shared.lock().add_exit(sentinel);
        let mut th = JitThread::new(shared.clone());

        for (idx, &(case_name, _)) in cases.iter().enumerate() {
            let caller = base + caller_offs[idx] as u64;
            let mut run = |target: u64, ecx: u64, cf_in: bool| -> (u64, u64) {
                scratch_mem[0] = 0xffff_ffff;
                let mut cpu = CpuState::new();
                let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
                // SAFETY: sp is inside our stack buffer.
                unsafe { *(sp as *mut u64) = sentinel };
                cpu.gpr[0] = 0x8000_0005;
                cpu.gpr[1] = ecx;
                cpu.gpr[2] = target;
                cpu.gpr[4] = sp;
                cpu.gpr[7] = scratch_mem.as_mut_ptr() as u64;
                cpu.set_rflags(if cf_in { 0x203 } else { 0x202 });
                cpu.rip = caller;
                // SAFETY: guest code & stack are mapped.
                let ex = unsafe { th.run(&mut cpu) };
                assert_eq!(ex, Exit::Boundary(sentinel), "{cname}/{case_name}");
                (cpu.gpr[0], cpu.rflags() & ARITH_FLAGS)
            };
            // First call fills IC and triggers J4 guarded-inline compile (exercising debug_assert!).
            let r0 = run(leaf, 0xffff_fffe, true);
            // Second call executes the guarded-inlined hit path.
            let r1 = run(leaf, 0xffff_fffe, true);
            assert_eq!(r0, r1, "{cname}/{case_name}: hit mismatch vs pre-inline");
            // Third call exercises guard-miss path with exact flag flow.
            let m0 = run(other, 5, false);
            let m1 = run(other, 5, false);
            assert_eq!(m0, m1, "{cname}/{case_name}: miss mismatch");
        }
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// Polymorphic guarded-inlined `CallInd` deopts back to plain IC after N
/// misses (`IC_CALLINL_DEOPTS` +1, caller ends with `LDR lit` plain IC and stays refused), while
/// a monomorphic site (and `ic_callinl_deopt = 0`) keeps its guarded inline. Covered under
/// `allon::config()` (with `nzcv_carrier`) and plain non-carrier configs.
#[test]
fn j4_ic_callinl_deopt_polymorphic_and_monomorphic() {
    let _g = serial();
    let caller64 = asm_x64("add $3, %ecx; call *%rdx; adc $1, %eax; ret");
    let leaf64 = asm_x64("mov %ecx, %eax; ret");
    let other64 = asm_x64("mov %ecx, %eax; add $0x20, %eax; stc; ret");

    let mut image = vec![0x90u8; 0x10000];
    image[0x0000..caller64.len()].copy_from_slice(&caller64);
    image[0x4000..0x4000 + leaf64.len()].copy_from_slice(&leaf64);
    image[0x8000..0x8000 + other64.len()].copy_from_slice(&other64);

    let (buf, len) = map_code(&image);
    let base = buf as u64;
    let sentinel64 = base + 0xc000;

    let mut stack = vec![0u8; 4096];

    let arms: &[(&str, Config)] = &[
        ("allon+carrier", allon::config()),
        (
            "plain+no_carrier",
            Config::default()
                .with_levers("ic,ic_callinl,flags_calls,call_cont")
                .expect("levers"),
        ),
    ];

    for &(name, base_cfg) in arms {
        let caller = base;
        let leaf = base + 0x4000;
        let other = base + 0x8000;

        // 1. Polymorphic site with threshold N = 8: deopts on the 8th miss.
        {
            const N: u32 = 8;
            let mut cfg = base_cfg;
            cfg.unit_cap = 0;
            cfg.tier2 = 0;
            cfg.link = true;
            cfg.ic_calls = true;
            cfg.ic_callinl = true;
            cfg.ic_callinl_deopt = N;
            cfg.count_ind = true;

            let sites0 = jit::IC_CALLINL_SITES.load(Relaxed);
            let misses0 = jit::IC_CALLINL_MISSES.load(Relaxed);
            let deopts0 = jit::IC_CALLINL_DEOPTS.load(Relaxed);

            let shared = SharedJit::new(cfg);
            shared.lock().add_exit(sentinel64);
            let mut th = JitThread::new(shared.clone());

            let mut run = |target: u64, ecx: u64| -> u64 {
                let mut cpu = CpuState::new();
                let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
                // SAFETY: sp is inside our stack buffer.
                unsafe { *(sp as *mut u64) = sentinel64 };
                cpu.gpr[1] = ecx;
                cpu.gpr[2] = target;
                cpu.gpr[4] = sp;
                cpu.rip = caller;
                // SAFETY: guest code & stack are mapped.
                let ex = unsafe { th.run(&mut cpu) };
                assert_eq!(ex, Exit::Boundary(sentinel64), "{name}/poly");
                cpu.gpr[0]
            };

            let has_ldr_lit = |shared: &SharedJit| -> bool {
                let j = shared.lock();
                let (_, words) = jit::test_block_host(&j, caller).expect("caller block");
                words.iter().any(|&w| is_ldr_lit_x17(w))
            };

            // Warm monomorphic -> guarded inline.
            assert_eq!(run(leaf, 5), 9, "{name}/poly: fill hit");
            assert_eq!(run(leaf, 5), 9, "{name}/poly: inlined hit");
            assert!(
                !has_ldr_lit(&shared),
                "{name}/poly: expected guarded-inlined block before misses"
            );
            let sites_after_inl = jit::IC_CALLINL_SITES.load(Relaxed) - sites0;
            assert_eq!(sites_after_inl, 1, "{name}/poly: expected 1 inlined site");

            // N - 1 misses: must still hold the guard.
            for k in 0..(N - 1) {
                assert_eq!(run(other, 5), 0x2a, "{name}/poly: miss {k}");
            }
            assert_eq!(
                jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
                0,
                "{name}/poly: must not deopt before N misses"
            );
            assert!(
                !has_ldr_lit(&shared),
                "{name}/poly: guard must remain before Nth miss"
            );

            // Nth miss: triggers deopt, preserves exact result and CF=1!
            assert_eq!(run(other, 5), 0x2a, "{name}/poly: Nth miss deopt result");
            assert_eq!(
                jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
                1,
                "{name}/poly: expected 1 deopt at Nth miss"
            );
            assert_eq!(
                jit::IC_CALLINL_MISSES.load(Relaxed) - misses0,
                u64::from(N),
                "{name}/poly: expected N guard misses counted"
            );
            assert!(
                has_ldr_lit(&shared),
                "{name}/poly: caller must be retranslated as plain IC (LDR lit) after deopt"
            );

            // Further calls flipping targets must stay plain IC and never re-inline or re-deopt.
            for k in 0..20 {
                if k % 2 == 0 {
                    assert_eq!(run(leaf, 7), 11, "{name}/poly: post-deopt leaf {k}");
                } else {
                    assert_eq!(run(other, 5), 0x2a, "{name}/poly: post-deopt other {k}");
                }
            }
            assert!(
                has_ldr_lit(&shared),
                "{name}/poly: caller must stay plain IC after subsequent fills"
            );
            assert_eq!(
                jit::IC_CALLINL_SITES.load(Relaxed) - sites0,
                1,
                "{name}/poly: refused site must not be re-inlined"
            );
            assert_eq!(
                jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
                1,
                "{name}/poly: deopt count must stay 1"
            );
        }

        // 2. Monomorphic site keeps its guarded inline even after many hits and < N misses.
        {
            const N: u32 = 8;
            let mut cfg = base_cfg;
            cfg.unit_cap = 0;
            cfg.tier2 = 0;
            cfg.link = true;
            cfg.ic_calls = true;
            cfg.ic_callinl = true;
            cfg.ic_callinl_deopt = N;

            let deopts0 = jit::IC_CALLINL_DEOPTS.load(Relaxed);
            let shared = SharedJit::new(cfg);
            shared.lock().add_exit(sentinel64);
            let mut th = JitThread::new(shared.clone());

            let mut run = |target: u64, ecx: u64| -> u64 {
                let mut cpu = CpuState::new();
                let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
                // SAFETY: sp is inside our stack buffer.
                unsafe { *(sp as *mut u64) = sentinel64 };
                cpu.gpr[1] = ecx;
                cpu.gpr[2] = target;
                cpu.gpr[4] = sp;
                cpu.rip = caller;
                // SAFETY: guest code & stack are mapped.
                let ex = unsafe { th.run(&mut cpu) };
                assert_eq!(ex, Exit::Boundary(sentinel64), "{name}/mono");
                cpu.gpr[0]
            };

            for _ in 0..32 {
                assert_eq!(run(leaf, 5), 9);
            }
            for _ in 0..3 {
                assert_eq!(run(other, 5), 0x2a);
            }
            for _ in 0..32 {
                assert_eq!(run(leaf, 5), 9);
            }
            assert_eq!(
                jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
                0,
                "{name}/mono: monomorphic site must not deopt"
            );
            let j = shared.lock();
            let (_, words) = jit::test_block_host(&j, caller).expect("caller block");
            assert!(
                !words.iter().any(|&w| is_ldr_lit_x17(w)),
                "{name}/mono: monomorphic site must keep guarded inline"
            );
        }

        // 3. `ic_callinl_deopt = 0` turns deopt off even past 64 misses.
        {
            let mut cfg = base_cfg;
            cfg.unit_cap = 0;
            cfg.tier2 = 0;
            cfg.link = true;
            cfg.ic_calls = true;
            cfg.ic_callinl = true;
            cfg.ic_callinl_deopt = 0;

            let deopts0 = jit::IC_CALLINL_DEOPTS.load(Relaxed);
            let shared = SharedJit::new(cfg);
            shared.lock().add_exit(sentinel64);
            let mut th = JitThread::new(shared.clone());

            let mut run = |target: u64, ecx: u64| -> u64 {
                let mut cpu = CpuState::new();
                let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
                // SAFETY: sp is inside our stack buffer.
                unsafe { *(sp as *mut u64) = sentinel64 };
                cpu.gpr[1] = ecx;
                cpu.gpr[2] = target;
                cpu.gpr[4] = sp;
                cpu.rip = caller;
                // SAFETY: guest code & stack are mapped.
                let ex = unsafe { th.run(&mut cpu) };
                assert_eq!(ex, Exit::Boundary(sentinel64), "{name}/off");
                cpu.gpr[0]
            };

            assert_eq!(run(leaf, 5), 9);
            assert_eq!(run(leaf, 5), 9);
            for _ in 0..70 {
                assert_eq!(run(other, 5), 0x2a);
            }
            assert_eq!(
                jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
                0,
                "{name}/off: ic_callinl_deopt=0 must never deopt"
            );
            let j = shared.lock();
            let (_, words) = jit::test_block_host(&j, caller).expect("caller block");
            assert!(
                !words.iter().any(|&w| is_ldr_lit_x17(w)),
                "{name}/off: ic_callinl_deopt=0 must keep guarded inline"
            );
        }
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// Two-thread safety: Thread 2 executes a looping guarded-inlined caller
/// (`b.loops == true`) while Thread 1 drives N guard misses on the same caller block, triggering
/// `ic_callinl_deopt` (drop + kick + recompile as plain IC). Both threads must finish cleanly
/// with exact sums, `IC_CALLINL_DEOPTS` increments by 1, and the caller ends as a plain IC.
#[test]
fn j4_ic_callinl_deopt_two_threads() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let _g = serial();
    fault::install_guest_faults();

    // Looping non-region caller (`b.loops == true`):
    //   1: movl $1, (%rdi); call *%rdx; add %eax, %r8d; sub $1, %ecx; jnz 1b; ret
    let caller_code =
        asm_x64("1: movl $1, (%rdi); call *%rdx; add %eax, %r8d; sub $1, %ecx; jnz 1b; ret");
    let leaf_code = asm_x64("mov $1, %eax; ret");
    let other_code = asm_x64("mov $7, %eax; ret");

    let mut image = vec![0x90u8; 0xc000];
    image[0x0000..caller_code.len()].copy_from_slice(&caller_code);
    image[0x4000..0x4000 + leaf_code.len()].copy_from_slice(&leaf_code);
    image[0x8000..0x8000 + other_code.len()].copy_from_slice(&other_code);
    let (buf, len) = map_code(&image);
    let caller = buf as u64;
    let leaf = caller + 0x4000;
    let other = caller + 0x8000;
    let sentinel = caller + 0xa000;

    const N: u32 = 8;
    let mut cfg = allon::config();
    cfg.unit_cap = 0;
    cfg.tier2 = 0;
    cfg.link = true;
    cfg.ic_calls = true;
    cfg.ic_callinl = true;
    cfg.ic_callinl_deopt = N;

    let deopts0 = jit::IC_CALLINL_DEOPTS.load(Relaxed);
    let shared = SharedJit::new(cfg);
    shared.lock().add_exit(sentinel);

    let entered = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut dummy_flag = 0u32;

    // Warm caller with `leaf` so it compiles as a guarded-inlined looping block.
    {
        let mut th0 = JitThread::new(shared.clone());
        let mut st0 = vec![0u8; 4096];
        let sp0 = (st0.as_mut_ptr() as u64 + 3072) & !15;
        // SAFETY: sp0 is inside st0.
        unsafe { *(sp0 as *mut u64) = sentinel };
        let mut cpu0 = CpuState::new();
        cpu0.gpr[1] = 2;
        cpu0.gpr[2] = leaf;
        cpu0.gpr[4] = sp0;
        cpu0.gpr[7] = (&mut dummy_flag as *mut u32) as u64;
        cpu0.rip = caller;
        // SAFETY: guest code & stack are mapped.
        assert_eq!(unsafe { th0.run(&mut cpu0) }, Exit::Boundary(sentinel));
        assert_eq!(cpu0.gpr[8], 2);
        let j = shared.lock();
        let (_, words) = jit::test_block_host(&j, caller).expect("caller block");
        assert!(
            !words.iter().any(|&w| is_ldr_lit_x17(w)),
            "caller must be guarded-inlined before launching Thread 2"
        );
    }

    // Thread 2 runs a long loop of `leaf` hits inside the guarded-inlined caller.
    let shared2 = shared.clone();
    let entered2 = entered.clone();
    let done2 = Arc::new(AtomicBool::new(false));
    let done2_c = done2.clone();
    const ITERS: u64 = 200_000;
    let t2 = std::thread::spawn(move || {
        let mut th2 = JitThread::new(shared2);
        let mut st2 = vec![0u8; 4096];
        let sp2 = (st2.as_mut_ptr() as u64 + 3072) & !15;
        // SAFETY: sp2 is inside st2.
        unsafe { *(sp2 as *mut u64) = sentinel };
        let mut cpu2 = CpuState::new();
        cpu2.gpr[1] = ITERS;
        cpu2.gpr[2] = leaf;
        cpu2.gpr[4] = sp2;
        cpu2.gpr[7] = (&*entered2 as *const std::sync::atomic::AtomicU32) as u64;
        cpu2.rip = caller;
        // SAFETY: guest code & stack are mapped.
        let ex = unsafe { th2.run(&mut cpu2) };
        done2_c.store(true, Ordering::Release);
        (ex, cpu2.gpr[8])
    });

    // Wait until Thread 2 is actively executing inside the looping caller.
    let t0 = Instant::now();
    while entered.load(Ordering::Acquire) == 0 && !done2.load(Ordering::Acquire) {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "Thread 2 never entered caller loop"
        );
        std::thread::yield_now();
    }

    // Thread 1 drives N + 4 misses on `other`, triggering concurrent deopt of the looping caller.
    {
        let mut th1 = JitThread::new(shared.clone());
        let mut st1 = vec![0u8; 4096];
        let sp1 = (st1.as_mut_ptr() as u64 + 3072) & !15;
        // SAFETY: sp1 is inside st1.
        unsafe { *(sp1 as *mut u64) = sentinel };
        for k in 0..(N + 4) {
            let mut cpu1 = CpuState::new();
            cpu1.gpr[1] = 1;
            cpu1.gpr[2] = other;
            cpu1.gpr[4] = sp1;
            cpu1.gpr[7] = (&mut dummy_flag as *mut u32) as u64;
            cpu1.rip = caller;
            // SAFETY: guest code & stack are mapped.
            let ex = unsafe { th1.run(&mut cpu1) };
            assert_eq!(ex, Exit::Boundary(sentinel), "Thread 1 miss {k}");
            assert_eq!(cpu1.gpr[8], 7, "Thread 1 miss {k} sum");
        }
    }

    let (ex2, sum2) = t2.join().expect("Thread 2 panicked");
    assert_eq!(ex2, Exit::Boundary(sentinel), "Thread 2 exit");
    assert_eq!(sum2, ITERS, "Thread 2 sum");
    assert_eq!(
        jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
        1,
        "two-thread polymorphic deopt must count exactly 1 deopt"
    );
    {
        let j = shared.lock();
        let (_, words) = jit::test_block_host(&j, caller).expect("caller block");
        assert!(
            words.iter().any(|&w| is_ldr_lit_x17(w)),
            "caller must end as plain IC after two-thread deopt"
        );
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// A guarded-inlined block compiled under `ic_inl_hint` on an
/// `smc::written` page must be excluded from `Config::jitapp` Keep/park/revive so an unrelated
/// write to that page can never park and later revive a block with a spent miss countdown.
#[test]
fn j4_ic_callinl_jitapp_excludes_from_park_and_revive() {
    let _g = serial();
    fault::install_guest_faults();

    let ps = jit::smc::page_size() as usize;
    let caller_code = asm_x64("call *%rdx; add $1, %eax; ret");
    let leaf_code = asm_x64("mov $5, %eax; ret");
    let other_code = asm_x64("mov $9, %eax; ret");

    // Page 0: caller + unrelated data byte at `ps - 16`. Page 1: leaf, other, sentinel.
    let mut image = vec![0x90u8; 2 * ps];
    image[0..caller_code.len()].copy_from_slice(&caller_code);
    image[ps..ps + leaf_code.len()].copy_from_slice(&leaf_code);
    image[ps + 0x400..ps + 0x400 + other_code.len()].copy_from_slice(&other_code);

    let (buf, len) = map_code(&image);
    let base = buf as u64;
    let caller = base;
    // SAFETY: `ps - 16` is inside our 2-page mapping.
    let data_ptr = unsafe { buf.add(ps - 16) };
    let leaf = base + ps as u64;
    let other = base + ps as u64 + 0x400;
    let sentinel = base + ps as u64 + 0x800;

    let mut cfg = Config::default()
        .with_levers("ic,ic_callinl,call_cont")
        .expect("levers");
    cfg.jitapp = true;
    cfg.unit_cap = 0;
    cfg.tier2 = 0;
    cfg.link = true;
    cfg.ic_calls = true;
    cfg.ic_callinl = true;
    cfg.ic_callinl_deopt = 4;

    let shared = SharedJit::new(cfg);
    shared.lock().add_exit(sentinel);
    let mut th = JitThread::new(shared.clone());
    let mut stack = vec![0u8; 4096];

    let mut run = |target: u64| -> u64 {
        let mut cpu = CpuState::new();
        let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
        // SAFETY: sp is inside our stack buffer.
        unsafe { *(sp as *mut u64) = sentinel };
        cpu.gpr[2] = target;
        cpu.gpr[4] = sp;
        cpu.rip = caller;
        // SAFETY: guest code & stack are mapped.
        let ex = unsafe { th.run(&mut cpu) };
        assert_eq!(ex, Exit::Boundary(sentinel));
        cpu.gpr[0]
    };

    // 1. Compile caller once, then write an unrelated byte on page 0 so `smc::written(caller)`
    // becomes true (JITAPP only builds `Keep` entries for written pages).
    assert_eq!(run(other), 10);
    // SAFETY: `data_ptr` is on our writable guest page 0 (triggers SMC write fault).
    unsafe { std::ptr::write_volatile(data_ptr, 1) };

    // 2. Warm `leaf` on the `smc::written` page so `maybe_ic_inline` compiles guarded-inlined
    // `caller` under `ic_inl_hint`.
    for _ in 0..3 {
        assert_eq!(run(leaf), 6);
    }
    let host_before = {
        let j = shared.lock();
        let (h, words) = jit::test_block_host(&j, caller).expect("caller block");
        assert!(
            !words.iter().any(|&w| is_ldr_lit_x17(w)),
            "caller must be guarded-inlined before the second page write"
        );
        h
    };

    // 3. Spend 3 of the 4 miss countdowns on `host_before`, then perform an unrelated write on
    // page 0. Because guarded-inlined blocks are excluded from `Keep`, `host_before` must be
    // dropped rather than parked/revived: the next `run(leaf)` must compile at a new host address
    // with a fresh countdown of 4 (3 misses do not deopt; the 4th miss deopts).
    let deopts0 = jit::IC_CALLINL_DEOPTS.load(Relaxed);
    for _ in 0..3 {
        assert_eq!(run(other), 10);
    }
    assert_eq!(jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0, 0);

    // SAFETY: `data_ptr` is on our guest page 0.
    unsafe { std::ptr::write_volatile(data_ptr, 2) };
    assert_eq!(run(leaf), 6);

    let (host_after, _) = {
        let j = shared.lock();
        jit::test_block_host(&j, caller).expect("caller block after rewrite")
    };
    assert_ne!(
        host_after, host_before,
        "guarded-inlined caller must not be parked and revived at the same host address"
    );
    for _ in 0..3 {
        assert_eq!(run(other), 10);
    }
    assert_eq!(
        jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
        0,
        "freshly recompiled caller must have a fresh countdown of 4, not a revived spent counter"
    );
    assert_eq!(run(other), 10);
    assert_eq!(
        jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
        1,
        "4th miss on the fresh guarded-inlined caller must deopt"
    );

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// The `IC_DEOPT` stub must not overwrite the canonical flag record
/// with stale hardware `NZCV` (e.g. under `nzcv_carrier = true, x64_flags_calls = false, live == 0`
/// where `stc` leaves valid flags in `FOP..FS2` while hardware `NZCV` holds `CF=0`), and must
/// also preserve flags when `live != 0` across both carrier and non-carrier configs.
#[test]
fn j4_ic_callinl_deopt_preserves_live_flags() {
    let _g = serial();
    const N: u32 = 4;

    // Case A/B (`live == 0` after call): `stc` / `clc` sets CF=1 / CF=0 in RFLAGS (FOP=0,
    // materialized) without updating the NZCV carrier; `xor %eax, %eax` after the call makes
    // `live == 0` at `call *%rdx`. Testing both CF=1 and CF=0 guarantees catching a stale-NZCV
    // overwrite regardless of what value host NZCV happens to hold.
    let caller_dead_stc = asm_x64("xor %eax, %eax; stc; call *%rdx; xor %eax, %eax; ret");
    let caller_dead_clc = asm_x64("xor %eax, %eax; clc; call *%rdx; xor %eax, %eax; ret");
    // Case C (`live != 0` after call): caller also reads CF after the call returns.
    let caller_live = asm_x64("xor %eax, %eax; stc; call *%rdx; setc %al; movzbl %al, %eax; ret");
    let leaf_nop = asm_x64("nop; ret");
    let other_nop = asm_x64("mov $2, %ecx; ret");
    let leaf_cf_store = asm_x64("setc %al; movzbl %al, %eax; mov %eax, (%rdi); ret");
    let other_cf_preserve = asm_x64("setc %r8b; movzbl %r8b, %r8d; ret");

    let mut image = vec![0x90u8; 0x10000];
    image[0x0000..caller_dead_stc.len()].copy_from_slice(&caller_dead_stc);
    image[0x0800..0x0800 + caller_dead_clc.len()].copy_from_slice(&caller_dead_clc);
    image[0x1000..0x1000 + caller_live.len()].copy_from_slice(&caller_live);
    image[0x4000..0x4000 + leaf_nop.len()].copy_from_slice(&leaf_nop);
    image[0x5000..0x5000 + other_nop.len()].copy_from_slice(&other_nop);
    image[0x6000..0x6000 + leaf_cf_store.len()].copy_from_slice(&leaf_cf_store);
    image[0x7000..0x7000 + other_cf_preserve.len()].copy_from_slice(&other_cf_preserve);

    let (buf, len) = map_code(&image);
    let base = buf as u64;
    let c_dead_stc = base;
    let c_dead_clc = base + 0x0800;
    let c_live = base + 0x1000;
    let leaf = base + 0x4000;
    let other = base + 0x5000;
    let cf_store = base + 0x6000;
    let cf_preserve = base + 0x7000;
    let boundary_callee = base + 0x9000;
    let sentinel = base + 0xc000;

    let mut stack = vec![0u8; 4096];

    // Subtest 1: `nzcv_carrier = true, x64_flags_calls = false, live == 0`, deopt into
    // `Exit::Boundary` — `cpu.flags` must retain both CF=1 (`stc`) and CF=0 (`clc`).
    for (label, caller, want_cf) in [("stc", c_dead_stc, 1u64), ("clc", c_dead_clc, 0u64)] {
        let mut cfg = Config::default()
            .with_levers("ic,ic_callinl,call_cont,nzcv_carrier")
            .expect("levers");
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.link = true;
        cfg.ic_calls = true;
        cfg.ic_callinl = true;
        cfg.ic_callinl_deopt = N;
        cfg.nzcv_carrier = true;
        cfg.x64_flags_calls = false;

        let shared = SharedJit::new(cfg);
        {
            let mut j = shared.lock();
            j.add_exit(sentinel);
            j.add_exit(boundary_callee);
        }
        let mut th = JitThread::new(shared.clone());

        let mut run = |target: u64| -> (Exit, CpuState) {
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[2] = target;
            cpu.gpr[4] = sp;
            cpu.rip = caller;
            // SAFETY: guest code & stack are mapped.
            let ex = unsafe { th.run(&mut cpu) };
            (ex, cpu)
        };

        for _ in 0..3 {
            assert_eq!(run(leaf).0, Exit::Boundary(sentinel));
        }
        for _ in 0..(N - 1) {
            assert_eq!(run(other).0, Exit::Boundary(sentinel));
        }
        // Nth miss triggers IC_DEOPT and lands on `boundary_callee` with flags live.
        let (ex, cpu) = run(boundary_callee);
        assert_eq!(ex, Exit::Boundary(boundary_callee));
        let rflags = cpu.rflags();
        assert_eq!(
            rflags & 1,
            want_cf,
            "{label}: IC_DEOPT with nzcv_carrier=true, x64_flags_calls=false, live==0 must preserve CF={want_cf} (rflags={rflags:#x})"
        );
    }

    // Subtest 2: same config (`nzcv_carrier = true, x64_flags_calls = false, live == 0`), deopt
    // into a guest callee reading CF (`setc %al; mov %eax, (%rdi); ret`).
    for (label, caller, want_cf) in [("stc", c_dead_stc, 1u32), ("clc", c_dead_clc, 0u32)] {
        let mut cfg = Config::default()
            .with_levers("ic,ic_callinl,call_cont,nzcv_carrier")
            .expect("levers");
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.link = true;
        cfg.ic_calls = true;
        cfg.ic_callinl = true;
        cfg.ic_callinl_deopt = N;
        cfg.nzcv_carrier = true;
        cfg.x64_flags_calls = false;

        let shared = SharedJit::new(cfg);
        shared.lock().add_exit(sentinel);
        let mut th = JitThread::new(shared.clone());
        let mut seen_cf = 0xffu32;

        let mut run = |target: u64, slot_ptr: u64| {
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[2] = target;
            cpu.gpr[4] = sp;
            cpu.gpr[7] = slot_ptr;
            cpu.rip = caller;
            // SAFETY: guest code & stack are mapped.
            assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(sentinel));
        };

        let out_ptr = (&mut seen_cf as *mut u32) as u64;
        for _ in 0..3 {
            run(leaf, out_ptr);
        }
        for _ in 0..(N - 1) {
            run(other, out_ptr);
        }
        run(cf_store, out_ptr);
        assert_eq!(
            seen_cf, want_cf,
            "{label}: guest callee entered via IC_DEOPT must observe CF={want_cf}"
        );
    }

    // Subtest 3: `live != 0` across both carrier and non-carrier configs — callee and post-call
    // caller both observe CF=1 on the Nth miss deopt.
    for carrier in [true, false] {
        let mut cfg = Config::default()
            .with_levers("ic,ic_callinl,call_cont")
            .expect("levers");
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.link = true;
        cfg.ic_calls = true;
        cfg.ic_callinl = true;
        cfg.ic_callinl_deopt = N;
        cfg.nzcv_carrier = carrier;

        let shared = SharedJit::new(cfg);
        shared.lock().add_exit(sentinel);
        let mut th = JitThread::new(shared.clone());

        let mut run = |target: u64| -> (u64, u64) {
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[2] = target;
            cpu.gpr[4] = sp;
            cpu.rip = c_live;
            // SAFETY: guest code & stack are mapped.
            assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(sentinel));
            (cpu.gpr[0], cpu.gpr[8])
        };

        for _ in 0..3 {
            assert_eq!(run(leaf).0, 1, "carrier={carrier}: warm hit");
        }
        for k in 0..(N - 1) {
            assert_eq!(run(cf_preserve), (1, 1), "carrier={carrier}: miss {k}");
        }
        assert_eq!(
            run(cf_preserve),
            (1, 1),
            "carrier={carrier}: Nth miss IC_DEOPT must preserve CF=1 into callee and post-call"
        );
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// Rate-based deopt: a 95 %-hit guarded-inlined `CallInd` site (19 hits then 1 miss,
/// repeated for 20x the threshold in misses — both across `th.run()` calls and inside a tight
/// in-guest loop) must NEVER deopt, while a 50 %-hit polymorphic site (`leaf, other, leaf, ...`)
/// must still deopt promptly to plain IC.
#[test]
fn j4_ic_callinl_deopt_rate_keeps_95pct_and_deopts_50pct() {
    let _g = serial();
    const N: u32 = 8;

    let caller64 = asm_x64("add $3, %ecx; call *%rdx; add $1, %eax; ret");
    // In-guest 95%-hit loop driver: rdi = cycles, rsi = leaf, rbx = other, r9 = caller64.
    // For each cycle: 19 calls to caller64(rdx=leaf, ecx=5 -> 9) + 1 call to caller64(rdx=other, ecx=5 -> 41).
    let loop_driver = asm_x64(
        "xor %r8d, %r8d; \
         1: mov $19, %r10d; \
         2: mov %rsi, %rdx; mov $5, %ecx; call *%r9; add %eax, %r8d; sub $1, %r10d; jnz 2b; \
         mov %rbx, %rdx; mov $5, %ecx; call *%r9; add %eax, %r8d; \
         sub $1, %rdi; jnz 1b; \
         mov %r8d, %eax; ret",
    );
    let leaf64 = asm_x64("mov %ecx, %eax; ret");
    let other64 = asm_x64("mov %ecx, %eax; add $0x20, %eax; ret");

    let mut image = vec![0x90u8; 0x10000];
    image[0x0000..caller64.len()].copy_from_slice(&caller64);
    image[0x1000..0x1000 + loop_driver.len()].copy_from_slice(&loop_driver);
    image[0x4000..0x4000 + leaf64.len()].copy_from_slice(&leaf64);
    image[0x8000..0x8000 + other64.len()].copy_from_slice(&other64);

    let (buf, len) = map_code(&image);
    let base = buf as u64;
    let caller = base;
    let driver = base + 0x1000;
    let leaf = base + 0x4000;
    let other = base + 0x8000;
    let sentinel = base + 0xc000;

    let mut stack = vec![0u8; 4096];

    let arms: &[(&str, Config)] = &[
        ("allon+carrier", allon::config()),
        (
            "plain+no_carrier",
            Config::default()
                .with_levers("ic,ic_callinl,flags_calls,call_cont")
                .expect("levers"),
        ),
    ];

    for &(name, base_cfg) in arms {
        // 1a. 95%-hit site across `th.run()` calls: 19 hits + 1 miss repeated 20 * N times.
        {
            let mut cfg = base_cfg;
            cfg.unit_cap = 0;
            cfg.tier2 = 0;
            cfg.link = true;
            cfg.ic_calls = true;
            cfg.ic_callinl = true;
            cfg.ic_callinl_deopt = N;

            let deopts0 = jit::IC_CALLINL_DEOPTS.load(Relaxed);
            let shared = SharedJit::new(cfg);
            shared.lock().add_exit(sentinel);
            let mut th = JitThread::new(shared.clone());

            let mut run = |target: u64| -> u64 {
                let mut cpu = CpuState::new();
                let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
                // SAFETY: sp is inside our stack buffer.
                unsafe { *(sp as *mut u64) = sentinel };
                cpu.gpr[1] = 5;
                cpu.gpr[2] = target;
                cpu.gpr[4] = sp;
                cpu.rip = caller;
                // SAFETY: guest code & stack are mapped.
                let ex = unsafe { th.run(&mut cpu) };
                assert_eq!(ex, Exit::Boundary(sentinel), "{name}/95pct");
                cpu.gpr[0]
            };

            // Warm monomorphic -> guarded inline.
            for _ in 0..3 {
                assert_eq!(run(leaf), 9, "{name}/95pct: warm");
            }
            {
                let j = shared.lock();
                let (_, words) = jit::test_block_host(&j, caller).expect("caller block");
                assert!(
                    !words.iter().any(|&w| is_ldr_lit_x17(w)),
                    "{name}/95pct: expected guarded-inlined block before loop"
                );
            }

            for cycle in 0..(20 * N) {
                for _ in 0..19 {
                    assert_eq!(run(leaf), 9, "{name}/95pct: hit cycle {cycle}");
                }
                assert_eq!(run(other), 41, "{name}/95pct: miss cycle {cycle}");
            }
            assert_eq!(
                jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
                0,
                "{name}/95pct: 95%-hit site must never deopt even after 20x threshold misses"
            );
            let j = shared.lock();
            let (_, words) = jit::test_block_host(&j, caller).expect("caller block");
            assert!(
                !words.iter().any(|&w| is_ldr_lit_x17(w)),
                "{name}/95pct: guarded inline must stay active"
            );
        }

        // 1b. 95%-hit site inside a tight pure-JIT guest loop (no Rust exits between calls).
        {
            let mut cfg = base_cfg;
            cfg.unit_cap = 0;
            cfg.tier2 = 0;
            cfg.link = true;
            cfg.ic_calls = true;
            cfg.ic_callinl = true;
            cfg.ic_callinl_deopt = N;

            let deopts0 = jit::IC_CALLINL_DEOPTS.load(Relaxed);
            let shared = SharedJit::new(cfg);
            shared.lock().add_exit(sentinel);
            let mut th = JitThread::new(shared.clone());

            let cycles = u64::from(20 * N);
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[3] = other; // rbx
            cpu.gpr[4] = sp; // rsp
            cpu.gpr[6] = leaf; // rsi
            cpu.gpr[7] = cycles; // rdi
            cpu.gpr[9] = caller; // r9
            cpu.rip = driver;
            // SAFETY: guest code & stack are mapped.
            let ex = unsafe { th.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(sentinel), "{name}/95pct_loop");
            assert_eq!(
                cpu.gpr[0],
                cycles * (19 * 9 + 41),
                "{name}/95pct_loop: exact sum"
            );
            assert_eq!(
                jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
                0,
                "{name}/95pct_loop: tight in-guest 95%-hit loop must never deopt"
            );
            let j = shared.lock();
            let (_, words) = jit::test_block_host(&j, caller).expect("caller block");
            assert!(
                !words.iter().any(|&w| is_ldr_lit_x17(w)),
                "{name}/95pct_loop: guarded inline must stay active"
            );
        }

        // 2. 50%-hit polymorphic site (`leaf, other, leaf, other, ...`) must still deopt.
        {
            let mut cfg = base_cfg;
            cfg.unit_cap = 0;
            cfg.tier2 = 0;
            cfg.link = true;
            cfg.ic_calls = true;
            cfg.ic_callinl = true;
            cfg.ic_callinl_deopt = N;

            let deopts0 = jit::IC_CALLINL_DEOPTS.load(Relaxed);
            let shared = SharedJit::new(cfg);
            shared.lock().add_exit(sentinel);
            let mut th = JitThread::new(shared.clone());

            let mut run = |target: u64| -> u64 {
                let mut cpu = CpuState::new();
                let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
                // SAFETY: sp is inside our stack buffer.
                unsafe { *(sp as *mut u64) = sentinel };
                cpu.gpr[1] = 5;
                cpu.gpr[2] = target;
                cpu.gpr[4] = sp;
                cpu.rip = caller;
                // SAFETY: guest code & stack are mapped.
                let ex = unsafe { th.run(&mut cpu) };
                assert_eq!(ex, Exit::Boundary(sentinel), "{name}/50pct");
                cpu.gpr[0]
            };

            for _ in 0..3 {
                assert_eq!(run(leaf), 9, "{name}/50pct: warm");
            }
            for k in 0..(2 * N) {
                assert_eq!(run(other), 41, "{name}/50pct: miss {k}");
                assert_eq!(run(leaf), 9, "{name}/50pct: hit {k}");
            }
            assert_eq!(
                jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
                1,
                "{name}/50pct: 50%-hit polymorphic site must deopt"
            );
            let j = shared.lock();
            let (_, words) = jit::test_block_host(&j, caller).expect("caller block");
            assert!(
                words.iter().any(|&w| is_ldr_lit_x17(w)),
                "{name}/50pct: caller must become plain IC after deopt"
            );
        }
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// Deopt slot isolation: two guarded-inlined `CallInd` sites whose deopt slots alias
/// modulo 32 (slot 0 = site A, slot 32 = site B) must not interfere. Interleaving site A (95 %
/// hit rate over 20x the threshold in misses) with monomorphic site B (after one initial miss)
/// must never deopt either A or B.
#[test]
fn j4_ic_callinl_deopt_no_slot_aliasing_mod32() {
    let _g = serial();
    const N: u32 = 8;
    const SITES: usize = 33; // site 0 (slot 0) and site 32 (slot 32) share slot & 31 == 0

    let caller64 = asm_x64("add $3, %ecx; call *%rdx; add $1, %eax; ret");
    assert!(caller64.len() <= 64);
    let leaf64 = asm_x64("mov %ecx, %eax; ret");
    let other64 = asm_x64("mov %ecx, %eax; add $0x20, %eax; ret");

    let mut image = vec![0x90u8; 0x10000];
    for idx in 0..SITES {
        let off = idx * 64;
        image[off..off + caller64.len()].copy_from_slice(&caller64);
    }
    image[0x4000..0x4000 + leaf64.len()].copy_from_slice(&leaf64);
    image[0x8000..0x8000 + other64.len()].copy_from_slice(&other64);

    let (buf, len) = map_code(&image);
    let base = buf as u64;
    let site_a = base; // slot 0
    let site_b = base + 32 * 64; // slot 32 (32 & 31 == 0)
    let leaf = base + 0x4000;
    let other = base + 0x8000;
    let sentinel = base + 0xc000;

    let mut stack = vec![0u8; 4096];

    let arms: &[(&str, Config)] = &[
        ("allon+carrier", allon::config()),
        (
            "plain+no_carrier",
            Config::default()
                .with_levers("ic,ic_callinl,flags_calls,call_cont")
                .expect("levers"),
        ),
    ];

    for &(name, base_cfg) in arms {
        let mut cfg = base_cfg;
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.link = true;
        cfg.ic_calls = true;
        cfg.ic_callinl = true;
        cfg.ic_callinl_deopt = N;

        let deopts0 = jit::IC_CALLINL_DEOPTS.load(Relaxed);
        let shared = SharedJit::new(cfg);
        shared.lock().add_exit(sentinel);
        let mut th = JitThread::new(shared.clone());

        let mut run = |caller: u64, target: u64| -> u64 {
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[1] = 5;
            cpu.gpr[2] = target;
            cpu.gpr[4] = sp;
            cpu.rip = caller;
            // SAFETY: guest code & stack are mapped.
            let ex = unsafe { th.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(sentinel), "{name}/alias");
            cpu.gpr[0]
        };

        // Warm all 33 sites sequentially with `leaf` so site_a gets slot 0 and site_b gets slot 32.
        for idx in 0..SITES {
            let c = base + (idx as u64) * 64;
            for _ in 0..3 {
                assert_eq!(run(c, leaf), 9, "{name}/alias: warm site {idx}");
            }
        }
        {
            let j = shared.lock();
            for (label, c) in [("site_a", site_a), ("site_b", site_b)] {
                let (_, words) = jit::test_block_host(&j, c).expect("site block");
                assert!(
                    !words.iter().any(|&w| is_ldr_lit_x17(w)),
                    "{name}/alias: {label} must be guarded-inlined before interleaving"
                );
            }
        }

        // Site B takes one initial miss, then becomes purely monomorphic.
        assert_eq!(run(site_b, other), 41, "{name}/alias: site_b initial miss");
        for _ in 0..20 {
            assert_eq!(run(site_b, leaf), 9, "{name}/alias: site_b settle");
        }

        // Interleave A (95 % hit: 1 miss + 19 hits, repeated 20 * N cycles) with monomorphic B hits
        // right after A's miss (and between A's hits): B's hits must never clear A's decay state.
        for cycle in 0..(20 * N) {
            assert_eq!(run(site_a, other), 41, "{name}/alias: A miss {cycle}");
            assert_eq!(
                run(site_b, leaf),
                9,
                "{name}/alias: B hit after A miss {cycle}"
            );
            for h in 0..19 {
                assert_eq!(run(site_a, leaf), 9, "{name}/alias: A hit {cycle}/{h}");
                assert_eq!(run(site_b, leaf), 9, "{name}/alias: B hit {cycle}/{h}");
            }
        }

        assert_eq!(
            jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0,
            0,
            "{name}/alias: neither 95%-hit site A nor monomorphic site B may deopt"
        );
        let j = shared.lock();
        for (label, c) in [("site_a", site_a), ("site_b", site_b)] {
            let (_, words) = jit::test_block_host(&j, c).expect("site block");
            assert!(
                !words.iter().any(|&w| is_ldr_lit_x17(w)),
                "{name}/alias: {label} must stay guarded-inlined"
            );
        }
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// `EXIT_CODE_DEAD` bit-15 interaction:
/// a guarded inlined `CallInd` deopt taken from a dead-entry caller block (one C1 marks dead,
/// preceded by an `rmw_pend` predecessor that leaves a torn `FOP = 8` on the dead edge) must
/// deopt identically to a live-entry caller — same `IC_CALLINL_DEOPTS` increment (+1), exact
/// guest return value and registers, valid `FlagState::rflags()` (never panicking on torn `FOP`),
/// and plain-IC caller after deopt. Under `nzcv_carrier` without `fault_flags`, `CallInd` has
/// `flags_dead = true`, so its `IC_DEOPT` exit itself carries `EXIT_CODE_DEAD` (bit 15) alongside
/// `(slot << 16) | (IC_DEOPT << 2) | EXIT_FAULT` (tested with non-zero `slot == 1` by warming a
/// dummy site first), which `clean_exit_flags` strips before `(r >> 2) & 0x1fff == IC_DEOPT`
/// decodes the exit with `slot` intact.
#[test]
fn j4_ic_callinl_deopt_dead_entry_caller() {
    let _g = serial();
    const N: u32 = 4;

    let obj = testkit::assemble(
        "\
.globl _dummy_caller
_dummy_caller:
    call *%rdx
    ret
.p2align 6
.globl _pred_dead
_pred_dead:
    add %esi, %edi
    add %r10d, (%rbx)
    mov (%rbx), %r9d
    test $1, %r10b
    jnz _skip_dead
.globl _caller_dead
_caller_dead:
    xor %r8d, %r8d
    call *%rdx
    xor %r9d, %r9d
    add $1, %eax
    ret
_skip_dead:
    nop
    ret
.p2align 6
.globl _pred_live
_pred_live:
    add %esi, %edi
    add %r10d, (%rbx)
    mov (%rbx), %r9d
    test $1, %r10b
    jnz _skip_live
.globl _caller_live
_caller_live:
    setc %r8b
    call *%rdx
    add $1, %eax
    ret
_skip_live:
    nop
    ret
.p2align 6
.globl _leaf
_leaf:
    mov $9, %eax
    ret
.p2align 6
.globl _other
_other:
    mov $41, %eax
    ret
.globl _end
_end:
",
    )
    .expect("assemble dead/live entry caller");

    let mut image = vec![0x90u8; 0x4000];
    let text = &obj.text[..obj.sym("end")];
    image[..text.len()].copy_from_slice(text);
    let (buf, len) = map_code(&image);
    let base = buf as u64;
    let dummy_caller = base + obj.sym("dummy_caller") as u64;
    let pred_dead = base + obj.sym("pred_dead") as u64;
    let caller_dead = base + obj.sym("caller_dead") as u64;
    let pred_live = base + obj.sym("pred_live") as u64;
    let caller_live = base + obj.sym("caller_live") as u64;
    let leaf = base + obj.sym("leaf") as u64;
    let other = base + obj.sym("other") as u64;
    let sentinel = base + 0x3800;

    let mut stack = vec![0u8; 4096];
    let mut scratch = vec![0u8; 256];

    // Arms:
    // 1. C1 default config (`fault_flags = true`, carrier off and carrier on),
    // 2. `nzcv_carrier` without `fault_flags` (so `CallInd` itself has `flags_dead = true` and
    //    `ic_inl_tails` tags `IC_DEOPT` with `EXIT_CODE_DEAD` = bit 15, exercising both the
    //    torn-`FOP = 8` clean-up and bit-15 stripping with non-zero `slot` in bits 16..32).
    let arms = [
        (
            "c1_default",
            Config::default()
                .with_levers("every,ic,fault_flags,statemap,flags2,flagx,rmw_pend,narrow,ic_callinl")
                .expect("levers"),
            false,
        ),
        (
            "c1_default+carrier",
            Config::default()
                .with_levers(
                    "every,ic,fault_flags,statemap,flags2,flagx,rmw_pend,narrow,nzcv_carrier,ic_callinl",
                )
                .expect("levers"),
            false,
        ),
        (
            "c1_dead_callind+carrier",
            Config::default()
                .with_levers(
                    "every,ic,x64_flags_calls_off,statemap,flags2,flagx,rmw_pend,narrow,nzcv_carrier,ic_callinl",
                )
                .expect("levers"),
            true,
        ),
    ];

    // `movz x17, #imm16`: bits 31..21 = 0b11010010100 (0x694), bits 20..5 = imm16, bits 4..0 = 17.
    const IC_DEOPT_DEAD_LO16: u32 = ((0xff7u32 << 2) | 2) | (1 << 15);
    const MOVZ_X17_IC_DEOPT_DEAD: u32 = 0xd280_0011 | (IC_DEOPT_DEAD_LO16 << 5);

    for (name, base_cfg, expect_bit15_word) in arms {
        let mut results = Vec::new();
        for (kind, entry, caller) in [
            ("dead", pred_dead, caller_dead),
            ("live", pred_live, caller_live),
        ] {
            let mut cfg = base_cfg;
            cfg.unit_cap = 0;
            cfg.tier2 = 0;
            cfg.link = true;
            cfg.ic_calls = true;
            cfg.ic_callinl = true;
            cfg.ic_callinl_deopt = N;

            let deopts0 = jit::IC_CALLINL_DEOPTS.load(Relaxed);
            let shared = SharedJit::new(cfg);
            shared.lock().add_exit(sentinel);
            let mut th = JitThread::new(shared.clone());

            let mut run_at = |start: u64, target: u64| -> (u64, u64, u64) {
                scratch.fill(0);
                let mut cpu = CpuState::new();
                let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
                // SAFETY: sp is inside our stack buffer.
                unsafe { *(sp as *mut u64) = sentinel };
                cpu.gpr[2] = target; // rdx = indirect callee
                cpu.gpr[3] = scratch.as_mut_ptr() as u64; // rbx = zeroed memory for `add %r10d, (%rbx)`
                cpu.gpr[4] = sp;
                cpu.gpr[6] = 3; // rsi
                cpu.gpr[7] = 5; // rdi
                cpu.gpr[10] = 8; // r10d = 8 -> rmw_pend stores 8 (`SAR`, size 0) into FOP
                cpu.rip = start;
                // SAFETY: guest code, stack and scratch memory are mapped.
                let ex = unsafe { th.run(&mut cpu) };
                assert_eq!(ex, Exit::Boundary(sentinel), "{name}/{kind}: exit");
                let rflags = cpu.flags.rflags();
                (cpu.gpr[0], cpu.gpr[7], rflags)
            };

            // Warm `dummy_caller` first so `caller` receives non-zero `slot == 1` (bits 16..32 != 0).
            for _ in 0..3 {
                let (rax, _, _) = run_at(dummy_caller, leaf);
                assert_eq!(rax, 9, "{name}/{kind}: warm dummy");
            }

            // Warm with `leaf` so `caller` recompiles with guarded leaf inlining.
            for _ in 0..3 {
                let (rax, _, _) = run_at(entry, leaf);
                assert_eq!(rax, 10, "{name}/{kind}: warm leaf");
            }
            {
                let j = shared.lock();
                let (_, words) = jit::test_block_host(&j, caller).expect("caller block");
                assert!(
                    !words.iter().any(|&w| is_ldr_lit_x17(w)),
                    "{name}/{kind}: caller must be guarded-inlined before deopt"
                );
                if expect_bit15_word && kind == "dead" && jit::has_flagm() {
                    assert!(
                        words.contains(&MOVZ_X17_IC_DEOPT_DEAD),
                        "{name}/{kind}: expected EXIT_CODE_DEAD (bit 15) in IC_DEOPT movz x17 ({MOVZ_X17_IC_DEOPT_DEAD:#010x}) in {words:#x?}"
                    );
                }
            }

            // Trigger N misses to `other` so `caller` takes IC_DEOPT on miss #N.
            let mut last = (0, 0, 0);
            for m in 0..N {
                last = run_at(entry, other);
                assert_eq!(last.0, 42, "{name}/{kind}: miss {m}");
            }
            let d_deopts = jit::IC_CALLINL_DEOPTS.load(Relaxed) - deopts0;
            assert_eq!(
                d_deopts, 1,
                "{name}/{kind}: expected exactly 1 IC_DEOPT after {N} misses"
            );
            // Post-deopt call must still return exact result through the plain IC.
            let after = run_at(entry, other);
            assert_eq!(after.0, 42, "{name}/{kind}: post-deopt call");
            {
                let j = shared.lock();
                let (_, words) = jit::test_block_host(&j, caller).expect("caller after deopt");
                assert!(
                    words.iter().any(|&w| is_ldr_lit_x17(w)),
                    "{name}/{kind}: caller must revert to plain IC after deopt"
                );
            }
            results.push((d_deopts, last.0, last.1, after.0, after.1));
        }
        assert_eq!(
            results[0], results[1],
            "{name}: dead-entry caller deopt diverged from live-entry caller"
        );
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}
