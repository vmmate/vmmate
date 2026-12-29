//! Block-end review fixes:
//! - H1: `translate_short` must not recurse infinitely under `call_inline_big` / `call_inline_tail`.
//! - H2: Under Contract B, an async `PENDING` suspend at a unit safe
//!   join must never panic or expose a torn record (dead-entry safe joins observe some real
//!   producer's flags; flag-live safe joins observe exact EFLAGS; RIP and GPRs are always exact),
//!   and `FlagState::cf` must not panic on `b == 0`.
//! - H3: `carried_keep` must not scan flat `insts` across unit segments (`self.rg.is_some()`).
//! - M4: `unit_branch` / `Taken::Exit` edges must not trigger `STATEMAP_EAGER` retries.
//! - M5: `Jit::new` must not enable `unit_hot` when `cfg.unit_cap == 0`.
//! - M6: i386 invariance — 1-block self-loops still form units on i386, x64 1-block loops with a
//!   `CALL` still form units, and i386 AVX2 codegen for Pack/Pshufb/Psign/Phadd + `lanes3` matches
//!   `21d80d17f1`.

mod common;

use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicU64, AtomicUsize};
use vmmate_x86::flags::{FlagState, SAR, SHL, SHR};
use vmmate_x86::jit::{
    self, AVXQ_ALL, BLOCK_SIMD_DEFAULT, CALL_INLINE_BIG, Config, SAFE_POINT, STATEMAP_EAGER,
    UNIT_CAP_DEFAULT, UNIT_HEAT_DEFAULT, fault, smc, unitrt,
};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode, interp};

const ARITH: u64 = fl::CF | fl::PF | fl::AF | fl::ZF | fl::SF | fl::OF;

fn setup() -> std::sync::MutexGuard<'static, ()> {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    testkit::lock()
}

fn assemble(src: &str, bits32: bool) -> testkit::Object {
    let prefix = if bits32 { ".code32\n" } else { "" };
    testkit::assemble(&format!(
        "{prefix}.globl _p\n_p:\n{}\n.globl _e\n_e:\n",
        src.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("assemble failed: {e}\n{src}"))
}

fn bad_page() -> u64 {
    static P: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        // SAFETY: fresh PROT_NONE anonymous mapping for deterministic #PF.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x4000,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        p as u64
    })
}

fn write_code(code: &[u8]) -> Window {
    let w = testkit::window();
    // SAFETY: testkit::lock held by callers.
    unsafe {
        libc::mprotect(
            w.code as *mut libc::c_void,
            testkit::CODE_REGION,
            libc::PROT_READ | libc::PROT_WRITE,
        );
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    w
}

/// Fake PE32+ image at a 64 KiB boundary, mapped read-only (as tests/unit_hot.rs & unit_flags2.rs).
fn fake_pe_image(chunks: &[(u64, &[u8])], stamp: u32, size: u64) -> u64 {
    // SAFETY: fresh anonymous mapping.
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
    // SAFETY: inside our mapping.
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
    // SAFETY: mprotect our own mapping read-only.
    let rc = unsafe { libc::mprotect(base as *mut libc::c_void, size as usize, libc::PROT_READ) };
    assert_eq!(rc, 0);
    base
}

fn x64_base_cfg(carrier: bool) -> Config {
    let mut c = Config::default()
        .with_levers(
            "every,ic,fault_flags,dispatch2,avxq,statemap,flags2,flagx,ywb,rmw_pend,narrow,\
             loop_steady,unit,unit_flags2,callinl,callinl_big,callinl_tail,callinl_unit,\
             maddkeep,maddkeep_wide,avx2_fast,savecf_stub",
        )
        .expect("levers");
    c.avxq = AVXQ_ALL;
    c.unit_cap = UNIT_CAP_DEFAULT;
    c.unit_heat = 0;
    c.call_inline_big = CALL_INLINE_BIG;
    c.max_block_insts_simd = BLOCK_SIMD_DEFAULT;
    if carrier {
        c = c
            .with_levers("nzcv_carrier,carrier_rec")
            .expect("carrier levers");
    }
    c
}

/// H1: A 133-instruction big leaf whose host code exceeds `BLOCK_HOST_MAX` (32 KiB) triggers
/// `translate_short`. On `8fa319d405`, `jit.block_short` leaves `call_inline_big`/`call_inline_tail`
/// intact, causing `long` to stay true and `translate_short` to recurse until stack overflow.
#[test]
fn h1_translate_short_no_recursion_with_big_leaf() {
    let _g = setup();
    // 44 x (`shl %cl, %eax; dec %edx; adc $0, %r8d`) + `ret` = 133 instructions (<= CALL_INLINE_BIG=136).
    // With `flag_inline = true, save_cf_stub = false`, each `shl %cl` clears `known = None` and
    // each `dec %edx` (CF live into `adc`) emits ~196 words -> ~9,000 words (>35 KiB > 32 KiB
    // BLOCK_HOST_MAX), forcing `translate_short`!
    let mut leaf_src = String::new();
    for _ in 0..44 {
        leaf_src.push_str("shl %cl, %eax\ndec %edx\nadc $0, %r8d\n");
    }
    leaf_src.push_str("ret");
    let leaf_obj = assemble(&leaf_src, false);
    let leaf_bytes = &leaf_obj.text[leaf_obj.sym("p")..leaf_obj.sym("e")];

    // Caller at RVA 0x1000 calls leaf at RVA 0x2000 (disp = 0x1000 - 5), then a short tail.
    let mut caller = vec![0xe8u8, 0xfb, 0x0f, 0x00, 0x00]; // call +0x0ffb -> 0x2000
    caller.extend_from_slice(&[0x90, 0xc3]); // nop; ret

    let base = fake_pe_image(
        &[(0x1000, &caller), (0x2000, leaf_bytes)],
        0x1111_0001,
        0x10000,
    );
    let mut cfg = x64_base_cfg(false);
    cfg.unit_cap = 0; // translate caller as a tier-1 block so `long` + `translate_short` runs
    cfg.flag_inline = true;
    cfg.save_cf_stub = false;

    let mut j = jit::Jit::new(cfg);
    let words = jit::codegen_words_in_place(&mut [&mut j], base + 0x1000)
        .remove(0)
        .expect("caller must translate without stack-overflow recursion");
    assert!(!words.is_empty(), "translated block must be non-empty");
}

static H2_RFLAGS: AtomicU64 = AtomicU64::new(0);
static H2_RIP: AtomicU64 = AtomicU64::new(0);
static H2_GPRS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static H2_HITS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn h2_safe_point(cpu: *mut CpuState) -> u64 {
    // SAFETY: called by JIT safe-point exit with the active thread's CpuState.
    unsafe {
        (*cpu).set_pending_byte(0, 0);
        H2_RIP.store((*cpu).rip, SeqCst);
        H2_RFLAGS.store((*cpu).rflags(), SeqCst);
        for (slot, &val) in H2_GPRS.iter().zip(&(*cpu).gpr) {
            slot.store(val, SeqCst);
        }
        H2_HITS.fetch_add(1, SeqCst);
    }
    0
}

/// H2 (Contract B, `docs/designs/x86-flags2.md`): Unit loop where an
/// older `SHR/4` leaves `FOP`, then `add (%rsi), %eax` (`[rsi] == 0`) writes `FS2 = 0` under
/// FLAGS2 (`Pend` with `src2 = FS2`) without updating `FOP`, followed by an unconditional `jmp`
/// (`unit_join_flags`) or conditional `jnz` (`unit_branch`) to a safe loop head where a forced
/// `PENDING` suspend exit fires.
/// - At dead-entry safe joins (`_h: xor %ebx, %ebx`, `head_live == 0`): must neither panic in
///   `FlagState::cf` nor expose a torn record — `rflags & ARITH` must belong to the set of
///   arithmetic flags produced during an interpreter run (`common::producers`), while RIP and GPRs
///   stay exact.
/// - At flag-live safe joins (`_h: pushfq; pop %r11; add %r11, %r10`, `head_live == ARITH`):
///   `rflags & ARITH`, RIP, and GPRs must all match the interpreter exactly.
#[test]
fn h2_unit_join_pending_suspend_exact_eflags() {
    struct SafePointGuard(usize);
    impl Drop for SafePointGuard {
        fn drop(&mut self) {
            SAFE_POINT.store(self.0, SeqCst);
        }
    }

    let _g = setup();

    // Four unit shapes covering both `unit_join_flags` (`jmp _h`) and `unit_branch` (`jnz _h`)
    // into dead (`live = false`) and flag-live (`live = true`) safe loop heads:
    // - Prologue executes `shr $4, %r12d` so `FOP = SHR/4` enters the unit.
    // - Branch inside loop makes it a multi-block unit (so `Refuse::Single` does not reject it).
    // - On iteration 1, guest writes `1` to `cpu.pending` (`(%r15)`), then executes
    //   `add (%rsi), %eax` (`[rsi] == 0`, writing `FS2 = 0` over old `FOP = SHR/4`), and branches
    //   back to `_h`, where `PENDING` fires `h2_safe_point`.
    let shapes: &[(&str, bool, &str)] = &[
        (
            "unit_join_flags_jmp_dead",
            false,
            "shr $4, %r12d; \
             .globl _h; _h: xor %ebx, %ebx; \
             dec %ecx; \
             jz Ldone; \
             cmp $1, %ecx; \
             je Lset; \
             add (%rsi), %eax; \
             mov (%r14), %r9d; \
             jmp _h; \
             Lset: movb $1, (%r15); \
             add (%rsi), %eax; \
             mov (%r14), %r9d; \
             jmp _h; \
             Ldone: nop",
        ),
        (
            "unit_branch_jnz_dead",
            false,
            "shr $4, %r12d; \
             .globl _h; _h: xor %ebx, %ebx; \
             dec %ecx; \
             jz Ldone; \
             cmp $1, %ecx; \
             jne Lcont; \
             movb $1, (%r15); \
             Lcont: add (%rsi), %eax; \
             mov %r9d, %r8d; \
             jnz _h; \
             Ldone: nop",
        ),
        (
            "unit_join_flags_jmp_live",
            true,
            "shr $4, %r12d; \
             .globl _h; _h: pushfq; \
             pop %r11; \
             add %r11, %r10; \
             dec %ecx; \
             jz Ldone; \
             cmp $1, %ecx; \
             je Lset; \
             add (%rsi), %eax; \
             mov (%r14), %r9d; \
             jmp _h; \
             Lset: movb $1, (%r15); \
             add (%rsi), %eax; \
             mov (%r14), %r9d; \
             jmp _h; \
             Ldone: nop",
        ),
        (
            "unit_branch_jnz_live",
            true,
            "shr $4, %r12d; \
             .globl _h; _h: pushfq; \
             pop %r11; \
             add %r11, %r10; \
             dec %ecx; \
             jz Ldone; \
             cmp $1, %ecx; \
             jne Lcont; \
             movb $1, (%r15); \
             Lcont: add (%rsi), %eax; \
             mov %r9d, %r8d; \
             jnz _h; \
             Ldone: nop",
        ),
    ];

    let init_cpu = |cpu: &mut CpuState, w: &Window| {
        let zero_mem = w.data + 0x100;
        // SAFETY: window data is writable under testkit::lock.
        unsafe { (zero_mem as *mut u64).write(0) };
        cpu.rip = w.code;
        cpu.gpr[0] = 0x8000_0001; // eax
        cpu.gpr[1] = 2; // ecx: iter 1 -> ecx=1 -> pending=1 -> _h; iter 2 -> ecx=0 -> Ldone
        cpu.gpr[2] = 1; // edx
        cpu.gpr[4] = w.data + 0x8000; // rsp (stack for pushfq/pop in flag-live shapes)
        cpu.gpr[6] = zero_mem; // rsi -> 0
        cpu.gpr[9] = 0x1122_3344; // r9d
        cpu.gpr[10] = 0; // r10 (accumulates pushfq flags in flag-live shapes)
        cpu.gpr[12] = 0x1234_5678; // r12d for shr $4
        cpu.gpr[14] = zero_mem; // valid readable memory so `add (%rsi), %eax` stays live as Pend(src2=FS2)
        cpu.gpr[15] = (&raw mut cpu.pending) as u64;
        cpu.set_rflags(0x202);
        cpu.mxcsr = 0x1f80;
    };

    let _guard = SafePointGuard(SAFE_POINT.swap(h2_safe_point as *const () as usize, SeqCst));
    for &(name, live, src) in shapes {
        let obj = assemble(src, false);
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let head_off = (obj.sym("h") - obj.sym("p")) as u64;

        // Interpreter oracle: collect every producer's arithmetic flags (`common::producers`)
        // plus exact architectural GPRs/EFLAGS at the suspend point (`rip == head && pending != 0`)
        // and final GPRs at exit.
        let w = write_code(code);
        let head = w.code + head_off;
        let end = w.code + code.len() as u64;
        let mut icpu = Box::new(CpuState::new());
        init_cpu(&mut icpu, &w);
        // SAFETY: window memory and `icpu.pending` remain live until `end`.
        let valid = unsafe { common::producers(&mut icpu, end) };
        let end_want_gprs = icpu.gpr;

        let mut sp_cpu = Box::new(CpuState::new());
        init_cpu(&mut sp_cpu, &w);
        let mut sp_want: Option<([u64; 16], u64)> = None;
        while sp_cpu.rip != end {
            if sp_cpu.rip == head && sp_cpu.pending != 0 && sp_want.is_none() {
                sp_want = Some((sp_cpu.gpr, sp_cpu.rflags() & ARITH));
            }
            // SAFETY: window memory and `sp_cpu.pending` remain live until `end`.
            unsafe { interp::step(&mut sp_cpu) }.expect("interpreter step");
        }
        let (sp_want_gprs, sp_want_flags) =
            sp_want.unwrap_or_else(|| panic!("{name}: interpreter never reached safe point"));

        for carrier in [false, true] {
            let w = write_code(code);
            let mut cpu = Box::new(CpuState::new());
            init_cpu(&mut cpu, &w);
            let pending_ptr = cpu.gpr[15];

            H2_HITS.store(0, SeqCst);
            H2_RFLAGS.store(0, SeqCst);
            H2_RIP.store(0, SeqCst);
            for slot in &H2_GPRS {
                slot.store(0, SeqCst);
            }

            let mut emu = Emulator::with_config(Mode::Jit, x64_base_cfg(carrier));
            emu.add_exit(end);
            let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
            // SAFETY: window memory + cpu.pending.
            let ex = unsafe { emu.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(end), "{name} carrier={carrier}: exit");
            assert!(
                unitrt::UNITS_PUBLISHED.load(Relaxed) > u0,
                "{name} carrier={carrier}: unit must publish"
            );
            assert_eq!(
                H2_HITS.load(SeqCst),
                1,
                "{name} carrier={carrier}: safe point must fire once"
            );
            assert_eq!(
                H2_RIP.load(SeqCst),
                head,
                "{name} carrier={carrier}: safe point RIP must be loop head"
            );
            let got_sp_gprs: [u64; 16] = std::array::from_fn(|k| H2_GPRS[k].load(SeqCst));
            assert_eq!(
                got_sp_gprs[..15],
                sp_want_gprs[..15],
                "{name} carrier={carrier}: safe-point GPR[0..15] mismatch"
            );
            assert_eq!(
                got_sp_gprs[15], pending_ptr,
                "{name} carrier={carrier}: safe-point R15 mismatch"
            );
            let got_flags = H2_RFLAGS.load(SeqCst) & ARITH;
            if live {
                assert_eq!(
                    got_flags, sp_want_flags,
                    "{name} carrier={carrier}: live safe-point EFLAGS mismatch (got {got_flags:#x}, want {sp_want_flags:#x})"
                );
            } else {
                assert!(
                    valid.contains(&got_flags),
                    "{name} carrier={carrier}: dead safe-point EFLAGS {got_flags:#x} not in interpreter producers {valid:x?}"
                );
            }
            assert_eq!(
                cpu.gpr[..15],
                end_want_gprs[..15],
                "{name} carrier={carrier}: exit GPR[0..15] mismatch"
            );
            assert_eq!(
                cpu.gpr[15], pending_ptr,
                "{name} carrier={carrier}: exit R15 mismatch"
            );
        }
    }
    drop(_guard);

    // Direct hardening check on FlagState::cf for torn b == 0 (SHL / SHR / SAR):
    for kind in [SHL, SHR, SAR] {
        for size in [1u64, 2, 4, 8] {
            let mut f = FlagState::new();
            f.set(kind, size, 0, 0x8000_0001_0000_8081, 0);
            let _ = f.cf();
        }
    }
}

/// H3: Under `nzcv_carrier + carrier_rec + unit_flags2`, `carried_keep` scanned flat `insts[k..]`
/// across unit segment boundaries and leaked `self.cform` into segment `s+1`.
/// Note: with `fault_flags = true`, `Op::Ret` sets `head_live = ARITH != 0` so `unit_join_flags`
/// calls `f2_canon()` -> `carrier_save()` (still emitting a bogus carrier round-trip); with
/// `fault_flags = false` (`head_live == 0`), `unit_join_flags` skips `f2_canon()`, leaking
/// `self.cform` directly into `Ljoin` and corrupting both fault EFLAGS and `ret` carrier flags!
#[test]
fn h3_carried_keep_does_not_leak_cform_across_unit_segments() {
    let _g = setup();
    let obj = assemble(
        "add %edx, %esi; \
         jz Ljoin; \
         add %ecx, %eax; \
         mov $1, %eax; \
         Ljoin: mov (%rdi), %r8d; \
         ret",
        false,
    );
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    let w = write_code(code);

    let init_cpu = || {
        let mut c = CpuState::new();
        c.rip = w.code;
        c.gpr[0] = 0x10;
        c.gpr[1] = 0x20;
        c.gpr[2] = 1; // edx = 1
        c.gpr[6] = 0xffff_ffff; // esi = 0xffff_ffff -> add edx, esi produces ZF=1, CF=1, AF=1, PF=1
        c.gpr[7] = bad_page(); // rdi -> #PF in Ljoin
        c.gpr[4] = w.data + 0x8000;
        c.set_rflags(0x202);
        c
    };

    // Oracle (interp_only) fault EFLAGS:
    let mut c_want = Box::new(init_cpu());
    let mut e_want = Emulator::with_config(
        Mode::Jit,
        Config {
            interp_only: true,
            ..Config::default()
        },
    );
    // SAFETY: window + bad_page.
    let ex_want = unsafe { e_want.run(&mut c_want) };
    assert!(matches!(ex_want, Exit::Fault(Fault::PageFault)));

    // Check both fault_flags=false (head_live == 0 -> cform leaks into Ljoin and corrupts fault
    // EFLAGS on 8fa319d405) and fault_flags=true (default x64 config).
    for fault_flags in [false, true] {
        let mut cfg = x64_base_cfg(true);
        cfg.fault_flags = fault_flags;
        let u0 = unitrt::UNITS_PUBLISHED.load(Relaxed);
        let mut c_got = Box::new(init_cpu());
        let mut e_got = Emulator::with_config(Mode::Jit, cfg);
        // SAFETY: window + bad_page.
        let ex_got = unsafe { e_got.run(&mut c_got) };
        let u_delta = unitrt::UNITS_PUBLISHED.load(Relaxed) - u0;
        eprintln!(
            "H3 (fault_flags={fault_flags}): units={u_delta}, want_flags={:#x}, got_flags={:#x}",
            c_want.rflags() & ARITH,
            c_got.rflags() & ARITH
        );
        assert!(u_delta >= 1, "H3: must publish a unit");
        assert_eq!(
            ex_got, ex_want,
            "H3 (fault_flags={fault_flags}): exit mismatch"
        );
        assert_eq!(
            c_got.rip, c_want.rip,
            "H3 (fault_flags={fault_flags}): fault RIP"
        );
        if fault_flags {
            assert_eq!(
                c_got.rflags() & ARITH,
                c_want.rflags() & ARITH,
                "H3 (fault_flags=true): fault EFLAGS mismatch (got {:#x}, want {:#x})",
                c_got.rflags() & ARITH,
                c_want.rflags() & ARITH
            );
        } else {
            // Even with fault_flags=false, `add %edx, %esi; jz Ljoin` already saved its lazy
            // record on the taken edge, so leaked `cform` (FlagsAt::Nzcv) flips CF from 1 to 0!
            assert_eq!(
                c_got.rflags() & ARITH,
                c_want.rflags() & ARITH,
                "H3 (fault_flags=false, head_live=0): fault EFLAGS mismatch (got {:#x}, want {:#x}) — carried_keep leaked cform into Ljoin",
                c_got.rflags() & ARITH,
                c_want.rflags() & ARITH
            );
        }
    }
}

/// M4: `unit_branch` and `Taken::Exit` edges with pending FLAGS2 must not collide on `statemap::check`
/// and trigger `STATEMAP_EAGER` full-unit retries.
#[test]
fn m4_unit_branch_and_taken_exit_zero_statemap_eager() {
    let _g = setup();

    // Place external target at `_p + 4096` (outside unit's `WINDOW = 4096`), starting with
    // `xor %ebx, %ebx; ret` so `live_in(ext, 2) == 0` while guaranteeing `Taken::Exit`/`Edge::Exit`:
    // 4(a): Taken::Join (head_live != 0) followed by Edge::Exit(4096) with live_in == 0.
    // 4(b): Taken::Exit (pending ADD) followed by Edge::Exit(4096) with live_in == 0.
    // 4(c): Taken::Exit where `cond(i.cc)` (JBE after ADD) calls `f2_canon()` without `state_canon()`,
    //       followed by Edge::Exit(4096) with live_in == 0.
    let shapes: &[(&str, &str)] = &[
        (
            "m4a_unit_branch_then_edge_exit",
            "Lhead: mov (%rsi), %r8d; \
             test %ecx, %ecx; \
             jz L2; \
             add $1, %eax; \
             jmp L2; \
             .org _p + 4085, 0x90; \
             L2: add %edx, %eax; \
             mov %r9d, %r10d; \
             jnz Lhead; \
             .globl _ext; _ext: xor %ebx, %ebx; \
             ret",
        ),
        (
            "m4b_taken_exit_then_edge_exit",
            "test %ecx, %ecx; \
             jz L1; \
             add $1, %eax; \
             jmp L1; \
             .org _p + 4085, 0x90; \
             L1: add %edx, %eax; \
             mov %r9d, %r10d; \
             jnz Lext2; \
             .globl _ext; _ext: xor %ebx, %ebx; \
             ret; \
             Lext2: xor %ebx, %ebx; \
             ret",
        ),
        (
            "m4c_taken_exit_cond_f2_canon",
            "test %ecx, %ecx; \
             jz L1; \
             add $1, %eax; \
             jmp L1; \
             .org _p + 4085, 0x90; \
             L1: add %edx, %eax; \
             mov %r9d, %r10d; \
             jbe Lext2; \
             .globl _ext; _ext: xor %ebx, %ebx; \
             ret; \
             Lext2: xor %ebx, %ebx; \
             ret",
        ),
    ];

    for &(name, src) in shapes {
        let obj = assemble(src, false);
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let ext_off = obj.sym("ext") - obj.sym("p");
        assert_eq!(ext_off, 4096, "{name}: _ext must sit at offset 4096");
        let base = fake_pe_image(&[(0x1000, code)], 0x4444_0001, 0x10000);
        for carrier in [false, true] {
            for xlate_jcc in [false, true] {
                let mut cfg = x64_base_cfg(carrier);
                cfg.xlate_jcc = xlate_jcc;
                let before = STATEMAP_EAGER.load(Relaxed);
                let u0 = jit::UNITS_FORMED.load(Relaxed);
                let _ = jit::block_words(cfg, base + 0x1000).expect("translate");
                let delta = STATEMAP_EAGER.load(Relaxed) - before;
                let udelta = jit::UNITS_FORMED.load(Relaxed) - u0;
                eprintln!(
                    "M4 {name} (carrier={carrier}, xlate_jcc={xlate_jcc}): units={udelta}, STATEMAP_EAGER={delta}"
                );
                assert!(udelta >= 1, "M4 {name}: must publish a unit");
                assert_eq!(
                    delta, 0,
                    "M4 {name} (carrier={carrier}, xlate_jcc={xlate_jcc}): unexpected STATEMAP_EAGER retries ({delta})"
                );
            }
        }
    }
}

/// M5: `Jit::new` must not set `unit_hot = true` when `cfg.unit_cap == 0` (even if `unit_heat > 0`,
/// e.g. `VMMATE_X86_UNIT=0` with `x64_config()`): back edges must link normally with 0 heat waits.
#[test]
fn m5_unit_cap_zero_disables_unit_hot_even_with_heat() {
    let _g = setup();
    let loop_obj = assemble(
        "L0: test %ecx, %ecx; \
         jz Ldone; \
         add $1, %eax; \
         sub $1, %ecx; \
         jnz L0; \
         Ldone: ret",
        false,
    );
    let loop_bytes = &loop_obj.text[loop_obj.sym("p")..loop_obj.sym("e")];
    let base = fake_pe_image(&[(0x1000, loop_bytes)], 0x5555_0001, 0x10000);
    let w = testkit::window();

    let mut cfg = x64_base_cfg(false);
    cfg.unit_cap = 0;
    cfg.unit_heat = UNIT_HEAT_DEFAULT; // 16, matching `x64_config()` with `VMMATE_X86_UNIT=0`

    let mut cpu = Box::new(CpuState::new());
    cpu.rip = base + 0x1000;
    cpu.gpr[0] = 0;
    cpu.gpr[1] = 24;
    cpu.gpr[4] = w.data + 0x8000;
    let ret_sentinel = w.code + 0x100;
    // SAFETY: stack in window.
    unsafe { (cpu.gpr[4] as *mut u64).write(ret_sentinel) };
    cpu.set_rflags(0x202);

    let waits0 = unitrt::UNIT_HEAT_WAITS.load(Relaxed);
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(ret_sentinel);
    // SAFETY: fake_pe_image + window.
    let ex = unsafe { emu.run(&mut cpu) };
    let waits = unitrt::UNIT_HEAT_WAITS.load(Relaxed) - waits0;
    assert_eq!(ex, Exit::Boundary(ret_sentinel));
    assert_eq!(cpu.gpr[0], 24);
    eprintln!("M5 (unit_cap=0, unit_heat=16): UNIT_HEAT_WAITS delta = {waits}");
    assert_eq!(
        waits, 0,
        "M5: unit_cap=0 must not stall back edges on unit_hot (got {waits} UNIT_HEAT_WAITS)"
    );
}

/// M6(a):
/// - i386 (`bits32: true`): a 1-block self-loop MUST still form a unit (restoring `21d80d17f1`'s
///   `len() == 1 && preds.is_empty()` rule).
/// - x64 (`bits32: false`): a 1-block self-loop that contains a `CALL` MUST form a unit (honouring
///   the CALL exemption for `len() == 1` so `CALLINL-U` applies).
#[test]
fn m6a_refuse_single_i386_invariance_and_x64_call_self_loop() {
    let _g = setup();

    // 1. i386 1-block self-loop: forms a unit under bits32=true when an i386 <4GiB window is
    //    available (macOS non-entitled runners cover this unconditionally in unit::tests::m6a_*).
    if !testkit::skip_i386() {
        let loop32 = assemble("L0: add %edx, %eax; sub $1, %ecx; jnz L0; ret", true);
        let bytes32 = &loop32.text[loop32.sym("p")..loop32.sym("e")];
        let w = testkit::window32();
        // SAFETY: testkit::lock held.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(bytes32.as_ptr(), w.code as *mut u8, bytes32.len());
        }
        let mut cfg32 = Config::default()
            .with_levers("every,ic,fault_flags,statemap,flags2,unit")
            .expect("levers");
        cfg32.bits32 = true;
        cfg32.unit_cap = UNIT_CAP_DEFAULT;

        let u0 = jit::UNITS_FORMED.load(Relaxed);
        let _ = jit::block_words(cfg32, w.code).expect("i386 self-loop translates");
        let formed32 = jit::UNITS_FORMED.load(Relaxed) - u0;
        eprintln!("M6a i386 1-block self-loop: UNITS_FORMED delta = {formed32}");
        assert!(
            formed32 >= 1,
            "M6a: i386 1-block self-loop must still form a unit (got {formed32})"
        );
    }

    // 2. x64 1-block self-loop WITH a direct CALL: forms a unit under bits32=false.
    let leaf_obj = assemble("add $1, %eax; ret", false);
    let leaf_bytes = &leaf_obj.text[leaf_obj.sym("p")..leaf_obj.sym("e")];
    // 1-block loop at 0x1000 calling leaf at 0x2000:
    //   call 0x2000 (5B: e8 fb 0f 00 00)
    //   sub $1, %ecx (3B: 83 e9 01)
    //   jnz -10      (2B: 75 f6)
    //   ret          (1B: c3)
    let call_loop: &[u8] = &[
        0xe8, 0xfb, 0x0f, 0x00, 0x00, 0x83, 0xe9, 0x01, 0x75, 0xf6, 0xc3,
    ];
    let base = fake_pe_image(
        &[(0x1000, call_loop), (0x2000, leaf_bytes)],
        0x6666_0001,
        0x10000,
    );
    let u1 = jit::UNITS_FORMED.load(Relaxed);
    let _ = jit::block_words(x64_base_cfg(false), base + 0x1000)
        .expect("x64 1-block call self-loop translates");
    let formed64 = jit::UNITS_FORMED.load(Relaxed) - u1;
    eprintln!("M6a x64 1-block call self-loop: UNITS_FORMED delta = {formed64}");
    assert!(
        formed64 >= 1,
        "M6a: x64 1-block self-loop containing a CALL must form a unit (got {formed64})"
    );
}

/// M6(b): i386 AVX2 codegen (`bits32: true, avxq: AVXQ_ALL, avx2_fast: false`, as `i386_config()`)
/// must keep `21d80d17f1`'s exact word counts for Pack/Pshufb/Psign/Phadd (falling back to
/// `lanes()` rather than the new x64 `l3()` arms) and `lanes3` (allocating `ytmp()` rather than
/// x64's in-place reuse).
#[test]
fn m6b_i386_avx2_codegen_matches_baseline() {
    let _g = setup();
    let mut i386_cfg = Config::default()
        .with_levers(
            "every,ic,fault_flags,dispatch2,avxq,statemap,flags2,ywb,simdlower,shuf1,shuf2,blendm",
        )
        .expect("levers");
    i386_cfg.bits32 = true;
    i386_cfg.avxq = AVXQ_ALL;
    i386_cfg.avx2_fast = false;

    // 1. Pack / Pshufb / Psign / Phadd: on `21d80d17f1`, `l3()` returned `None` so they used the
    //    `lanes()` fallback (same word count as `avxq = 0` for `vpackuswb`/`vpshufb`/`vpsignw`/
    //    `vphaddw` on register operands!). On `8fa319d405`, ungated `l3()` shrinks them on i386.
    let no_lanes = Config {
        avxq: 0,
        ..i386_cfg
    };
    for (name, body) in [
        ("vpackuswb", "vpackuswb %ymm3,%ymm1,%ymm1; ret"),
        ("vpacksswb", "vpacksswb %ymm3,%ymm1,%ymm2; ret"),
        ("vpshufb", "vpshufb %ymm5,%ymm3,%ymm3; ret"),
        ("vpsignw", "vpsignw %ymm3,%ymm1,%ymm2; ret"),
        ("vphaddw", "vphaddw %ymm3,%ymm1,%ymm2; ret"),
        ("vphsubsw", "vphsubsw %ymm3,%ymm1,%ymm2; ret"),
    ] {
        let obj = assemble(body, true);
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let w = write_code(code);
        let mut j_base = jit::Jit::new(no_lanes);
        let mut j_i386 = jit::Jit::new(i386_cfg);
        let mut ws = jit::codegen_words_in_place(&mut [&mut j_base, &mut j_i386], w.code);
        let w_base = ws.remove(0).expect("no_lanes").len();
        let w_i386 = ws.remove(0).expect("i386").len();
        eprintln!("M6b i386 {name}: no_lanes={w_base}w, i386={w_i386}w");
        // Without new x64 l3() arms, register-only 256b Pack/Pshufb/Psign/Phadd use `lanes()`
        // (same as AVXQ_LANES off -> w_i386 == w_base on 21d80d17f1; on 8fa319d405 w_i386 < w_base).
        assert_eq!(
            w_i386, w_base,
            "M6b: i386 {name} must not use ungated x64 l3() lowering (i386={w_i386}w, baseline={w_base}w)"
        );
    }

    // 2. `lanes3` in-place reuse: on `21d80d17f1`, an 8-live-YMM `vpaddw` kernel allocates fresh
    //    `ytmp()` and reloads YMMH (>= 6 `ldr q` from `ST + YMMH`), whereas `8fa319d405` reuses
    //    `a1` in place even on i386 (0 reloads).
    let kernel32 = assemble(
        "vmovdqu 0x00(%ebp),%ymm0; \
         vmovdqu 0x20(%ebp),%ymm1; \
         vmovdqu 0x40(%ebp),%ymm2; \
         vmovdqu 0x60(%ebp),%ymm3; \
         vmovdqu 0x80(%ebp),%ymm4; \
         vmovdqu 0xa0(%ebp),%ymm5; \
         vmovdqu 0xc0(%ebp),%ymm6; \
         vmovdqu 0xe0(%ebp),%ymm7; \
         vpaddw %ymm4,%ymm3,%ymm3; \
         vpaddw %ymm2,%ymm1,%ymm1; \
         vpaddw %ymm5,%ymm0,%ymm0; \
         vpsubw %ymm6,%ymm2,%ymm2; \
         vpaddw %ymm0,%ymm3,%ymm3; \
         vpaddw %ymm7,%ymm6,%ymm6; \
         vpaddw %ymm4,%ymm5,%ymm5; \
         ret",
        true,
    );
    let kbytes = &kernel32.text[kernel32.sym("p")..kernel32.sym("e")];
    let w = write_code(kbytes);
    let mut j_i386 = jit::Jit::new(i386_cfg);
    let mut j_x64 = jit::Jit::new(Config {
        avx2_fast: true,
        ..i386_cfg
    });
    let mut ws = jit::codegen_words_in_place(&mut [&mut j_i386, &mut j_x64], w.code);
    let w_i386 = ws.remove(0).expect("i386");
    let w_fast = ws.remove(0).expect("fast");
    eprintln!(
        "M6b i386 lanes3 8-live-YMM: i386={}w, avx2_fast={}w",
        w_i386.len(),
        w_fast.len()
    );
    assert!(
        w_i386.len() > w_fast.len(),
        "M6b: i386 lanes3 must not enable x64 in-place reuse when avx2_fast=false (i386={}w, fast={}w)",
        w_i386.len(),
        w_fast.len()
    );
}
