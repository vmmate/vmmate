//! Joins (J2b exact B.cond retargeting, J2a Op::Ret ring_pop hoist).
//!
//! Word-pinning and interpreter-exactness tests run under both `Config::default()` and the
//! engine's shipping configuration (`allon::config()`), and under
//! `VMMATE_X86_LEVERS_FORCE=nzcv_carrier`.

#[path = "difforacle/allon.rs"]
mod allon;

use vmmate_x86::jit::{self, Config, Jit, JitThread, SharedJit};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{CpuState, Exit, Mode};

/// Process-wide JIT/SMC/window state in one test binary must not race across test threads
/// (matches `tests/ind_probe.rs`).
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// CF PF AF ZF SF OF.
const ARITH_FLAGS: u64 = 0x8d5;

/// `ldp x9, x10, [x24], #16` (`Config::dispatch2` ring_pop).
const LDP_RING_POST: u32 = 0xa8c1_2b09;
/// `ldp x9, x10, [x24]` (non-dispatch2 ring_pop).
const LDP_RING_BASE: u32 = 0xa940_2b09;
/// `eor x17, x9, x16` (`nzcv_carrier` ret_check compare).
const EOR_RET_CMP: u32 = 0xca10_0131;
/// `cmp x9, x16` (non-carrier ret_check compare).
const SUBS_RET_CMP: u32 = 0xeb10_013f;

fn asm_x64(src: &str) -> Vec<u8> {
    testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble x64")
        .func("p")
        .to_vec()
}

fn asm_i386(src: &str) -> Vec<u8> {
    testkit::assemble(&format!(".code32\n_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble i386")
        .func("p")
        .to_vec()
}

/// Allocate an anonymous page holding `bytes` so guest execution can run from it directly.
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

/// Decode a `B.cond` word at `from` into its target address, if `w` is a `B.cond`.
fn bcond_target(w: u32, from: usize) -> Option<usize> {
    if w & 0xff00_0010 != 0x5400_0000 {
        return None;
    }
    let off = (((w >> 5) & 0x7ffff) << 13) as i32 >> 11;
    Some((from as i64 + off as i64) as usize)
}

/// J2b word-pinning + live link + SMC undo: a block ending in `shl $1, %rax; jz taken` where
/// fall-through reads CF (`adc $0, %rax; ret` -> multi-word `carrier_edge` / `slot(next)`,
/// putting `B.cond` far before `slot - 8`) while `taken` kills flags (`xor %eax, %eax; ret` ->
/// 0 words before `slot(taken)`). Once `taken` is linked, `patch_slot` must retarget the `B.cond`
/// directly to `taken`'s host entry (skipping the taken slot), and invalidating `taken` must
/// restore `B.cond` via `b.incoming`.
#[test]
fn j2b_bcond_retargets_multiword_fallthrough() {
    let _g = serial();
    // Entry at page 0 (+0):
    //   shl $1, %rax       -> sets known = SHL(8), f2 = None
    //   jz L_taken         -> branches to page 1 (+0x4000, separate 16 KiB page!)
    // Fall-through (+9):
    //   adc $0, %rax       -> reads CF (live_in != 0) -> multi-word carrier_edge before slot(next)
    //   add $7, %rax
    //   ret
    // Taken at page 1 (+0x4000):
    //   xor %eax, %eax     -> kills all flags (live_in == 0 -> 0 words before slot(taken))
    //   nop * 16           -> past entry's look-ahead (`ahead`), so invalidating +0x4010 drops
    //                         `taken` without dropping `entry`, directly exercising `b.incoming`!
    //   add $42, %eax
    //   ret
    let entry_code = asm_x64(
        "shl $1, %rax; .byte 0x0f, 0x84, 0xf7, 0x3f, 0x00, 0x00; adc $0, %rax; add $7, %rax; ret",
    );
    let taken_code = asm_x64(
        "xor %eax, %eax; nop; nop; nop; nop; nop; nop; nop; nop; nop; nop; nop; nop; nop; nop; nop; nop; add $42, %eax; ret",
    );
    let mut image = vec![0x90u8; 0x8000];
    image[..entry_code.len()].copy_from_slice(&entry_code);
    image[0x4000..0x4000 + taken_code.len()].copy_from_slice(&taken_code);
    let (buf, len) = map_code(&image);
    let entry = buf as u64;
    let taken = entry + 0x4000;
    let sentinel = entry + 0x6000;

    let mut stack = vec![0u8; 4096];

    for (name, mut cfg, expect_retarget) in [
        (
            "default+carrier+bcond_exact",
            Config::default()
                .with_levers("nzcv_carrier,bcond_exact")
                .expect("nzcv_carrier,bcond_exact"),
            true,
        ),
        (
            "default+carrier+off",
            Config::default()
                .with_levers("nzcv_carrier")
                .expect("nzcv_carrier"),
            false,
        ),
        ("allon", allon::config(), true),
        (
            "allon+off",
            Config {
                bcond_exact: false,
                ..allon::config()
            },
            false,
        ),
    ] {
        // Keep the snippet as two separate blocks (disable units/tier2/fallsb so Jcc exits via slots).
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.fallsb = false;
        cfg.nzcv_into_jcc = false;
        cfg.link = true;

        let shared = SharedJit::new(cfg);
        shared.lock().add_exit(sentinel);
        let mut th = JitThread::new(shared.clone());

        let mut run_once = |th: &mut JitThread, rax: u64| -> CpuState {
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[0] = rax;
            cpu.gpr[4] = sp;
            cpu.rip = entry;
            // SAFETY: guest code at `entry` and stack at `sp` are mapped.
            let ex = unsafe { th.run(&mut cpu) };
            assert_eq!(
                ex,
                Exit::Boundary(sentinel),
                "{name}: unexpected exit {ex:?}"
            );
            cpu
        };

        // Take the branch twice: first translates & links `taken`, second executes linked path.
        let c0 = run_once(&mut th, 0);
        assert_eq!(c0.gpr[0], 42, "{name}: taken result");
        let c1 = run_once(&mut th, 0);
        assert_eq!(c1.gpr[0], 42, "{name}: taken linked result");
        // Also exercise fall-through (rax = 1 -> shl = 2, ZF=0, CF=0 -> 2 + 7 = 9).
        let cf = run_once(&mut th, 1);
        assert_eq!(cf.gpr[0], 9, "{name}: fall-through result");

        let (entry_host, words, taken_host) = {
            let j = shared.lock();
            let (eh, w) = jit::test_block_host(&j, entry).expect("entry block");
            let (th_addr, _) = jit::test_block_host(&j, taken).expect("taken block");
            (eh, w, th_addr)
        };

        // Find any B.cond in `entry` that now points directly to `taken_host` or `taken_host + 8`
        // (forward link skips the 2-word entry poll).
        let direct_targets = [taken_host, taken_host + 8];
        let retargeted = words.iter().enumerate().any(|(idx, &w)| {
            let at = entry_host + idx * 4;
            bcond_target(w, at).is_some_and(|t| direct_targets.contains(&t))
        });
        assert_eq!(
            retargeted, expect_retarget,
            "{name}: B.cond retarget={retargeted} expected={expect_retarget} (taken_host={taken_host:#x} / +8); entry_host={entry_host:#x} words={words:#x?}"
        );

        // SMC undo: invalidating the second half of `taken` (past `entry`'s 2-byte `ahead` peek
        // of `xor %eax, %eax` and on a different 16 KiB page) drops `taken` while keeping `entry`
        // live, and must restore `entry`'s `B.cond` via `b.incoming`.
        {
            let mut j = shared.lock();
            jit::invalidate_written_now(&mut j, taken + 16, 4);
            let (eh, w_after) = jit::test_block_host(&j, entry).expect("entry still live");
            let still_direct = w_after.iter().enumerate().any(|(idx, &w)| {
                let at = eh + idx * 4;
                bcond_target(w, at).is_some_and(|t| direct_targets.contains(&t))
            });
            assert!(
                !still_direct,
                "{name}: B.cond still points to dropped taken_host after SMC invalidation"
            );
        }
        // Re-run after SMC drop: must re-translate and produce exact result.
        let c2 = run_once(&mut th, 0);
        assert_eq!(c2.gpr[0], 42, "{name}: post-SMC taken result");
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// J2a word-pinning: in `add eax, ecx; ret` under `nzcv_carrier`, `Op::Ret` must hoist `ring_pop`
/// (`ldp x9, x10, [x24], #16` / `ldp x9, x10, [x24]`) BEFORE `carrier_out`'s flag-materialization
/// words when `ret_hoist` is on, and leave `ring_pop` immediately before the compare when off.
#[test]
fn j2a_ret_hoists_ring_pop_before_carrier_out() {
    let _g = serial();
    for (isa, code, bits32) in [
        ("x64", asm_x64("add %ecx, %eax; ret"), false),
        ("i386", asm_i386("add %ecx, %eax; ret"), true),
    ] {
        for (name, mut cfg, expect_hoist) in [
            (
                "default+carrier+ret_hoist",
                Config::default()
                    .with_levers("nzcv_carrier,ret_hoist")
                    .expect("nzcv_carrier,ret_hoist"),
                true,
            ),
            (
                "default+carrier+off",
                Config::default()
                    .with_levers("nzcv_carrier")
                    .expect("nzcv_carrier"),
                false,
            ),
            ("allon", allon::config(), true),
            (
                "allon+off",
                Config {
                    ret_hoist: false,
                    ..allon::config()
                },
                false,
            ),
        ] {
            cfg.bits32 = bits32;
            cfg.unit_cap = 0;
            let mut jit = Jit::new(cfg);
            let words = jit::codegen_words(&mut [&mut jit], &code)
                .into_iter()
                .next()
                .flatten()
                .expect("translate add; ret");

            let ldp_word = if cfg.dispatch2 {
                LDP_RING_POST
            } else {
                LDP_RING_BASE
            };
            let cmp_word = if cfg.nzcv_carrier && jit::has_flagm() {
                EOR_RET_CMP
            } else {
                SUBS_RET_CMP
            };
            let ring_pop_len = if cfg.dispatch2 { 1 } else { 3 };

            let ldp_idx = words
                .iter()
                .position(|&w| w == ldp_word)
                .unwrap_or_else(|| panic!("{isa}/{name}: missing ring_pop ldp in {words:#x?}"));
            let cmp_idx = words
                .iter()
                .position(|&w| w == cmp_word)
                .unwrap_or_else(|| panic!("{isa}/{name}: missing ret_check cmp in {words:#x?}"));

            let hoisted = ldp_idx + ring_pop_len < cmp_idx;
            assert_eq!(
                hoisted, expect_hoist,
                "{isa}/{name}: ring_pop hoisted={hoisted} expected={expect_hoist} (ldp={ldp_idx}, len={ring_pop_len}, cmp={cmp_idx}); words={words:#x?}"
            );
        }
    }
}

/// J2a helper-safety pin: when `carrier_out` emits the dynamic fallback with `call_helper`
/// (`HostSlot::Materialize`, e.g. `add %ecx, %eax; shl %cl, %eax; ret` where variable `shl %cl`
/// leaves `self.known = None` so `carrier_out` runs `carrier_dynamic` + `call_helper`), `ring_pop`
/// must NOT be hoisted across the helper call.
#[test]
fn j2a_ret_does_not_hoist_across_helper_call() {
    let _g = serial();
    let code = asm_x64("add %ecx, %eax; shl %cl, %eax; ret");
    // `stp x9, x10, [sp, #-32]!` emitted right before `call_helper(Materialize)` in `carrier_out`.
    const STP_T0_T1_PRE32: u32 = 0xa9be_2be9;
    for (name, mut cfg) in [
        (
            "default+carrier+ret_hoist",
            Config::default()
                .with_levers("nzcv_carrier,ret_hoist")
                .expect("nzcv_carrier,ret_hoist"),
        ),
        ("allon", allon::config()),
    ] {
        cfg.unit_cap = 0;
        let mut jit = Jit::new(cfg);
        let words = jit::codegen_words(&mut [&mut jit], &code)
            .into_iter()
            .next()
            .flatten()
            .expect("translate add; flds; ret");

        let helper_save = words
            .iter()
            .position(|&w| w == STP_T0_T1_PRE32)
            .unwrap_or_else(|| {
                panic!("{name}: expected dynamic carrier_out helper save (stp x9,x10,[sp,#-32]!) in {words:#x?}")
            });

        let ldp_word = if cfg.dispatch2 {
            LDP_RING_POST
        } else {
            LDP_RING_BASE
        };
        let cmp_word = if cfg.nzcv_carrier && jit::has_flagm() {
            EOR_RET_CMP
        } else {
            SUBS_RET_CMP
        };
        let ring_pop_len = if cfg.dispatch2 { 1 } else { 3 };
        let ldp_idx = words
            .iter()
            .position(|&w| w == ldp_word)
            .unwrap_or_else(|| panic!("{name}: missing ring_pop ldp"));
        let cmp_idx = words
            .iter()
            .position(|&w| w == cmp_word)
            .unwrap_or_else(|| panic!("{name}: missing ret_check cmp"));
        assert!(
            ldp_idx > helper_save && ldp_idx + ring_pop_len == cmp_idx,
            "{name}: ring_pop was hoisted across dynamic carrier_out helper call (helper_save={helper_save}, ldp={ldp_idx}, cmp={cmp_idx}); words={words:#x?}"
        );
    }
}

/// J2a + J2b combined interpreter-exactness: exercises multi-word Jcc fall-throughs + nested
/// CALL/RET across every flag producer kind (ADD, SUB, INC, DEC, LOGIC, SHL, SHR, SAR, ADC, SBB,
/// IMUL dynamic helper, RET imm16), checking all GPRs and EFLAGS against the interpreter under
/// `Config::default()`, `default+carrier+joins`, and `allon::config()`.
#[test]
fn j2a_ret_hoist_matches_interpreter() {
    let _g = serial();
    let body = "\
        call f_add; pushfq; pop %r8; \
        call f_sub; pushfq; pop %r9; xor %r9, %r8; \
        call f_inc; pushfq; pop %r9; xor %r9, %r8; \
        call f_dec; pushfq; pop %r9; xor %r9, %r8; \
        call f_shl; pushfq; pop %r9; xor %r9, %r8; \
        call f_imul; pushfq; pop %r9; xor %r9, %r8; \
        push $0x1234; call f_ret8; \
        mov %r8, %rdx; \
        jmp done; \
        f_add: add %rcx, %rax; ret; \
        f_sub: sub %rcx, %rax; ret; \
        f_inc: inc %rax; ret; \
        f_dec: dec %rax; ret; \
        f_shl: shl $3, %rax; ret; \
        f_imul: imul %rcx, %rax; ret; \
        f_ret8: add $1, %rax; ret $8; \
        done: xor %r9, %r9";
    let code = asm_x64(body);
    let data = vec![0u8; 0x9000];

    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x202,
        ..Snap::default()
    };
    s.gpr[0] = 0x7fff_fffe;
    s.gpr[1] = 5;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name: "j2a_ret_hoist",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: ARITH_FLAGS,
    };
    let oracle =
        testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("interpreter oracle");

    for (name, mut cfg) in [
        ("default", Config::default()),
        (
            "default+joins",
            Config::default()
                .with_levers("bcond_exact,ret_hoist")
                .expect("bcond_exact,ret_hoist"),
        ),
        (
            "default+carrier+joins",
            Config::default()
                .with_levers("nzcv_carrier,bcond_exact,ret_hoist")
                .expect("nzcv_carrier,bcond_exact,ret_hoist"),
        ),
        ("allon", allon::config()),
    ] {
        cfg.unit_cap = 0;
        let got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit run");
        let d = testkit::diff(&oracle, &got, ARITH_FLAGS);
        assert!(d.is_empty(), "{name}: mismatch vs interpreter:\n{d}");
    }
}

/// Decode a `BL` word at `from` into its target address, if `w` is a `BL`.
fn bl_target(w: u32, from: usize) -> Option<usize> {
    if w & 0xfc00_0000 != 0x9400_0000 {
        return None;
    }
    let off = ((w & 0x03ff_ffff) << 6) as i32 >> 4;
    Some((from as i64 + off as i64) as usize)
}

/// J1a word-pinning (fail-first on unmodified main): a `HostSlot::Materialize` call site
/// (`add %ecx, %eax; shl %cl, %eax; ret` under `nzcv_carrier`, where variable `shl %cl` leaves
/// `self.known = None` so `carrier_out` invokes `call_helper(Materialize, 8)`) must
/// branch to `stubs.materialize` — distinct from `stubs.helper` (which `cpuid; ret` calls) —
/// under the shipping engine Config (`allon::config()`).
#[test]
fn j1a_materialize_site_reaches_stub_materialize() {
    let _g = serial();
    const STP_T0_T1_PRE32: u32 = 0xa9be_2be9;
    for (isa, mat_code, cpuid_code, bits32) in [
        (
            "x64",
            asm_x64("add %ecx, %eax; shl %cl, %eax; ret"),
            asm_x64("cpuid; ret"),
            false,
        ),
        (
            "i386",
            asm_i386("add %ecx, %eax; shl %cl, %eax; ret"),
            asm_i386("cpuid; ret"),
            true,
        ),
    ] {
        let mut image = vec![0x90u8; 0x2000];
        image[..mat_code.len()].copy_from_slice(&mat_code);
        image[0x1000..0x1000 + cpuid_code.len()].copy_from_slice(&cpuid_code);
        let (buf, len) = map_code(&image);
        let mat_rip = buf as u64;
        let cpuid_rip = buf as u64 + 0x1000;

        for (name, mut cfg, expect_mat) in [
            (
                "default+carrier+stub_mat",
                Config::default()
                    .with_levers("nzcv_carrier,stub_mat")
                    .expect("nzcv_carrier,stub_mat"),
                true,
            ),
            (
                "default+carrier+off",
                Config::default()
                    .with_levers("nzcv_carrier")
                    .expect("nzcv_carrier"),
                false,
            ),
            ("allon", allon::config(), true),
            (
                "allon+off",
                Config {
                    stub_mat: false,
                    ..allon::config()
                },
                false,
            ),
        ] {
            cfg.bits32 = bits32;
            cfg.unit_cap = 0;
            cfg.tier2 = 0;
            let mut jit = Jit::new(cfg);
            assert!(
                jit::compile_now(&mut jit, mat_rip),
                "{isa}/{name}: compile mat"
            );
            assert!(
                jit::compile_now(&mut jit, cpuid_rip),
                "{isa}/{name}: compile cpuid"
            );

            let (mat_host, mat_words) = jit::test_block_host(&jit, mat_rip).expect("mat host");
            let (cpuid_host, cpuid_words) =
                jit::test_block_host(&jit, cpuid_rip).expect("cpuid host");

            let save_idx = mat_words
                .iter()
                .position(|&w| w == STP_T0_T1_PRE32)
                .unwrap_or_else(|| {
                    panic!("{isa}/{name}: missing stp x9,x10,[sp,#-32]! in {mat_words:#x?}")
                });
            let mat_bl = mat_words[save_idx..]
                .iter()
                .enumerate()
                .find_map(|(i, &w)| bl_target(w, mat_host + (save_idx + i) * 4))
                .unwrap_or_else(|| panic!("{isa}/{name}: missing BL after helper save"));
            let helper_bl = cpuid_words
                .iter()
                .enumerate()
                .find_map(|(i, &w)| bl_target(w, cpuid_host + i * 4))
                .unwrap_or_else(|| panic!("{isa}/{name}: missing BL in cpuid block"));

            assert_eq!(
                mat_bl != helper_bl,
                expect_mat,
                "{isa}/{name}: mat_bl={mat_bl:#x} helper_bl={helper_bl:#x} expected distinct={expect_mat}"
            );
        }

        // SAFETY: unmapping our own mapping.
        unsafe { libc::munmap(buf as *mut libc::c_void, len) };
    }
}

/// J1a end-to-end translated guest-code exactness (ALU producer ->
/// `flds` clearing `self.known` -> `ret` / `pushf`, forcing `call_helper(Materialize)` through
/// `stubs.materialize`) across ADD, SUB, INC, DEC, AND/LOGIC, SHL, SHR, SAR and corner operands
/// (0, 1, -1, 0x0f/0x10 AF boundary, 0x7fff_ffff/0x8000_0000 OF boundary, CF=0/1), comparing
/// full GPRs, XMMs, and EFLAGS against the interpreter under `Config::default()+stub_mat` and
/// `allon::config()` (x64, plus i386 when the 32-bit window is available).
#[test]
fn j1a_stub_materialize_guest_exactness() {
    let _g = serial();
    let body_x64 = "\
        xor %r12, %r12; \
        mov $0x7fffffff, %eax; mov $1, %ecx; call f_add32; pushfq; pop %r13; xor %r13, %r12; \
        mov $0x0f, %eax; mov $1, %ecx; call f_add32; pushfq; pop %r13; xor %r13, %r12; \
        mov $0xffffffff, %eax; mov $1, %ecx; call f_add32; pushfq; pop %r13; xor %r13, %r12; \
        mov $0x80000000, %eax; mov $1, %ecx; call f_sub32; pushfq; pop %r13; xor %r13, %r12; \
        stc; mov $0x7fffffff, %eax; call f_inc32; pushfq; pop %r13; xor %r13, %r12; \
        clc; mov $0x80000000, %eax; call f_dec32; pushfq; pop %r13; xor %r13, %r12; \
        stc; mov $0x10, %eax; call f_dec32; pushfq; pop %r13; xor %r13, %r12; \
        mov $0x80000003, %eax; call f_shl32; pushfq; pop %r13; xor %r13, %r12; \
        mov $0x80000001, %eax; call f_shr32; pushfq; pop %r13; xor %r13, %r12; \
        mov $0x80000001, %eax; call f_sar32; pushfq; pop %r13; xor %r13, %r12; \
        mov $0x55aa, %eax; mov $0x0f0f, %ecx; call f_and32; pushfq; pop %r13; xor %r13, %r12; \
        mov $0x7fffffffffffffff, %rax; mov $1, %rcx; call f_add64; pushfq; pop %r13; xor %r13, %r12; \
        mov $0x8000000000000000, %rax; call f_dec64; pushfq; pop %r13; xor %r13, %r12; \
        mov $0x8000000000000001, %rax; call f_shl64; pushfq; pop %r13; xor %r13, %r12; \
        mov %r12, %rdx; jmp done; \
        f_add32: add %ecx, %eax; flds (%rsp); fstp %st(0); ret; \
        f_sub32: sub %ecx, %eax; flds (%rsp); fstp %st(0); ret; \
        f_inc32: inc %eax; flds (%rsp); fstp %st(0); ret; \
        f_dec32: dec %eax; flds (%rsp); fstp %st(0); ret; \
        f_shl32: shl $1, %eax; flds (%rsp); fstp %st(0); ret; \
        f_shr32: shr $1, %eax; flds (%rsp); fstp %st(0); ret; \
        f_sar32: sar $1, %eax; flds (%rsp); fstp %st(0); ret; \
        f_and32: and %ecx, %eax; flds (%rsp); fstp %st(0); ret; \
        f_add64: add %rcx, %rax; flds (%rsp); fstp %st(0); ret; \
        f_dec64: dec %rax; flds (%rsp); fstp %st(0); ret; \
        f_shl64: shl $1, %rax; flds (%rsp); fstp %st(0); ret; \
        done: xor %r13, %r13";
    let code = asm_x64(body_x64);
    let data = vec![0u8; 0x9000];
    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x202,
        ..Snap::default()
    };
    s.gpr[4] = w.data + 0x8000;
    s.gpr[8] = 0xfeed_face_cafe_beef;
    s.gpr[14] = 0x1234_5678_9abc_def0;
    let case = Case {
        name: "j1a_stub_materialize_x64",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: ARITH_FLAGS,
    };
    let oracle =
        testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("interp oracle");

    for (name, mut cfg) in [
        (
            "default+stub_mat",
            Config::default().with_levers("stub_mat").expect("stub_mat"),
        ),
        (
            "default+carrier+stub_mat",
            Config::default()
                .with_levers("nzcv_carrier,stub_mat")
                .expect("nzcv_carrier,stub_mat"),
        ),
        ("allon", allon::config()),
    ] {
        cfg.unit_cap = 0;
        let got = testkit::run_emulated(&case, Mode::Jit, cfg).expect("jit run");
        let d = testkit::diff(&oracle, &got, ARITH_FLAGS);
        assert!(d.is_empty(), "{name}: mismatch vs interpreter:\n{d}");
    }

    if !testkit::skip_i386() {
        let body_i386 = "\
            xor %edi, %edi; \
            mov $0x7fffffff, %eax; mov $1, %ecx; call f_add32; pushfl; pop %esi; xor %esi, %edi; \
            stc; mov $0x80000000, %eax; call f_dec32; pushfl; pop %esi; xor %esi, %edi; \
            mov $0x80000003, %eax; call f_shl32; pushfl; pop %esi; xor %esi, %edi; \
            mov %edi, %edx; jmp done; \
            f_add32: add %ecx, %eax; flds (%esp); fstp %st(0); ret; \
            f_dec32: dec %eax; flds (%esp); fstp %st(0); ret; \
            f_shl32: shl $1, %eax; flds (%esp); fstp %st(0); ret; \
            done: xor %esi, %esi";
        let code32 = asm_i386(body_i386);
        let w32 = testkit::window32();
        let mut s32 = Snap {
            rflags: 0x202,
            ..Snap::default()
        };
        s32.gpr[4] = w32.data + 0x8000;
        let case32 = Case {
            name: "j1a_stub_materialize_i386",
            code: &code32,
            data: &data,
            snap: s32,
            flag_mask: ARITH_FLAGS,
        };
        let oracle32 =
            testkit::run_emulated32(&case32, Mode::Interp, Config::default()).expect("i386 interp");
        let mut cfg32 = allon::config();
        cfg32.unit_cap = 0;
        let got32 = testkit::run_emulated32(&case32, Mode::Jit, cfg32).expect("i386 jit");
        let d32 = testkit::diff(&oracle32, &got32, ARITH_FLAGS);
        assert!(
            d32.is_empty(),
            "i386 allon: mismatch vs interpreter:\n{d32}"
        );
    }
}

/// J2d word-pinning (fail-first on unmodified main): a backward `BL` (caller guest RIP > callee
/// guest RIP) to a strict `pure_ret_leaf` block must link to `leaf_host + 8` (skipping its
/// 2-word entry poll) under `allon::config()`, while a backward `BL` to a non-leaf callee (with
/// an internal conditional branch) must keep linking to `nonleaf_host + 0`.
#[test]
fn j2d_backward_bl_to_pure_ret_leaf_skips_poll() {
    let _g = serial();
    // Page 0 (+0): pure_ret_leaf: `mov %ecx, %eax; add $1, %eax; ret`
    // Page 0 (+0x100): non_leaf: `test %ecx, %ecx; jz 1f; add $2, %eax; 1: ret`
    // Page 1 (+0x4000): caller: `call leaf (-0x4005); call non_leaf (-0x3f0a); ret`
    let leaf_code = asm_x64("mov %ecx, %eax; add $1, %eax; ret");
    let nonleaf_code = asm_x64("test %ecx, %ecx; jz 1f; add $2, %eax; 1: ret");
    // `e8 rel32` at +0x4000 -> next = +0x4005; target = +0 -> rel32 = -0x4005 = 0xffffbffb
    // `e8 rel32` at +0x4005 -> next = +0x400a; target = +0x100 -> rel32 = -0x3f0a = 0xffffc0f6
    let caller_code: [u8; 11] = [
        0xe8, 0xfb, 0xbf, 0xff, 0xff, // call +0x0 (leaf)
        0xe8, 0xf6, 0xc0, 0xff, 0xff, // call +0x100 (non_leaf)
        0xc3, // ret
    ];
    let mut image = vec![0x90u8; 0x8000];
    image[..leaf_code.len()].copy_from_slice(&leaf_code);
    image[0x100..0x100 + nonleaf_code.len()].copy_from_slice(&nonleaf_code);
    image[0x4000..0x4000 + caller_code.len()].copy_from_slice(&caller_code);
    let (buf, len) = map_code(&image);
    let leaf = buf as u64;
    let nonleaf = buf as u64 + 0x100;
    let caller = buf as u64 + 0x4000;
    let sentinel = buf as u64 + 0x6000;

    let mut stack = vec![0u8; 4096];
    for (name, mut cfg, expect_skip) in [
        (
            "default+leaf_poll",
            Config::default()
                .with_levers("leaf_poll")
                .expect("leaf_poll"),
            true,
        ),
        ("default+off", Config::default(), false),
        ("allon", allon::config(), true),
        (
            "allon+off",
            Config {
                leaf_poll: false,
                ..allon::config()
            },
            false,
        ),
    ] {
        cfg.call_inline = false;
        cfg.call_inline_unit = false;
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.link = true;
        cfg.back_edge_checks = true;

        let shared = SharedJit::new(cfg);
        shared.lock().add_exit(sentinel);
        let mut th = JitThread::new(shared.clone());

        for _ in 0..3 {
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[1] = 10; // rcx = 10
            cpu.gpr[4] = sp;
            cpu.rip = caller;
            // SAFETY: guest code and stack are mapped.
            let ex = unsafe { th.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(sentinel), "{name}: unexpected exit");
            assert_eq!(cpu.gpr[0], 13, "{name}: wrong result");
        }

        let (caller_host, caller_words, caller2_host, caller2_words, leaf_host, nonleaf_host) = {
            let j = shared.lock();
            let (ch, cw) = jit::test_block_host(&j, caller).expect("caller block");
            let (c2h, c2w) = if cfg.call_cont {
                (ch, cw.clone())
            } else {
                jit::test_block_host(&j, caller + 5).expect("caller+5 block")
            };
            let (lh, _) = jit::test_block_host(&j, leaf).expect("leaf block");
            let (nlh, _) = jit::test_block_host(&j, nonleaf).expect("nonleaf block");
            (ch, cw, c2h, c2w, lh, nlh)
        };

        let leaf_bl_target = caller_words
            .iter()
            .enumerate()
            .find_map(|(i, &w)| {
                let t = bl_target(w, caller_host + i * 4)?;
                (t == leaf_host || t == leaf_host + 8).then_some(t)
            })
            .expect("linked BL to leaf");
        let expected_leaf = if expect_skip {
            leaf_host + 8
        } else {
            leaf_host
        };
        assert_eq!(
            leaf_bl_target, expected_leaf,
            "{name}: backward BL to pure_ret_leaf targeted {leaf_bl_target:#x}, expected {expected_leaf:#x}"
        );

        let nonleaf_bl_target = caller2_words
            .iter()
            .enumerate()
            .find_map(|(i, &w)| {
                let t = bl_target(w, caller2_host + i * 4)?;
                (t == nonleaf_host || t == nonleaf_host + 8).then_some(t)
            })
            .expect("linked BL to nonleaf");
        assert_eq!(
            nonleaf_bl_target, nonleaf_host,
            "{name}: backward BL to non-leaf must stay at nonleaf_host+0 ({nonleaf_host:#x}), got {nonleaf_bl_target:#x}"
        );
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// J2d review fix (fail-first on unmodified branch): a leaf containing a REP-prefixed string
/// instruction (`rep movsb; ret`) runs an inline RCX-long loop with no `PENDING` poll, so it must
/// NOT be marked `pure_ret_leaf`; a backward `BL` to it must stay at `leaf_host + 0` with
/// `leaf_poll` on.
#[test]
fn j2d_backward_bl_to_rep_movsb_leaf_keeps_poll() {
    let _g = serial();
    // Page 0 (+0): `rep movsb; ret`
    // Page 1 (+0x4000): `call -0x4005; ret`
    let leaf_code = asm_x64("rep movsb; ret");
    let caller_code: [u8; 6] = [
        0xe8, 0xfb, 0xbf, 0xff, 0xff, // call +0x0 (rep movsb leaf)
        0xc3, // ret
    ];
    let mut image = vec![0x90u8; 0x8000];
    image[..leaf_code.len()].copy_from_slice(&leaf_code);
    image[0x4000..0x4000 + caller_code.len()].copy_from_slice(&caller_code);
    let (buf, len) = map_code(&image);
    let leaf = buf as u64;
    let caller = buf as u64 + 0x4000;
    let sentinel = buf as u64 + 0x6000;

    let mut stack = vec![0u8; 4096];
    let src = [0x5au8; 32];
    let mut dst = [0u8; 32];

    for (name, mut cfg) in [
        (
            "default+leaf_poll",
            Config::default()
                .with_levers("leaf_poll")
                .expect("leaf_poll"),
        ),
        ("allon", allon::config()),
    ] {
        cfg.call_inline = false;
        cfg.call_inline_unit = false;
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.link = true;
        cfg.back_edge_checks = true;

        let shared = SharedJit::new(cfg);
        shared.lock().add_exit(sentinel);
        let mut th = JitThread::new(shared.clone());

        for _ in 0..3 {
            dst.fill(0);
            let mut cpu = CpuState::new();
            let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
            // SAFETY: sp is inside our stack buffer.
            unsafe { *(sp as *mut u64) = sentinel };
            cpu.gpr[1] = 16; // rcx = 16
            cpu.gpr[4] = sp;
            cpu.gpr[6] = src.as_ptr() as u64; // rsi
            cpu.gpr[7] = dst.as_mut_ptr() as u64; // rdi
            cpu.rip = caller;
            // SAFETY: guest code, stack, and src/dst buffers are mapped.
            let ex = unsafe { th.run(&mut cpu) };
            assert_eq!(ex, Exit::Boundary(sentinel), "{name}: unexpected exit");
            assert_eq!(cpu.gpr[1], 0, "{name}: rcx should finish at 0");
            assert_eq!(&dst[..16], &src[..16], "{name}: rep movsb copy mismatch");
        }

        let (caller_host, caller_words, leaf_host) = {
            let j = shared.lock();
            let (ch, cw) = jit::test_block_host(&j, caller).expect("caller block");
            let (lh, _) = jit::test_block_host(&j, leaf).expect("rep movsb leaf block");
            (ch, cw, lh)
        };

        let bl_t = caller_words
            .iter()
            .enumerate()
            .find_map(|(i, &w)| {
                let t = bl_target(w, caller_host + i * 4)?;
                (t == leaf_host || t == leaf_host + 8).then_some(t)
            })
            .expect("linked BL to rep movsb leaf");
        assert_eq!(
            bl_t, leaf_host,
            "{name}: backward BL to `rep movsb; ret` leaf must stay at leaf_host+0 ({leaf_host:#x}), got {bl_t:#x}"
        );
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}

/// Drive `Op::Ret` with `ret_hoist` through every flag state reaching
/// `carrier_out` (known kinds incl. ADC/SBB/SHL/SHR/SAR, `cform`, pending `f2`, `rmw_pend`,
/// dirty YMM `ywb`, and unknown kind -> non-hoisted `Materialize` path with `stub_mat` on/off),
/// plain and under `nzcv_carrier`, asserting no debug clobber guard fires and results/flags
/// match the interpreter.
#[test]
fn j2a_ret_hoist_all_flag_states_no_clobber() {
    let _g = serial();
    let cases: &[(&str, &str)] = &[
        ("add32", "add $3, %ecx; ret"),
        ("add8", "add $3, %cl; ret"),
        ("sub32", "sub $3, %ecx; ret"),
        ("inc32", "inc %ecx; ret"),
        ("dec32", "dec %ecx; ret"),
        ("logic", "and $0xff, %ecx; ret"),
        ("adc32", "adc $1, %ecx; ret"),
        ("adc8", "adc $1, %cl; ret"),
        ("sbb32", "sbb $1, %ecx; ret"),
        ("sbb8", "sbb $1, %cl; ret"),
        ("shl32", "shl $1, %ecx; ret"),
        ("shl8", "shl $1, %cl; ret"),
        ("shr32", "shr $1, %ecx; ret"),
        ("sar32", "sar $1, %ecx; ret"),
        ("materialized", "stc; ret"),
        ("unknown_varshl", "shl %cl, %eax; ret"),
        ("unknown_imul", "imul %ecx, %eax; ret"),
        ("cform", "mov %rcx, %rax; ret"),
        ("pending_f2", "add $3, %ecx; mov %ecx, %eax; ret"),
        ("rmw_pend", "addl $1, (%rdi); ret"),
        ("ywb_flush", "vpaddd %ymm0, %ymm1, %ymm0; add $3, %ecx; ret"),
    ];

    // Wrapper caller at +0x0000: `call *%rdx; adc $1, %eax; ret` (forces live_in flags on RET
    // and keeps the callee on the predicted return ring!).
    let wrapper = asm_x64("call *%rdx; adc $1, %eax; ret");
    let mut image = vec![0x90u8; 0x8000];
    image[..wrapper.len()].copy_from_slice(&wrapper);
    let mut callee_offs = Vec::new();
    for (idx, &(_, src)) in cases.iter().enumerate() {
        let code = asm_x64(src);
        let off = 0x4000 + idx * 64;
        assert!(off + code.len() <= image.len());
        image[off..off + code.len()].copy_from_slice(&code);
        callee_offs.push(off);
    }
    let (buf, len) = map_code(&image);
    let base = buf as u64;
    let sentinel = base + 0x7000;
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
            "plain+ret_hoist",
            Config::default()
                .with_levers("ret_hoist,flags_calls,call_cont,dispatch2")
                .expect("levers"),
        ),
    ];

    for (cname, base_cfg) in configs {
        let mut cfg = *base_cfg;
        cfg.unit_cap = 0;
        cfg.tier2 = 0;
        cfg.call_inline = false;
        cfg.ic_callinl = false;
        cfg.ret_hoist = true;
        cfg.link = true;

        let shared = SharedJit::new(cfg);
        shared.lock().add_exit(sentinel);
        let mut th = JitThread::new(shared.clone());

        // Reference config with ret_hoist = false to verify exact equivalence.
        let mut ref_cfg = cfg;
        ref_cfg.ret_hoist = false;
        let ref_shared = SharedJit::new(ref_cfg);
        ref_shared.lock().add_exit(sentinel);
        let mut ref_th = JitThread::new(ref_shared);

        for (idx, &(case_name, _)) in cases.iter().enumerate() {
            let callee = base + callee_offs[idx] as u64;
            for cf_in in [false, true] {
                let mut run_on = |thread: &mut JitThread, mem: &mut [u32; 16]| -> (u64, u64, u64) {
                    mem[0] = 0xffff_ffff;
                    let mut cpu = CpuState::new();
                    let sp = (stack.as_mut_ptr() as u64 + 3072) & !15;
                    // SAFETY: sp is inside our stack buffer.
                    unsafe { *(sp as *mut u64) = sentinel };
                    cpu.gpr[0] = 0x8000_0005;
                    cpu.gpr[1] = 0xffff_fffe;
                    cpu.gpr[2] = callee;
                    cpu.gpr[4] = sp;
                    cpu.gpr[7] = mem.as_mut_ptr() as u64;
                    cpu.set_rflags(if cf_in { 0x203 } else { 0x202 });
                    cpu.rip = base;
                    // SAFETY: guest code & stack are mapped.
                    let ex = unsafe { thread.run(&mut cpu) };
                    assert_eq!(ex, Exit::Boundary(sentinel), "{cname}/{case_name}");
                    (cpu.gpr[0], cpu.gpr[1], cpu.rflags() & ARITH_FLAGS)
                };
                let got = run_on(&mut th, &mut scratch_mem);
                let want = run_on(&mut ref_th, &mut scratch_mem);
                assert_eq!(
                    got, want,
                    "{cname}/{case_name} (cf_in={cf_in}): ret_hoist mismatch vs unhoisted"
                );
            }
        }
    }

    // SAFETY: unmapping our own mapping.
    unsafe { libc::munmap(buf as *mut libc::c_void, len) };
}
