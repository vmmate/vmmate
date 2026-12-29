//! `compile_inner` must reserve enough code-cache headroom for a unit
//! (`(unit::host_reach() + cache::LOOP_ALIGN).max(256 KiB)`) before translating, so a large
//! unit within `UNIT_CAP_MAX` (2048 GI) cannot overflow `CodeCache::push` when the cache has
//! between 256 KiB and the unit's host size remaining.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{Config, SharedJit, UNIT_CAP_MAX, fault, smc, unitrt};
use vmmate_x86::{CpuState, Emulator, Exit, testkit};

/// Build a 3-BB x64 function within `UNIT_CAP_MAX` (2048 GI) and `entry ± WINDOW` (`±4096 B`)
/// whose emitted unit host code is ~365 KiB (> 256 KiB old cache-replace threshold, < 512 KiB
/// `HOST_MAX`). Returns `(code_bytes, entry_offset)`.
///
/// Layout:
///   [0 .. pre_end]        Lpre:  <N x pcmpistri $0, xmm1, xmm0>; jmp Ltail
///   [entry_off ..]        entry: test edx, edx; jz Ltail;
///                                <N x pcmpistri $0, xmm1, xmm0>; jmp Lpre
///                         Ltail: add eax, 42; ret
fn build_large_unit_code(n_per_bb: usize) -> (Vec<u8>, usize) {
    let mut code = Vec::with_capacity(32 + n_per_bb * 12);
    // Lpre (at offset 0, within `entry - 4096 .. entry`):
    for _ in 0..n_per_bb {
        code.extend_from_slice(&[0x66, 0x0f, 0x3a, 0x63, 0xc1, 0x00]);
    }
    // jmp rel32 Ltail (patched below)
    let jmp_tail_pos = code.len();
    code.extend_from_slice(&[0xe9, 0, 0, 0, 0]);

    let entry_off = code.len();
    // test edx, edx (85 d2)
    code.extend_from_slice(&[0x85, 0xd2]);
    // jz rel32 Ltail (patched below)
    let jz_tail_pos = code.len();
    code.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);
    // Fallthrough BB: N more `pcmpistri $0, xmm1, xmm0` + `jmp Lpre`
    for _ in 0..n_per_bb {
        code.extend_from_slice(&[0x66, 0x0f, 0x3a, 0x63, 0xc1, 0x00]);
    }
    // jmp rel32 Lpre (offset 0)
    let jmp_pre_next = (code.len() + 5) as i64;
    let disp_pre = (0i64 - jmp_pre_next) as i32;
    code.push(0xe9);
    code.extend_from_slice(&disp_pre.to_le_bytes());

    let tail_off = code.len();
    // Ltail: add eax, 42 (83 c0 2a); ret (c3)
    code.extend_from_slice(&[0x83, 0xc0, 0x2a, 0xc3]);

    // Patch forward jumps to Ltail
    let disp_jmp_tail = (tail_off - (jmp_tail_pos + 5)) as i32;
    code[jmp_tail_pos + 1..jmp_tail_pos + 5].copy_from_slice(&disp_jmp_tail.to_le_bytes());
    let disp_jz_tail = (tail_off - (jz_tail_pos + 6)) as i32;
    code[jz_tail_pos + 2..jz_tail_pos + 6].copy_from_slice(&disp_jz_tail.to_le_bytes());

    assert!(
        entry_off < 4096 && code.len() - entry_off < 4096,
        "guest code must stay within entry ± 4 KiB WINDOW (entry_off={entry_off}, after={})",
        code.len() - entry_off
    );
    assert!(
        n_per_bb * 2 + 6 <= UNIT_CAP_MAX as usize,
        "guest inst count must stay within UNIT_CAP_MAX"
    );
    (code, entry_off)
}

fn unit_cfg() -> Config {
    let mut c = Config::default()
        .with_levers(
            "every,ic,fault_flags,dispatch2,avxq,statemap,flags2,flagx,ywb,rmw_pend,narrow,\
             loop_steady,unit,unit_flags2,callinl,callinl_big,callinl_tail,callinl_unit,\
             maddkeep,maddkeep_wide,avx2_fast,savecf_stub",
        )
        .expect("levers");
    c.unit_cap = UNIT_CAP_MAX;
    c
}

#[test]
fn large_unit_replaces_cache_before_overflow() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    // 2 x 550 `pcmpistri $0, xmm1, xmm0` = 1,106 GI (<= 2048 UNIT_CAP_MAX), spanning ~3.3 KiB
    // on each side of `entry` (< 4 KiB WINDOW each way), emitting ~365 KiB host code (< 512 KiB
    // HOST_MAX, > 256 KiB old cache-replace threshold).
    let (code, entry_off) = build_large_unit_code(550);
    let w = testkit::window();
    // SAFETY: testkit::lock held; code fits inside testkit CODE_LIMIT.
    unsafe {
        libc::mprotect(
            w.code as *mut libc::c_void,
            testkit::CODE_REGION,
            libc::PROT_READ | libc::PROT_WRITE,
        );
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let entry_va = w.code + entry_off as u64;
    let exit_va = w.code + code.len() as u64;

    let run_once = |emu: &mut Emulator| -> u64 {
        let mut c = CpuState::new();
        c.rip = entry_va;
        c.gpr[0] = 0; // eax
        c.gpr[2] = 0; // edx = 0 -> jump straight to Ltail (unit still translates all BBs)
        c.gpr[4] = w.data + 0x8000;
        // SAFETY: stack lies inside testkit data window.
        unsafe { *(c.gpr[4] as *mut u64) = exit_va };
        c.set_rflags(0x202);
        c.mxcsr = 0x1f80;
        // SAFETY: guest code & stack live in testkit window.
        assert_eq!(unsafe { emu.run(&mut c) }, Exit::Boundary(exit_va));
        c.gpr[0]
    };

    // 1. Measure the unit's actual host length in a roomy cache and confirm it forms a real unit
    //    larger than the old 256 KiB replacement threshold.
    let probe_j = SharedJit::new(unit_cfg());
    let mut probe_emu = Emulator::with_shared(probe_j.clone());
    probe_emu.add_exit(exit_va);
    assert_eq!(run_once(&mut probe_emu), 42);
    let host_len = {
        let g = probe_j.lock();
        let shape = unitrt::block_shape(&g, entry_va).expect("probe entry translated");
        assert!(
            shape.0,
            "probe must publish a multi-BB unit within UNIT_CAP_MAX (got block)"
        );
        g.test_block_host_len(entry_va).expect("probe host_len")
    };
    assert!(
        host_len > 260 * 1024,
        "unit host_len ({host_len} B) must exceed 260 KiB free space to exercise overflow window"
    );

    // 2. Pad a fresh cache so `keep` bytes remain: strictly > 256 KiB (old threshold) and
    //    strictly < `host_len` (so translating without replacing overflows `CodeCache::push`).
    let keep = 260 * 1024;
    assert!(keep > 256 * 1024 && keep < host_len);
    println!("unit_cache_room: host_len={host_len} B, keep={keep} B");
    let j = SharedJit::new(unit_cfg());
    let mut emu = Emulator::with_shared(j.clone());
    emu.add_exit(exit_va);
    j.lock().test_pad_cache_to_remaining(keep);
    let flushes_before = j.lock().stats().flushes;
    let units_before = unitrt::UNITS_PUBLISHED.load(Relaxed);

    assert_eq!(run_once(&mut emu), 42);

    let g = j.lock();
    assert!(
        g.stats().flushes > flushes_before,
        "compile_inner must replace cache before translating large unit ({host_len} B > {keep} B free)"
    );
    assert!(
        unitrt::UNITS_PUBLISHED.load(Relaxed) > units_before,
        "large unit must publish after cache replacement"
    );
    let shape = unitrt::block_shape(&g, entry_va).expect("unit published");
    assert!(shape.0, "published entry must be a unit");
    assert_eq!(
        g.test_block_host_len(entry_va),
        Some(host_len),
        "published unit host_len must match probe"
    );
}

#[test]
fn large_unit_on_small_cache_gives_up_instead_of_overflowing() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    let (code, entry_off) = build_large_unit_code(550);
    let w = testkit::window();
    // SAFETY: testkit::lock held; code fits inside testkit CODE_LIMIT.
    unsafe {
        libc::mprotect(
            w.code as *mut libc::c_void,
            testkit::CODE_REGION,
            libc::PROT_READ | libc::PROT_WRITE,
        );
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let entry_va = w.code + entry_off as u64;
    let exit_va = w.code + code.len() as u64;

    let run_once = |emu: &mut Emulator| -> u64 {
        let mut c = CpuState::new();
        c.rip = entry_va;
        c.gpr[0] = 0;
        c.gpr[2] = 0;
        c.gpr[4] = w.data + 0x8000;
        // SAFETY: stack lies inside testkit data window.
        unsafe { *(c.gpr[4] as *mut u64) = exit_va };
        c.set_rflags(0x202);
        c.mxcsr = 0x1f80;
        // SAFETY: guest code & stack live in testkit window.
        assert_eq!(unsafe { emu.run(&mut c) }, Exit::Boundary(exit_va));
        c.gpr[0]
    };

    // 1. Measure the large unit's host_len in a roomy cache.
    let probe_j = SharedJit::new(unit_cfg());
    let mut probe_emu = Emulator::with_shared(probe_j.clone());
    probe_emu.add_exit(exit_va);
    assert_eq!(run_once(&mut probe_emu), 42);
    let host_len = {
        let g = probe_j.lock();
        let shape = unitrt::block_shape(&g, entry_va).expect("probe entry translated");
        assert!(shape.0, "probe must publish a multi-BB unit");
        g.test_block_host_len(entry_va).expect("probe host_len")
    };
    let keep = 260 * 1024;
    assert!(
        host_len > keep,
        "unit host_len ({host_len} B) must exceed {keep} B free space"
    );

    // 2. Small cache (4 MiB -> 3 MiB usable, < 8 * (host_reach + LOOP_ALIGN)): compile_inner uses
    //    the 256 KiB floor, so padding to 260 KiB does NOT eagerly replace the cache. Translating
    //    the >260 KiB unit must give up and fall back to a plain block instead of overflowing
    //    CodeCache::push.
    let mut small_cfg = unit_cfg();
    small_cfg.cache_bytes = 4 << 20;
    let j = SharedJit::new(small_cfg);
    let mut emu = Emulator::with_shared(j.clone());
    emu.add_exit(exit_va);
    j.lock().test_pad_cache_to_remaining(keep);
    let (flushes_before, replaced_before) = {
        let g = j.lock();
        let s = g.stats();
        (s.flushes, s.cache_replaced)
    };

    assert_eq!(run_once(&mut emu), 42);

    {
        let g = j.lock();
        let s = g.stats();
        assert_eq!(
            s.flushes, flushes_before,
            "small cache must not flush when falling back from oversized unit"
        );
        assert_eq!(
            s.cache_replaced, replaced_before,
            "small cache must not replace when falling back from oversized unit"
        );
        let shape = unitrt::block_shape(&g, entry_va).expect("entry published as block");
        assert!(
            !shape.0,
            "entry must fall back to a plain block when unit exceeds remaining cache room"
        );
    }

    // 3. Replace the cache so ample room (~3 MiB) is available: the same entry now forms the unit
    //    with the probe's exact host_len.
    vmmate_x86::jit::replace_cache_now(&mut j.lock());
    assert_eq!(run_once(&mut emu), 42);
    let g = j.lock();
    let shape = unitrt::block_shape(&g, entry_va).expect("entry published after replace");
    assert!(shape.0, "entry must form a unit once cache has ample room");
    assert_eq!(
        g.test_block_host_len(entry_va),
        Some(host_len),
        "published unit host_len must match probe"
    );
}
