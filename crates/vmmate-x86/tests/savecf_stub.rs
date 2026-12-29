//! OPT-X64 Item 5 (Config::save_cf_stub):
//! 1. Shared register-only JIT stub (`Stubs::save_cf`) replaces the ~189-word inline dynamic
//!    `save_cf_body()` ladder at `DEC`/`INC` sites when `known == None` and `CF` is live out.
//!    Exact CF for every lazy-flags producer kind at every width (1/2/4/8 bytes), zero
//!    `HostSlot::SaveCf` helper calls, exact fault-time EFLAGS.
//! 2. Inline `SHR` (32/64-bit) materialization in `materialize_flags_body` eliminates the
//!    `materialize site=1 SHR/4` helper calls (e.g. `shr $4, %eax` before `rol`).

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, Config, fault};
use vmmate_x86::testkit::{self, Rng, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const CF: u64 = 0x1;
const PF: u64 = 0x4;
const AF: u64 = 0x10;
const ZF: u64 = 0x40;
const SF: u64 = 0x80;
const OF: u64 = 0x800;
const ARITH: u64 = CF | PF | AF | ZF | SF | OF | 0x400;

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    jit::HELPER_PROFILE.store(true, Ordering::Relaxed);
    testkit::lock()
}

fn cfg(levers: &str) -> Config {
    Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"))
}

/// Enable `savecf_stub` on top of `base` when the lever exists (so pre-implementation runs
/// still execute the assertions and report exact baseline word / helper counts before failing).
fn with_savecf_or_base(base: Config) -> (Config, bool) {
    match base.with_levers("savecf_stub") {
        Some(c) => (c, true),
        None => (base, false),
    }
}

fn base_x64_cfg(carrier: bool) -> Config {
    let mut c = cfg("every,ic,fault_flags,flaginl,statemap,flags2,rmw_pend");
    if carrier {
        c = c.with_levers("nzcv_carrier").expect("nzcv_carrier");
    }
    c
}

fn asm_all(bodies: &[String], bits32: bool) -> Vec<Vec<u8>> {
    let mut src = String::from(if bits32 { ".code32\n" } else { "" });
    for (n, b) in bodies.iter().enumerate() {
        src += &format!("_p{n}:\n{}\n", b.replace("; ", "\n"));
    }
    src += "_e:\n";
    let o = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble:\n{src}\n{e}"));
    (0..bodies.len())
        .map(|n| o.func(&format!("p{n}")).to_vec())
        .collect()
}

fn helper_calls(keys: &[&str]) -> u64 {
    jit::helper_profile()
        .into_iter()
        .filter(|(k, _)| keys.iter().any(|p| k.starts_with(p)))
        .map(|(_, n)| n)
        .sum()
}

fn write_window(w: Window, code: &[u8]) {
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: window is mapped read/write under testkit::lock().
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::write_bytes(w.data as *mut u8, 0x5a, 0x10000);
    }
}

fn run_one(w: Window, code: &[u8], init: &CpuState, mode: Mode, cfg: Config) -> (CpuState, Exit) {
    write_window(w, code);
    let end = w.code + code.len() as u64;
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(end);
    let mut cpu = Box::new(init.clone());
    cpu.rip = w.code;
    cpu.bits32 = cfg.bits32 as u64;
    // SAFETY: code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    assert!(
        !matches!(exit, Exit::Boundary(a) if a != end),
        "unexpected boundary: {exit:x?}"
    );
    (*cpu, exit)
}

fn diff_state(a: &CpuState, b: &CpuState, ea: &Exit, eb: &Exit, bits32: bool) -> String {
    let mut s = String::new();
    if ea != eb {
        s.push_str(&format!("  exit: interp={ea:?} jit={eb:?}\n"));
    }
    let nreg = if bits32 { 8 } else { 16 };
    let mask = if bits32 { 0xffff_ffff } else { u64::MAX };
    for r in 0..nreg {
        let va = a.gpr[r] & mask;
        let vb = b.gpr[r] & mask;
        if va != vb {
            s.push_str(&format!("  gpr[{r}]: interp={va:#x} jit={vb:#x}\n"));
        }
    }
    let fa = a.rflags() & ARITH;
    let fb = b.rflags() & ARITH;
    if fa != fb {
        s.push_str(&format!("  rflags: interp={fa:#x} jit={fb:#x}\n"));
    }
    s
}

/// Producer snippets covering every lazy-flags kind (ADD, SUB, CMP, NEG, ADC, SBB, LOGIC,
/// SHL, SHR, SAR, IMUL, INC, DEC, MATERIALIZED) at 8/16/32(/64)-bit widths.
fn all_producers(bits32: bool) -> Vec<(&'static str, String)> {
    let mut v: Vec<(&'static str, String)> = vec![
        // ADD (8, 16, 32)
        ("add8_nc", "add %cl, %al".into()),
        ("add8_c", "add %bl, %al".into()),
        ("add16_nc", "add %cx, %ax".into()),
        ("add16_c", "add %bx, %ax".into()),
        ("add32_nc", "add %ecx, %eax".into()),
        ("add32_c", "add %ebx, %eax".into()),
        // SUB / CMP (8, 16, 32)
        ("sub8_nc", "sub %cl, %al".into()),
        ("sub8_c", "sub %bl, %al".into()),
        ("sub16_nc", "sub %cx, %ax".into()),
        ("sub16_c", "sub %bx, %ax".into()),
        ("sub32_nc", "sub %ecx, %eax".into()),
        ("sub32_c", "sub %ebx, %eax".into()),
        ("cmp8", "cmp %bl, %al".into()),
        ("cmp16", "cmp %bx, %ax".into()),
        ("cmp32", "cmp %ebx, %eax".into()),
        // NEG (8, 16, 32)
        ("neg8_nz", "neg %al".into()),
        ("neg8_z", "xor %al, %al; neg %al".into()),
        ("neg16_nz", "neg %ax".into()),
        ("neg32_nz", "neg %eax".into()),
        // ADC (8, 16, 32) — including r == a && cin == 1 (al + 0xff + 1)
        ("adc8_c0", "clc; adc %cl, %al".into()),
        ("adc8_c1_wrap", "stc; mov $0xff, %bl; adc %bl, %al".into()),
        ("adc8_c1_nc", "stc; mov $0x01, %bl; adc %bl, %al".into()),
        (
            "adc16_c1_wrap",
            "stc; mov $0xffff, %bx; adc %bx, %ax".into(),
        ),
        ("adc16_c0", "clc; adc %cx, %ax".into()),
        (
            "adc32_c1_wrap",
            "stc; mov $0xffffffff, %ebx; adc %ebx, %eax".into(),
        ),
        ("adc32_c0", "clc; adc %ecx, %eax".into()),
        // SBB (8, 16, 32) — including a == b && cin == 1
        ("sbb8_eq_c1", "stc; mov %al, %bl; sbb %bl, %al".into()),
        ("sbb8_eq_c0", "clc; mov %al, %bl; sbb %bl, %al".into()),
        ("sbb8_lt", "clc; sbb %bl, %al".into()),
        ("sbb16_eq_c1", "stc; mov %ax, %bx; sbb %bx, %ax".into()),
        ("sbb16_eq_c0", "clc; mov %ax, %bx; sbb %bx, %ax".into()),
        ("sbb32_eq_c1", "stc; mov %eax, %ebx; sbb %ebx, %eax".into()),
        ("sbb32_eq_c0", "clc; mov %eax, %ebx; sbb %ebx, %eax".into()),
        // LOGIC (8, 16, 32)
        ("and8", "stc; and %cl, %al".into()),
        ("or16", "stc; or %cx, %ax".into()),
        ("xor32", "stc; xor %ecx, %eax".into()),
        ("test32", "stc; test %ecx, %eax".into()),
        // SHL (8, 16, 32) — count 1, count == bits, count > bits via %cl
        ("shl8_1", "shl $1, %al".into()),
        ("shl8_cl8", "mov $8, %cl; shl %cl, %al".into()),
        ("shl8_cl9", "mov $9, %cl; shl %cl, %al".into()),
        ("shl16_1", "shl $1, %ax".into()),
        ("shl16_cl16", "mov $16, %cl; shl %cl, %ax".into()),
        ("shl16_cl17", "mov $17, %cl; shl %cl, %ax".into()),
        ("shl32_1", "shl $1, %eax".into()),
        ("shl32_4", "shl $4, %eax".into()),
        ("shl32_cl31", "mov $31, %cl; shl %cl, %eax".into()),
        // SHR (8, 16, 32) — count 1, 4, bits, >bits via %cl
        ("shr8_1", "shr $1, %al".into()),
        ("shr8_cl8", "mov $8, %cl; shr %cl, %al".into()),
        ("shr8_cl9", "mov $9, %cl; shr %cl, %al".into()),
        ("shr16_1", "shr $1, %ax".into()),
        ("shr16_cl16", "mov $16, %cl; shr %cl, %ax".into()),
        ("shr16_cl17", "mov $17, %cl; shr %cl, %ax".into()),
        ("shr32_1", "shr $1, %eax".into()),
        ("shr32_4", "shr $4, %eax".into()),
        ("shr32_cl31", "mov $31, %cl; shr %cl, %eax".into()),
        ("bt32", "bt $5, %eax".into()),
        // SAR (8, 16, 32) — positive & negative, count 1, bits-1, >bits
        ("sar8_neg_1", "or $0x80, %al; sar $1, %al".into()),
        (
            "sar8_neg_cl10",
            "or $0x80, %al; mov $10, %cl; sar %cl, %al".into(),
        ),
        (
            "sar8_pos_cl10",
            "and $0x7f, %al; mov $10, %cl; sar %cl, %al".into(),
        ),
        ("sar16_neg_1", "or $0x8000, %ax; sar $1, %ax".into()),
        (
            "sar16_neg_cl20",
            "or $0x8000, %ax; mov $20, %cl; sar %cl, %ax".into(),
        ),
        ("sar32_neg_1", "or $0x80000000, %eax; sar $1, %eax".into()),
        ("sar32_pos_4", "and $0x7fffffff, %eax; sar $4, %eax".into()),
        // IMUL (16, 32)
        ("imul16", "imul %bx, %ax".into()),
        ("imul32", "imul %ebx, %eax".into()),
        // INC / DEC (preserve prior CF=0 and CF=1)
        ("inc32_c0", "clc; inc %eax".into()),
        ("inc32_c1", "stc; inc %eax".into()),
        ("dec32_c0", "clc; dec %eax".into()),
        ("dec32_c1", "stc; dec %eax".into()),
        // MATERIALIZED (STC / CLC)
        ("mat_stc", "stc".into()),
        ("mat_clc", "clc".into()),
    ];
    if !bits32 {
        v.extend([
            ("add64_nc", "add %rcx, %rax".into()),
            ("add64_c", "add %rbx, %rax".into()),
            ("sub64_nc", "sub %rcx, %rax".into()),
            ("sub64_c", "sub %rbx, %rax".into()),
            ("cmp64", "cmp %rbx, %rax".into()),
            ("neg64_nz", "neg %rax".into()),
            ("adc64_c1_wrap", "stc; mov $-1, %rbx; adc %rbx, %rax".into()),
            ("adc64_c0", "clc; adc %rcx, %rax".into()),
            ("sbb64_eq_c1", "stc; mov %rax, %rbx; sbb %rbx, %rax".into()),
            ("sbb64_eq_c0", "clc; mov %rax, %rbx; sbb %rbx, %rax".into()),
            ("and64", "stc; and %rcx, %rax".into()),
            ("shl64_1", "shl $1, %rax".into()),
            ("shl64_cl63", "mov $63, %cl; shl %cl, %rax".into()),
            ("shr64_1", "shr $1, %rax".into()),
            ("shr64_4", "shr $4, %rax".into()),
            ("shr64_cl63", "mov $63, %cl; shr %cl, %rax".into()),
            ("bt64", "bt $37, %rax".into()),
            ("sar64_neg_1", "bts $63, %rax; sar $1, %rax".into()),
            (
                "sar64_neg_cl63",
                "bts $63, %rax; mov $63, %cl; sar %cl, %rax".into(),
            ),
            ("imul64", "imul %rbx, %rax".into()),
        ]);
    }
    v
}

fn init_state(w: Window, rng: &mut Rng, bits32: bool, fault_rdi: bool) -> CpuState {
    let mut cpu = CpuState::new();
    let mask = if bits32 { 0xffff_ffff } else { u64::MAX };
    // Ensure high bits vary so carry/borrow/shift edges fire reliably
    cpu.gpr[0] = (rng.u64() | 0x8000_0001_0000_8081) & mask;
    cpu.gpr[1] = (rng.u64() & 0x3f) | 1;
    cpu.gpr[2] = (rng.u64() | 0x10) & mask;
    cpu.gpr[3] = (rng.u64() | 0xf000_0000_ffff_ffff) & mask;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.gpr[5] = w.data + 0x4000;
    cpu.gpr[6] = w.data + 0x2000;
    cpu.gpr[7] = if fault_rdi { 0x10 } else { w.data + 0x3000 };
    if !bits32 {
        for r in 8..16 {
            cpu.gpr[r] = rng.u64();
        }
    }
    cpu.set_rflags(0x202);
    cpu
}

#[test]
fn savecf_stub_all_producers_x64_exact_and_zero_helpers() {
    let _g = setup();
    let w = testkit::window();
    let producers = all_producers(false);
    // Cross a block boundary (indirect jump / taken branch into a fresh entry) so `known == None`
    // at `dec`/`inc`, then read CF with `adc` + `setc` and keep other flags live.
    let mut bodies = Vec::new();
    let mut labels = Vec::new();
    for (name, prod) in &producers {
        for (op_name, incdec) in [
            ("dec32", "dec %edx"),
            ("inc32", "inc %edx"),
            ("dec64", "dec %r8"),
            ("inc8", "inc %dl"),
            ("dec16", "dec %dx"),
        ] {
            // Force block boundary before inc/dec: a conditional jump `jne 1f; nop; 1:` splits
            // the block in tier-1 (or jumps over a nop), leaving `known == None` at label `1:`.
            bodies.push(format!(
                "{prod}; je 1f; jmp 1f; 1: {incdec}; adc $0, %r9; setc %r10b"
            ));
            labels.push(format!("{name} -> {op_name}"));
        }
    }
    let codes = asm_all(&bodies, false);

    let mut bad = Vec::new();
    let mut total_savecf_helpers = 0u64;
    let mut lever_present = false;
    for carrier in [false, true] {
        let (cfg_on, has_lever) = with_savecf_or_base(base_x64_cfg(carrier));
        lever_present = has_lever;
        let mut rng = Rng(0x5a7e_cf01_2026_1203u64 ^ (carrier as u64));
        for (idx, code) in codes.iter().enumerate() {
            let st = init_state(w, &mut rng, false, false);
            let (ci, ei) = run_one(w, code, &st, Mode::Interp, Config::default());
            let before = helper_calls(&["save_cf"]);
            let (cj, ej) = run_one(w, code, &st, Mode::Jit, cfg_on);
            let after = helper_calls(&["save_cf"]);
            total_savecf_helpers += after - before;
            let d = diff_state(&ci, &cj, &ei, &ej, false);
            if !d.is_empty() {
                bad.push(format!("{} (carrier={carrier}):\n{d}", labels[idx]));
            }
        }
    }
    eprintln!(
        "savecf_stub_all_producers_x64: {} cases x 2 (carrier off/on), lever={lever_present}, save_cf helpers={total_savecf_helpers}",
        codes.len()
    );
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
    assert!(
        lever_present,
        "Config::with_levers(\"savecf_stub\") is missing (save_cf helpers={total_savecf_helpers})"
    );
    assert_eq!(
        total_savecf_helpers, 0,
        "expected 0 HostSlot::SaveCf helper calls across all producers/widths, got {total_savecf_helpers}"
    );
}

#[test]
fn savecf_stub_all_producers_i386_exact_and_zero_helpers() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    let w = testkit::window32();
    let producers = all_producers(true);
    let mut bodies = Vec::new();
    let mut labels = Vec::new();
    for (name, prod) in &producers {
        for (op_name, incdec) in [
            ("dec32", "dec %edx"),
            ("inc8", "inc %dl"),
            ("dec16", "dec %dx"),
        ] {
            bodies.push(format!(
                "{prod}; je 1f; jmp 1f; 1: {incdec}; adc $0, %esi; setc %dl"
            ));
            labels.push(format!("{name} -> {op_name}"));
        }
    }
    let codes = asm_all(&bodies, true);

    let mut bad = Vec::new();
    let mut total_savecf_helpers = 0u64;
    let mut lever_present = false;
    for carrier in [false, true] {
        let mut base = cfg("every,ic,fault_flags,flaginl,statemap,flags2,rmw_pend");
        base.bits32 = true;
        if carrier {
            base = base.with_levers("nzcv_carrier").expect("nzcv_carrier");
        }
        let (cfg_on, has_lever) = with_savecf_or_base(base);
        lever_present = has_lever;
        let mut rng = Rng(0x325a_7ecf_1122_3344u64 ^ (carrier as u64));
        for (idx, code) in codes.iter().enumerate() {
            let st = init_state(w, &mut rng, true, false);
            let (ci, ei) = run_one(
                w,
                code,
                &st,
                Mode::Interp,
                Config {
                    bits32: true,
                    ..Config::default()
                },
            );
            let before = helper_calls(&["save_cf"]);
            let (cj, ej) = run_one(w, code, &st, Mode::Jit, cfg_on);
            let after = helper_calls(&["save_cf"]);
            total_savecf_helpers += after - before;
            let d = diff_state(&ci, &cj, &ei, &ej, true);
            if !d.is_empty() {
                bad.push(format!("{} (carrier={carrier}):\n{d}", labels[idx]));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
    assert!(lever_present, "savecf_stub lever missing");
    assert_eq!(
        total_savecf_helpers, 0,
        "got {total_savecf_helpers} save_cf helper calls"
    );
}

#[test]
fn savecf_stub_fault_after_dec_exact_eflags() {
    let _g = setup();
    let w = testkit::window();
    let producers = [
        ("add32_c", "add %ebx, %eax"),
        ("sub32_c", "sub %ebx, %eax"),
        ("adc8_c1", "stc; mov $0xff, %bl; adc %bl, %al"),
        ("sbb8_eq_c1", "stc; mov %al, %bl; sbb %bl, %al"),
        ("shr32_4", "shr $4, %eax"),
        ("shl16_1", "shl $1, %ax"),
        ("sar8_neg", "or $0x80, %al; mov $10, %cl; sar %cl, %al"),
        ("and32", "stc; and %ecx, %eax"),
        ("stc", "stc"),
        ("clc", "clc"),
    ];
    let bodies: Vec<String> = producers
        .iter()
        .map(|(_, p)| format!("{p}; je 1f; jmp 1f; 1: dec %edx; mov (%rdi), %eax"))
        .collect();
    let codes = asm_all(&bodies, false);

    let oracle_cfg = Config {
        interp_only: true,
        ..Config::default()
    };
    let mut bad = Vec::new();
    let mut lever_present = false;
    for carrier in [false, true] {
        let (cfg_on, has_lever) = with_savecf_or_base(base_x64_cfg(carrier));
        lever_present = has_lever;
        let mut rng = Rng(0xfa11_5acf_0001_0002u64 ^ (carrier as u64));
        for ((name, _), code) in producers.iter().zip(&codes) {
            let st = init_state(w, &mut rng, false, true);
            let (ci, ei) = run_one(w, code, &st, Mode::Jit, oracle_cfg);
            let (cj, ej) = run_one(w, code, &st, Mode::Jit, cfg_on);
            assert!(
                matches!(ei, Exit::Fault(_)),
                "{name}: expected fault from oracle, got {ei:?}"
            );
            let d = diff_state(&ci, &cj, &ei, &ej, false);
            if !d.is_empty() {
                bad.push(format!("{name} (carrier={carrier}):\n{d}"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "fault-after-dec EFLAGS mismatches:\n{}",
        bad.join("\n")
    );
    assert!(
        lever_present,
        "Config::with_levers(\"savecf_stub\") is missing"
    );
}

#[test]
fn savecf_stub_words_per_dec_site() {
    let _g = setup();
    // Hot x264 pattern: unknown entry flags, `dec %edx; jg head`, with CF live out (e.g.
    // consumed after loop exit or by a caller). Translate the block starting at `dec %edx`
    // directly so `known == None` and `CF` is live out.
    let bodies = vec![
        "dec %edx; jg 1f; adc $0, %eax; 1: ret".to_string(),
        "inc %edx; jb 1f; nop; 1: ret".to_string(),
        // `shl %cl` clears both `known` and `nz_cur`, so `dec` hits `save_cf_body`'s
        // dynamic path even when `VMMATE_X86_LEVERS_FORCE=nzcv_carrier` is active.
        "shl %cl, %eax; dec %edx; jg 1f; adc $0, %eax; 1: ret".to_string(),
    ];
    for bits32 in [false, true] {
        let codes = asm_all(&bodies, bits32);
        let w = testkit::window();
        let mut off_cfg = cfg("every,ic,fault_flags,flaginl,statemap,flags2,rmw_pend");
        off_cfg.bits32 = bits32;
        let (on_cfg, has_lever) = with_savecf_or_base(off_cfg);

        for (i, code) in codes.iter().enumerate() {
            write_window(w, code);
            let mut j_off = jit::Jit::new(off_cfg);
            let mut j_on = jit::Jit::new(on_cfg);
            let mut ws = jit::codegen_words_in_place(&mut [&mut j_off, &mut j_on], w.code);
            let w_off = ws.remove(0).expect("translate off").len();
            let w_on = ws.remove(0).expect("translate on").len();
            let saved = w_off.saturating_sub(w_on);
            let carrier_forced = j_off.config().nzcv_carrier;
            eprintln!(
                "savecf_stub_words_per_dec_site[bits32={bits32} case={i} carrier={carrier_forced}]: off={w_off} words, on={w_on} words (saved={saved}, lever={has_lever})"
            );
            assert!(
                has_lever,
                "savecf_stub lever missing (baseline off={w_off} words)"
            );
            // Under forced nzcv_carrier, block-entry `dec`/`inc` (cases 0, 1) have
            // `nz_cur = Some(NZCV)` and never enter the unknown-producer ladder; case 2
            // (`shl %cl; dec`) always enters it.
            if !carrier_forced || i == 2 {
                assert!(
                    saved >= 100,
                    "expected >= 100 words saved per DEC/INC site (bits32={bits32} case={i}): off={w_off}, on={w_on}, saved={saved}"
                );
            }
        }
    }
}

#[test]
fn materialize_shr4_zero_helper_calls() {
    let _g = setup();
    let w = testkit::window();
    // Covers both:
    // - same-block `known == Some((SHR, 4|8))` before `rol $1, %ecx` (site=1) and `pushf`
    // - cross-block `known == None` (`SHR/4` and `SHR/8` across branch) before `rol $1, %ecx` (site=1)
    //   which is the exact 98k-call `materialize site=1 SHR/4` hotspot in prof128c0c!
    let bodies = vec![
        // Same-block SHR/4 -> ROL (materialize site=1) with ZF/SF/PF live out
        "shr $4, %eax; rol $1, %ecx; pushf; pop %r11".to_string(),
        // Cross-block SHR/4 -> ROL (known == None, materialize site=1 SHR/4!)
        "shr $4, %eax; je 1f; jmp 1f; 1: rol $1, %ecx; pushf; pop %r11".to_string(),
        // Same-block SHR/8 -> ROL + PUSHF
        "shr $4, %rax; rol $1, %ecx; pushf; pop %r11".to_string(),
        // Cross-block SHR/8 -> ROL + PUSHF
        "shr $4, %rax; je 1f; jmp 1f; 1: rol $1, %ecx; pushf; pop %r11".to_string(),
        // SHR/4 by 1 (OF = MSB of original, CF = bit 0 of original)
        "shr $1, %eax; je 1f; jmp 1f; 1: rol $1, %ecx; pushf; pop %r11".to_string(),
        // SHR/4 by CL (count in 1..31)
        "shr %cl, %eax; je 1f; jmp 1f; 1: rol $1, %ecx; pushf; pop %r11".to_string(),
        // BT (records SHR/8) -> ROL + PUSHF
        "bt $5, %rax; je 1f; jmp 1f; 1: rol $1, %ecx; pushf; pop %r11".to_string(),
    ];
    let codes = asm_all(&bodies, false);

    // Edge inputs covering MSB=0/1, LSB=0/1, zero result, parity even/odd, count=1/4/31
    let edge_eax: &[u64] = &[
        0x0000_0000_0000_0000,
        0x0000_0000_8000_0010,
        0x0000_0000_8000_0008,
        0x0000_0000_7fff_fff7,
        0xffff_ffff_ffff_ffff,
        0x8000_0000_0000_0001,
        0xdead_beef_cafe_babe,
    ];

    let mut bad = Vec::new();
    let mut off_calls = 0u64;
    let mut on_calls = 0u64;
    let mut on_site1 = 0u64;
    let mut lever_present = false;
    let mut carrier_forced = false;

    for carrier in [false, true] {
        let cfg_off = base_x64_cfg(carrier);
        let (cfg_on, has_lever) = with_savecf_or_base(cfg_off);
        lever_present = has_lever;
        if !carrier {
            carrier_forced = jit::Jit::new(cfg_off).config().nzcv_carrier;
        }
        let mut rng = Rng(0x5424_0000_1234_5678u64 ^ (carrier as u64));
        for (bi, code) in codes.iter().enumerate() {
            for &eax in edge_eax {
                let mut st = init_state(w, &mut rng, false, false);
                st.gpr[0] = eax;
                st.gpr[1] = (rng.u64() % 31) + 1; // cl in 1..=31
                let (ci, ei) = run_one(w, code, &st, Mode::Interp, Config::default());

                let b0 = helper_calls(&["materialize"]);
                let (coff, eoff) = run_one(w, code, &st, Mode::Jit, cfg_off);
                let b1 = helper_calls(&["materialize"]);
                let s1_0 = helper_calls(&["materialize site=1 "]);
                let (con, eon) = run_one(w, code, &st, Mode::Jit, cfg_on);
                let b2 = helper_calls(&["materialize"]);
                let s1_1 = helper_calls(&["materialize site=1 "]);

                if !carrier {
                    off_calls += b1 - b0;
                    on_calls += b2 - b1;
                }
                on_site1 += s1_1 - s1_0;
                let d1 = diff_state(&ci, &coff, &ei, &eoff, false);
                if !d1.is_empty() {
                    bad.push(format!(
                        "body {bi} eax={eax:#x} off carrier={carrier}:\n{d1}"
                    ));
                }
                let d2 = diff_state(&ci, &con, &ei, &eon, false);
                if !d2.is_empty() {
                    bad.push(format!(
                        "body {bi} eax={eax:#x} on carrier={carrier}:\n{d2}"
                    ));
                }
            }
        }
    }
    eprintln!(
        "materialize_shr4_zero_helper_calls: carrier_forced={carrier_forced}, materialize off={off_calls}, on={on_calls}, on_site1={on_site1}, lever={lever_present}"
    );
    assert!(bad.is_empty(), "mismatches:\n{}", bad.join("\n"));
    assert!(
        off_calls > 0,
        "expected baseline (savecf_stub off) to make materialize helper calls for SHR/4"
    );
    assert!(
        lever_present,
        "Config::with_levers(\"savecf_stub\") is missing (baseline materialize helpers={off_calls})"
    );
    assert_eq!(
        on_site1, 0,
        "expected 0 materialize site=1 helper calls for SHR/4|8 with savecf_stub on, got {on_site1}"
    );
    if !carrier_forced {
        assert_eq!(
            on_calls, 0,
            "expected 0 total materialize helper calls for SHR/4|8 (carrier off) with savecf_stub on, got {on_calls}"
        );
    }
}
