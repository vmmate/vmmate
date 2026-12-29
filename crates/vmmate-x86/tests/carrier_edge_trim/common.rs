//! OPT-X64 Item 2 (`Config::carrier_edge_trim`, `VMMATE_X86_CARRIER_EDGE_TRIM`):
//! - Part a (`Inl::Ret`): moves `carrier_out` to the cold `inl_miss` tail, dropping the hot
//!   `msr nzcv, x7; mrs x7, nzcv; movz x13, #0x40f` round-trip while keeping `inl_miss` exact;
//! - Part b (`ycache_loop` / `warm_back` back edge): skips `carrier_out` + `carrier_save` on
//!   the back edge when the loop head has no non-fault flag reader before its first flag writer,
//!   keeping exact lazy-record flags at faults and at `yc_head`'s safe point and converting once
//!   on the fall-through exit;
//! - Part b2 (intact host `NZCV`): elides `msr nzcv, x7` in `carrier_out` when `known == NZCV`
//!   and no emitted word since `carrier_save()` wrote host `NZCV` or called out (e.g. `CallInd`).
//!
//! Included by both `vmmate-x86`'s `tests/carrier_edge_trim` and `vmmate-xtajit`'s
//! `tests/carrier_edge_trim_engine`.

use super::{configs, configs32};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};
use vmmate_x86::jit::{self, Config, JitThread, SAFE_POINT, SharedJit, fault};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// A flag-transfer case: its label, its body and how it sets the state up.
type Case<'a> = (&'a str, String, Box<dyn Fn(&mut CpuState)>);
/// A fault case: its label, its body, whether it faults, and how it sets the state up.
type FaultCase<'a> = (&'a str, String, bool, Box<dyn Fn(&mut CpuState)>);

/// CF PF AF ZF SF OF and DF.
const FLAGS: u64 = 0x8d5 | 0x400;

const MRS_NZCV_X7: u32 = 0xd53b_4207;
const MSR_NZCV_X7: u32 = 0xd51b_4207;

fn setup() -> Option<std::sync::MutexGuard<'static, ()>> {
    if !jit::has_flagm() {
        if cfg!(target_os = "macos") {
            panic!("FEAT_FlagM not detected on macOS");
        }
        eprintln!("carrier_edge_trim: no FEAT_FlagM on this host: skipped");
        return None;
    }
    fault::install_guest_faults();
    Some(testkit::lock())
}

fn window_of(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

fn assemble(body: &str, bits32: bool) -> Vec<u8> {
    let hdr = if bits32 { ".code32\n" } else { "" };
    let src = format!("{hdr}_p0:\n{}\n_e:\n", body.replace("; ", "\n"));
    let o = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble failed:\n{src}\n{e}"));
    o.func("p0").to_vec()
}

fn base_cpu(bits32: bool) -> CpuState {
    let w = window_of(bits32);
    let mut c = CpuState::new();
    c.bits32 = bits32 as u64;
    c.gpr[4] = w.data + 0x8000; // RSP / ESP
    c.gpr[5] = w.data + 0x4000; // RBP / EBP
    c.gpr[6] = w.data + 0x1000; // RSI / ESI
    c.gpr[7] = w.data + 0x2000; // RDI / EDI
    c.gpr[2] = w.data + 0x3000; // RDX / EDX
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    for r in 0..16 {
        c.xmm[r] = [r as u64 * 0x0101_0101 + 3, r as u64 + 1];
        c.ymmh[r] = [r as u64 * 0x0202_0202 + 5, r as u64 + 17];
    }
    c
}

struct End {
    cpu: CpuState,
    data: Vec<u8>,
    exit: Exit,
}

fn exec(code: &[u8], st: &CpuState, mode: Mode, mut cfg: Config) -> End {
    let bits32 = st.bits32 != 0;
    let w = window_of(bits32);
    let init_data: Vec<u8> = (0..0x10000u32).map(|k| (k * 7 + 3) as u8).collect();
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: testkit::lock() serializes all access to the test window.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(init_data.as_ptr(), w.data as *mut u8, init_data.len());
    }
    cfg.bits32 = bits32;
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = Box::new(st.clone());
    cpu.rip = w.code;
    // SAFETY: code and data live in the mapped test window.
    let exit = unsafe { emu.run(&mut cpu) };
    // SAFETY: read back data region after execution.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, init_data.len()) }.to_vec();
    End {
        cpu: *cpu,
        data,
        exit,
    }
}

fn diff(a: &End, b: &End) -> String {
    let mut s = String::new();
    if a.exit != b.exit {
        s += &format!("  exit: oracle {:x?} JIT {:x?}\n", a.exit, b.exit);
    }
    if a.cpu.rip != b.cpu.rip && matches!(a.exit, Exit::Fault(_)) {
        s += &format!("  rip: oracle {:#x} JIT {:#x}\n", a.cpu.rip, b.cpu.rip);
    }
    let ngpr = if a.cpu.bits32 != 0 { 8 } else { 16 };
    for r in 0..ngpr {
        if a.cpu.gpr[r] != b.cpu.gpr[r] {
            s += &format!(
                "  r{r}: oracle {:#x} JIT {:#x}\n",
                a.cpu.gpr[r], b.cpu.gpr[r]
            );
        }
    }
    let (fa, fb) = (a.cpu.rflags() & FLAGS, b.cpu.rflags() & FLAGS);
    if fa != fb {
        s += &format!("  rflags: oracle {fa:#x} JIT {fb:#x}\n");
    }
    for r in 0..ngpr {
        if a.cpu.xmm[r] != b.cpu.xmm[r] || a.cpu.ymmh[r] != b.cpu.ymmh[r] {
            s += &format!("  ymm{r} mismatch\n");
        }
    }
    if let Some(k) = (0..a.data.len()).find(|&k| a.data[k] != b.data[k]) {
        s += &format!(
            "  data[{k:#x}]: oracle {:#04x} JIT {:#04x}\n",
            a.data[k], b.data[k]
        );
    }
    s
}

fn words_of(code: &[u8], cfg: Config) -> Vec<u32> {
    let w = testkit::window();
    // SAFETY: testkit::lock() serializes all access to the test window.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    jit::block_words(cfg, w.code).expect("block_words")
}

/// Non-flag-clobbering 6-flag consumer (reads CF, OF, ZF, SF, PF, AF via jcc + LAHF + PUSHFQ).
const CONSUMER_64: &str = concat!(
    "pushfq; pop %r11; ",
    "mov $0, %r8d; ",
    "jnc 10f; lea 1(%r8), %r8; 10: ",
    "jno 11f; lea 2(%r8), %r8; 11: ",
    "jnz 12f; lea 4(%r8), %r8; 12: ",
    "jns 13f; lea 8(%r8), %r8; 13: ",
    "jnp 14f; lea 16(%r8), %r8; 14: ",
    "ja 15f; lea 32(%r8), %r8; 15: ",
    "jge 16f; lea 64(%r8), %r8; 16: ",
    "jg 17f; lea 128(%r8), %r8; 17: ",
    "lahf; movzx %ah, %edx"
);

const CONSUMER_32: &str = concat!(
    "pushfl; pop %ebp; ",
    "mov $0, %edx; ",
    "jnc 10f; lea 1(%edx), %edx; 10: ",
    "jno 11f; lea 2(%edx), %edx; 11: ",
    "jnz 12f; lea 4(%edx), %edx; 12: ",
    "jns 13f; lea 8(%edx), %edx; 13: ",
    "jnp 14f; lea 16(%edx), %edx; 14: ",
    "ja 15f; lea 32(%edx), %edx; 15: ",
    "jge 16f; lea 64(%edx), %edx; 16: ",
    "jg 17f; lea 128(%edx), %edx; 17: ",
    "lahf; movzx %ah, %esi"
);

/// Word-count / codegen test: verifies that `carrier_edge_trim` removes:
/// 1. Hot-path `msr nzcv, x7` and `mrs x7, nzcv` at `Inl::Ret` (a caller with an aligned
///    256-bit load before an inlined AVX2 leaf);
/// 2. Per-iteration `mrs x7, nzcv` on a counted `ycache_loop` back edge (a counted loop of
///    256-bit vector adds);
/// 3. Redundant `msr nzcv, x7` before `CallInd` when host `NZCV` is untouched since `carrier_save`
///    (a short register-setup sequence into an indirect call).
#[test]
fn carrier_edge_trim_drops_hot_mrs_msr_words() {
    let Some(_g) = setup() else { return };
    let mut bad = Vec::new();

    // 1. Inl::Ret hot path (vmovdqa alignment tst clobbers NZCV earlier so
    //    only Inl::Ret's redundant msr; mrs; movz should disappear, leaving the outer ret's msr
    //    intact).
    let inl_body = concat!(
        "vmovdqa (%rsi), %ymm0; ",
        "call 1f; ",
        "vmovdqu %ymm0, (%rdi); ",
        "ret; ",
        "1: vmovdqu (%rdx), %ymm1; vpaddw %ymm1, %ymm0, %ymm0; ret"
    );
    let inl_code = assemble(inl_body, false);

    // 2. Counted ycache_loop back edge (a counted loop of 256-bit adds; loop body reads no flags
    //    before `sub $1, %ecx; jg 0b`). Between yc_head (word 4) and the backward `b.gt`, there
    //    must be zero `mrs x7, nzcv` words.
    let yc_body = concat!(
        "0: vmovdqu (%rsi), %ymm0; ",
        "vpaddw %ymm1, %ymm0, %ymm0; ",
        "vmovdqu %ymm0, (%rdi); ",
        "add $32, %rsi; ",
        "add $32, %rdi; ",
        "sub $1, %ecx; ",
        "jg 0b; ",
        "ret"
    );
    let yc_code = assemble(yc_body, false);

    // 3. CallInd with intact NZCV: zero NZCV writers between entry
    //    `carrier_save()` and `call *%rax`.
    let callind_body = concat!(
        "lea 1f(%rip), %rax; ",
        "mov %rdi, %r8; ",
        "call *%rax; ",
        "mov $1, %eax; ",
        "jmp 2f; ",
        "1: adc $0, %edx; ret; ",
        "2:"
    );
    let callind_code = assemble(callind_body, false);

    // 4. Negative-guard check for b2: CallInd AFTER `vmovdqa (%rsi), %ymm0` (whose alignment
    //    `tst` clobbers host NZCV) MUST keep its `msr nzcv, x7` before BL/BLR.
    let callind_clobber_body = concat!(
        "vmovdqa (%rsi), %ymm0; ",
        "lea 1f(%rip), %rax; ",
        "call *%rax; ",
        "vmovdqu %ymm0, (%rdi); ",
        "jmp 2f; ",
        "1: adc $0, %edx; ret; ",
        "2:"
    );
    let callind_clobber_code = assemble(callind_clobber_body, false);

    // 5. Intact-NZCV `Inl::Ret` (pure `vmovdqu` without `vmovdqa` alignment `tst`): exercises
    //    `nzcv_intact`'s `inl_miss` whitelist so BOTH `Inl::Ret`'s round-trip AND the outer
    //    `ret`'s `msr nzcv, x7` are elided (0 `msr nzcv, x7` on the hot path before `ret`).
    let inl_intact_body = concat!(
        "vmovdqu (%rsi), %ymm0; ",
        "call 1f; ",
        "vmovdqu %ymm0, (%rdi); ",
        "ret; ",
        "1: vmovdqu (%rdx), %ymm1; vpaddw %ymm1, %ymm0, %ymm0; ret"
    );
    let inl_intact_code = assemble(inl_intact_body, false);

    // 6. `mmx_warm` (`warm_back`) self-loop via `Op::Jcc` (tested with `loop_steady = false` so
    //    `warm_head` is placed even on engine configs) AND via `Op::Jmp` (always skips
    //    `loop_steady` because `steady_candidate` requires `Op::Jcc`).
    let mmx_jcc_body = concat!(
        "0: movq (%rsi), %mm0; ",
        "paddw %mm1, %mm0; ",
        "movq %mm0, (%rdi); ",
        "add $8, %rsi; ",
        "add $8, %rdi; ",
        "sub $1, %ecx; ",
        "jg 0b; ",
        "emms; ",
        "ret"
    );
    let mmx_jcc_code = assemble(mmx_jcc_body, false);

    let mmx_jmp_body = concat!(
        "0: movq (%rsi), %mm0; ",
        "paddw %mm1, %mm0; ",
        "movq %mm0, (%rdi); ",
        "add $8, %rsi; ",
        "add $8, %rdi; ",
        "sub $1, %ecx; ",
        "jmp 0b"
    );
    let mmx_jmp_code = assemble(mmx_jmp_body, false);

    let yc_jmp_body = concat!(
        "0: vmovdqu (%rsi), %ymm0; ",
        "vpaddw %ymm1, %ymm0, %ymm0; ",
        "vmovdqu %ymm0, (%rdi); ",
        "add $32, %rsi; ",
        "add $32, %rdi; ",
        "sub $1, %ecx; ",
        "jmp 0b"
    );
    let yc_jmp_code = assemble(yc_jmp_body, false);

    // 7. Negative `head_allows_lazy_back` cases (MUST keep `loop_mrs >= 1`):
    //    - `inc`/`dec` as the only writer (partial writer, preserves CF);
    //    - `shl %cl, %eax` before the writer (variable shift, count=0 preserves flags);
    //    - elided-only writer (`sub $1, %ecx; jg 0b` with `fault_flags = false`? No: with
    //      `fault_flags = true`, an elided `cmp` feeding `setg` before a `dec` loop counter).
    let neg_dec_body = concat!(
        "0: vmovdqu (%rsi), %ymm0; ",
        "vpaddw %ymm1, %ymm0, %ymm0; ",
        "vmovdqu %ymm0, (%rdi); ",
        "dec %ecx; ",
        "jg 0b; ",
        "ret"
    );
    let neg_dec_code = assemble(neg_dec_body, false);

    let neg_shl_cl_body = concat!(
        "0: vmovdqu (%rsi), %ymm0; ",
        "vpaddw %ymm1, %ymm0, %ymm0; ",
        "vmovdqu %ymm0, (%rdi); ",
        "shl %cl, %eax; ",
        "sub $1, %edx; ",
        "jg 0b; ",
        "ret"
    );
    let neg_shl_cl_code = assemble(neg_shl_cl_body, false);

    // `cmp %eax, %ebx` has `elide[k] == true` (feeds `setg %r8b` with `live_after[setg] == 0`
    // because `dec %ecx` doesn't read it — wait: `setg` reads SF/ZF/OF, so `cmp` IS elided by
    // `elide[k]` and then `setg` fails `flag_rw != (0, 0)`!).
    let neg_elided_body = concat!(
        "0: vmovdqu (%rsi), %ymm0; ",
        "vpaddw %ymm1, %ymm0, %ymm0; ",
        "vmovdqu %ymm0, (%rdi); ",
        "cmp %eax, %ebx; ",
        "setg %r8b; ",
        "sub $1, %ecx; ",
        "jg 0b; ",
        "ret"
    );
    let neg_elided_code = assemble(neg_elided_body, false);

    for (cname, cfg) in configs() {
        let mut off = cfg;
        off.carrier_edge_trim = false;

        // 1. Inl::Ret: check no back-to-back `msr nzcv, x7; mrs x7, nzcv` when enabled, and that
        //    the kill switch (`carrier_edge_trim = false`) still emits it.
        let ws = words_of(&inl_code, cfg);
        let back_to_back = ws
            .windows(2)
            .filter(|w| w[0] == MSR_NZCV_X7 && w[1] == MRS_NZCV_X7)
            .count();
        if back_to_back != 0 {
            bad.push(format!(
                "{cname} Inl::Ret: found {back_to_back} hot msr;mrs round-trips in {} words",
                ws.len()
            ));
        }
        let ws_off = words_of(&inl_code, off);
        let off_b2b = ws_off
            .windows(2)
            .filter(|w| w[0] == MSR_NZCV_X7 && w[1] == MRS_NZCV_X7)
            .count();
        if off_b2b == 0 {
            bad.push(format!(
                "{cname} Inl::Ret kill-switch=0: expected >=1 hot msr;mrs round-trip, got 0"
            ));
        }

        // 2. ycache_loop: locate backward B.cond (`0x54..` with negative imm19) and verify zero
        //    `mrs x7, nzcv` between word 4 (past entry's save at word 2) and that branch.
        let ws = words_of(&yc_code, cfg);
        let back_idx = ws
            .iter()
            .position(|&w| (w & 0xff00_0010) == 0x5400_0000 && (w & (1 << 23)) != 0)
            .unwrap_or_else(|| panic!("{cname} ycache_loop: no backward B.cond in {ws:08x?}"));
        let loop_mrs = ws[4..=back_idx]
            .iter()
            .filter(|&&w| w == MRS_NZCV_X7)
            .count();
        if loop_mrs != 0 {
            bad.push(format!(
                "{cname} ycache_loop: expected 0 mrs x7, nzcv before back-edge B.cond (idx {back_idx}), got {loop_mrs}"
            ));
        }
        let ws_off = words_of(&yc_code, off);
        let off_back_idx = ws_off
            .iter()
            .position(|&w| (w & 0xff00_0010) == 0x5400_0000 && (w & (1 << 23)) != 0)
            .unwrap_or_else(|| panic!("{cname} ycache_loop off: no backward B.cond"));
        let off_loop_mrs = ws_off[4..=off_back_idx]
            .iter()
            .filter(|&&w| w == MRS_NZCV_X7)
            .count();
        if off_loop_mrs == 0 {
            bad.push(format!(
                "{cname} ycache_loop kill-switch=0: expected >=1 mrs x7, nzcv before back-edge, got 0"
            ));
        }

        // 3. CallInd intact NZCV: verify zero `msr nzcv, x7` before the call's BL/BLR.
        let ws = words_of(&callind_code, cfg);
        let call_idx = ws
            .iter()
            .position(|&w| (w & 0xfc00_0000) == 0x9400_0000 || (w & 0xffff_fc1f) == 0xd63f_0000)
            .unwrap_or_else(|| panic!("{cname} callind: no BL/BLR in {ws:08x?}"));
        let pre_call_msr = ws[..call_idx].iter().filter(|&&w| w == MSR_NZCV_X7).count();
        if pre_call_msr != 0 {
            bad.push(format!(
                "{cname} CallInd intact NZCV: expected 0 msr nzcv, x7 before BL/BLR (idx {call_idx}), got {pre_call_msr}"
            ));
        }
        let ws_off = words_of(&callind_code, off);
        let off_call_idx = ws_off
            .iter()
            .position(|&w| (w & 0xfc00_0000) == 0x9400_0000 || (w & 0xffff_fc1f) == 0xd63f_0000)
            .unwrap_or_else(|| panic!("{cname} callind off: no BL/BLR"));
        let off_pre_call_msr = ws_off[..off_call_idx]
            .iter()
            .filter(|&&w| w == MSR_NZCV_X7)
            .count();
        if off_pre_call_msr == 0 {
            bad.push(format!(
                "{cname} CallInd kill-switch=0: expected >=1 msr nzcv, x7 before BL/BLR, got 0"
            ));
        }

        // 4. CallInd after NZCV-clobbering vmovdqa alignment `tst`: MUST keep `msr nzcv, x7`.
        let ws = words_of(&callind_clobber_code, cfg);
        let call_idx = ws
            .iter()
            .position(|&w| (w & 0xfc00_0000) == 0x9400_0000 || (w & 0xffff_fc1f) == 0xd63f_0000)
            .unwrap_or_else(|| panic!("{cname} callind_clobber: no BL/BLR in {ws:08x?}"));
        let clobber_msr = ws[..call_idx].iter().filter(|&&w| w == MSR_NZCV_X7).count();
        if clobber_msr == 0 {
            bad.push(format!(
                "{cname} CallInd after vmovdqa tst: msr nzcv, x7 was wrongly elided before BL/BLR!"
            ));
        }

        // 5. Intact-NZCV `Inl::Ret`: hot path up to the outer `ret` (`ret x10`/`br` or ring
        //    check) must have 0 `msr nzcv, x7` when enabled (nzcv_intact whitelists the one-way
        //    `inl_miss` cbnz), and >= 2 when disabled (`Inl::Ret` + outer `ret`).
        let ws = words_of(&inl_intact_code, cfg);
        // Find the first `ret` (`0xd65f0...`) in the hot body (outer RET's predicted return).
        let ret_idx = ws
            .iter()
            .position(|&w| (w & 0xffff_fc1f) == 0xd65f_0000)
            .unwrap_or(ws.len());
        let intact_hot_msr = ws[..ret_idx].iter().filter(|&&w| w == MSR_NZCV_X7).count();
        if intact_hot_msr != 0 {
            bad.push(format!(
                "{cname} Inl::Ret intact NZCV: expected 0 msr nzcv, x7 before outer ret (idx {ret_idx}), got {intact_hot_msr}"
            ));
        }
        let ws_off = words_of(&inl_intact_code, off);
        let off_ret_idx = ws_off
            .iter()
            .position(|&w| (w & 0xffff_fc1f) == 0xd65f_0000)
            .unwrap_or(ws_off.len());
        let off_intact_msr = ws_off[..off_ret_idx]
            .iter()
            .filter(|&&w| w == MSR_NZCV_X7)
            .count();
        if off_intact_msr < 2 {
            bad.push(format!(
                "{cname} Inl::Ret intact kill-switch=0: expected >=2 msr nzcv, x7 before outer ret, got {off_intact_msr}"
            ));
        }

        // 6. `mmx_warm` (`Op::Jcc` with `loop_steady = false`, and `Op::Jmp` directly) +
        //    `ycache_loop` `Op::Jmp` self-loop: 0 `mrs x7, nzcv` on the back edge when enabled,
        //    >= 1 when disabled.
        let mut mmx_cfg = cfg;
        mmx_cfg.loop_steady = false;
        let mut mmx_off = off;
        mmx_off.loop_steady = false;
        let ws = words_of(&mmx_jcc_code, mmx_cfg);
        let back_idx = ws
            .iter()
            .position(|&w| (w & 0xff00_0010) == 0x5400_0000 && (w & (1 << 23)) != 0)
            .unwrap_or_else(|| panic!("{cname} mmx_warm jcc: no backward B.cond in {ws:08x?}"));
        let loop_mrs = ws[4..=back_idx]
            .iter()
            .filter(|&&w| w == MRS_NZCV_X7)
            .count();
        if loop_mrs != 0 {
            bad.push(format!(
                "{cname} mmx_warm jcc: expected 0 mrs x7, nzcv before back-edge B.cond (idx {back_idx}), got {loop_mrs}"
            ));
        }
        let ws_off = words_of(&mmx_jcc_code, mmx_off);
        let off_back_idx = ws_off
            .iter()
            .position(|&w| (w & 0xff00_0010) == 0x5400_0000 && (w & (1 << 23)) != 0)
            .unwrap_or_else(|| panic!("{cname} mmx_warm jcc off: no backward B.cond"));
        let off_loop_mrs = ws_off[4..=off_back_idx]
            .iter()
            .filter(|&&w| w == MRS_NZCV_X7)
            .count();
        if off_loop_mrs == 0 {
            bad.push(format!(
                "{cname} mmx_warm jcc kill-switch=0: expected >=1 mrs x7, nzcv before back-edge, got 0"
            ));
        }

        for (lbl, code_jmp) in [
            ("mmx_warm jmp", &mmx_jmp_code),
            ("ycache jmp", &yc_jmp_code),
        ] {
            let ws = words_of(code_jmp, cfg);
            // Backward unconditional B (`0x14..` with negative imm26: bit 25 set).
            let back_idx = ws
                .iter()
                .position(|&w| (w & 0xfc00_0000) == 0x1400_0000 && (w & (1 << 25)) != 0)
                .unwrap_or_else(|| panic!("{cname} {lbl}: no backward B in {ws:08x?}"));
            let loop_mrs = ws[4..=back_idx]
                .iter()
                .filter(|&&w| w == MRS_NZCV_X7)
                .count();
            if loop_mrs != 0 {
                bad.push(format!(
                    "{cname} {lbl}: expected 0 mrs x7, nzcv before backward B (idx {back_idx}), got {loop_mrs}"
                ));
            }
            let ws_off = words_of(code_jmp, off);
            let off_back_idx = ws_off
                .iter()
                .position(|&w| (w & 0xfc00_0000) == 0x1400_0000 && (w & (1 << 25)) != 0)
                .unwrap_or_else(|| panic!("{cname} {lbl} off: no backward B"));
            let off_loop_mrs = ws_off[4..=off_back_idx]
                .iter()
                .filter(|&&w| w == MRS_NZCV_X7)
                .count();
            if off_loop_mrs == 0 {
                bad.push(format!(
                    "{cname} {lbl} kill-switch=0: expected >=1 mrs x7, nzcv before backward B, got 0"
                ));
            }
        }

        // 7. Negative `head_allows_lazy_back` cases: MUST keep `loop_mrs >= 1`.
        for (lbl, neg_code) in [
            ("neg_dec_only", &neg_dec_code),
            ("neg_shl_cl_prefix", &neg_shl_cl_code),
            ("neg_elided_cmp_setg", &neg_elided_code),
        ] {
            let ws = words_of(neg_code, cfg);
            let back_idx = ws
                .iter()
                .position(|&w| (w & 0xff00_0010) == 0x5400_0000 && (w & (1 << 23)) != 0)
                .unwrap_or_else(|| panic!("{cname} {lbl}: no backward B.cond in {ws:08x?}"));
            let loop_mrs = ws[4..=back_idx]
                .iter()
                .filter(|&&w| w == MRS_NZCV_X7)
                .count();
            if loop_mrs == 0 {
                bad.push(format!(
                    "{cname} {lbl}: head_allows_lazy_back must reject this loop (expected loop_mrs >= 1, got 0)"
                ));
            }
        }
    }

    assert!(
        bad.is_empty(),
        "carrier_edge_trim word-count checks failed:\n{}",
        bad.join("\n")
    );
}

fn run_diffs(bits32: bool, cfgs: &[(String, Config)]) {
    let consumer = if bits32 { CONSUMER_32 } else { CONSUMER_64 };
    let sp = if bits32 { "%esp" } else { "%rsp" };
    let mut bad = Vec::new();

    let mut cases: Vec<Case> = Vec::new();

    // 1. Inlined call+ret with live flags from caller (entry flags survive leaf)
    for (lbl, prod) in [
        ("inl_caller_add", "add %ebx, %eax"),
        ("inl_caller_sub", "sub %ebx, %eax"),
        ("inl_caller_dec", "stc; dec %eax"),
        ("inl_caller_popf", "push $0x8d5; popf"),
    ] {
        let leaf = if bits32 {
            "mov (%edx), %ecx; ret"
        } else {
            "vmovdqu (%rdx), %ymm1; vpaddw %ymm1, %ymm0, %ymm0; ret"
        };
        let body = format!("{prod}; call 1f; {consumer}; jmp 2f; 1: {leaf}; 2:");
        cases.push((
            lbl,
            body,
            Box::new(|c| {
                c.gpr[0] = 0x7fff_ff0f;
                c.gpr[3] = 0x11;
            }),
        ));
    }

    // 2. Inlined call+ret with flag producer INSIDE the inlined leaf
    for (lbl, leaf_prod) in [
        ("inl_leaf_add", "add %ebx, %eax"),
        ("inl_leaf_sub", "sub %ebx, %eax"),
        ("inl_leaf_dec", "stc; dec %eax"),
        ("inl_leaf_shl_cl", "shl %cl, %eax"),
    ] {
        let body = format!("call 1f; {consumer}; jmp 2f; 1: {leaf_prod}; ret; 2:");
        cases.push((
            lbl,
            body,
            Box::new(|c| {
                c.gpr[0] = 0x8000_000f;
                c.gpr[1] = 3;
                c.gpr[3] = 0x7fff_fff1;
            }),
        ));
    }

    // 3. Tampered return address in inlined leaf -> exercises cold `inl_miss` carrier_out
    //    (both x64 and i386, including 8-bit `sar %cl, %al` which requires `HostSlot::Materialize`
    //    and `count_ind = true`).
    for (lbl, prod) in [
        (
            "inl_miss_nzcv",
            if bits32 {
                "pushfl; popfl"
            } else {
                "pushfq; popfq"
            },
        ),
        ("inl_miss_add", "add %ebx, %eax"),
        ("inl_miss_sar_cl", "sar %cl, %eax"),
        ("inl_miss_sar8_materialize", "sar %cl, %al"),
    ] {
        let body = if bits32 {
            format!(
                "call 1f; mov $0xdead, %eax; jmp 2f; \
                 1: call 4f; 4: pop %edx; add $(3f - 4b), %edx; mov %edx, ({sp}); {prod}; ret; \
                 3: {consumer}; \
                 2:"
            )
        } else {
            format!(
                "call 1f; mov $0xdead, %eax; jmp 2f; \
                 1: lea 3f(%rip), %r10; mov %r10, ({sp}); {prod}; ret; \
                 3: {consumer}; \
                 2:"
            )
        };
        cases.push((
            lbl,
            body,
            Box::new(|c| {
                c.gpr[0] = 0x8000_008f;
                c.gpr[1] = 3;
                c.gpr[3] = 0x7fff_fff1;
            }),
        ));
    }

    // 3b. Pure intact-NZCV `Inl::Ret` -> outer `ret` (exercises `nzcv_intact`'s `inl_miss`
    //     whitelist on both x64 and i386).
    let inl_intact_exec = if bits32 {
        format!(
            "add %ebx, %eax; call 3f; {consumer}; jmp 2f; \
             3: mov (%esi), %ecx; call 1f; mov %ecx, (%edi); ret; \
             1: mov (%edx), %ecx; ret; \
             2:"
        )
    } else {
        format!(
            "add %ebx, %eax; call 3f; {consumer}; jmp 2f; \
             3: vmovdqu (%rsi), %ymm0; call 1f; vmovdqu %ymm0, (%rdi); ret; \
             1: vmovdqu (%rdx), %ymm1; vpaddw %ymm1, %ymm0, %ymm0; ret; \
             2:"
        )
    };
    cases.push((
        "inl_intact_nzcv_ret",
        inl_intact_exec,
        Box::new(|c| {
            c.gpr[0] = 0x7fff_ff0f;
            c.gpr[3] = 0x11;
        }),
    ));

    // 4. Counted `mmx_warm` self-loops (`Op::Jcc` and `Op::Jmp`), including dead zero idiom
    //    (`xor %eax, %eax`) and non-NZCV producers (`add`, `sar`, `sub`) on BOTH x64 and i386.
    let (si, di, dx) = if bits32 {
        ("%esi", "%edi", "%edx")
    } else {
        ("%rsi", "%rdi", "%rdx")
    };
    for (lbl, body, cnt) in [
        (
            "mmx_warm_jcc_sub",
            format!(
                "0: movq ({si}), %mm0; paddw %mm1, %mm0; movq %mm0, ({di}); \
                 add $8, {si}; add $8, {di}; sub $1, %ecx; jg 0b; emms; {consumer}"
            ),
            4u64,
        ),
        (
            "mmx_warm_jmp_sub",
            format!(
                "0: movq ({si}), %mm0; paddw %mm1, %mm0; movq %mm0, ({di}); \
                 add $8, {si}; add $8, {di}; sub $1, %ecx; jle 1f; jmp 0b; 1: emms; {consumer}"
            ),
            4u64,
        ),
        (
            "mmx_warm_dead_zero_idiom_add",
            format!(
                "0: movq ({si}), %mm0; paddw %mm1, %mm0; movq %mm0, ({di}); \
                 xor %eax, %eax; add $8, {si}; add $8, {di}; add $-1, %ecx; jg 0b; emms; {consumer}"
            ),
            4u64,
        ),
        (
            "mmx_warm_dead_zero_idiom_sar",
            format!(
                "0: movq ({si}), %mm0; paddw %mm1, %mm0; movq %mm0, ({di}); \
                 xor %eax, %eax; add $8, {si}; add $8, {di}; sar $1, %ecx; jnz 0b; emms; {consumer}"
            ),
            0x28u64,
        ),
    ] {
        cases.push((lbl, body, Box::new(move |c| c.gpr[1] = cnt)));
    }

    // 4b. Finding 5: `Jit::zone_express` (two x87-zone blocks linked past `carrier_save()`)
    //     and `Popf` followed by `CallInd` (clears `nzcv_live_from` after `nzcv_record`) on
    //     both x64 and i386.
    let zone_express_body = format!(
        "0: add $0x11, %eax; fldz; fadd %st(0), %st(0); jmp 1f; \
         1: fld1; faddp; fstpl ({di}); sub $1, %ecx; jg 0b; {consumer}"
    );
    cases.push((
        "x87_zone_express_flags",
        zone_express_body,
        Box::new(|c| {
            c.gpr[0] = 0x7fff_ff0f;
            c.gpr[1] = 4;
        }),
    ));

    let popf_callind_body = if bits32 {
        format!(
            "push $0x8d5; popfl; call 4f; 4: pop %eax; add $(1f - 4b), %eax; \
             call *%eax; jmp 2f; 1: {consumer}; ret; 2:"
        )
    } else {
        format!(
            "push $0x8d5; popfq; lea 1f(%rip), %r10; call *%r10; jmp 2f; \
             1: {consumer}; ret; 2:"
        )
    };
    cases.push(("popf_then_callind", popf_callind_body, Box::new(|_| {})));

    // 4c. i386 CallInd intact NZCV
    if bits32 {
        let callind_32 = format!(
            "add %ebx, %eax; jmp 3f; \
             3: call 4f; 4: pop %edx; add $(1f - 4b), %edx; mov %edi, %ecx; call *%edx; jmp 2f; \
             1: {consumer}; ret; \
             2:"
        );
        cases.push((
            "callind_intact_nzcv_i386",
            callind_32,
            Box::new(|c| {
                c.gpr[0] = 0x7fff_ff0f;
                c.gpr[3] = 0x11;
            }),
        ));
    }

    // 5. Counted ycache_loop whose exit reads all 6 flags (x64 AVX2)
    if !bits32 {
        for (lbl, cnt, step_op) in [
            ("yc_loop_sub1_exit", 5u64, "sub $1, %ecx"),
            ("yc_loop_sub2_odd", 5u64, "sub $2, %ecx"),
            ("yc_loop_add_neg1", 4u64, "add $-1, %ecx"),
            ("yc_loop_sar1_exit", 0x28u64, "sar $1, %ecx"),
        ] {
            let body = format!(
                "0: vmovdqu (%rsi), %ymm0; vpaddw %ymm1, %ymm0, %ymm0; vmovdqu %ymm0, (%rdi); \
                 add $32, %rsi; add $32, %rdi; {step_op}; jg 0b; {consumer}"
            );
            cases.push((lbl, body, Box::new(move |c| c.gpr[1] = cnt)));
        }

        // ycache_loop via `Op::Jmp` self-loop (`sub $1, %ecx; jle 1f; jmp 0b`).
        let yc_jmp_exec = format!(
            "0: vmovdqu (%rsi), %ymm0; vpaddw %ymm1, %ymm0, %ymm0; vmovdqu %ymm0, (%rdi); \
             add $32, %rsi; add $32, %rdi; sub $1, %ecx; jle 1f; jmp 0b; 1: {consumer}"
        );
        cases.push(("yc_loop_jmp_self", yc_jmp_exec, Box::new(|c| c.gpr[1] = 4)));

        // Finding 1: ycache_loop with x87 op in prefix and dead zero idiom / dead cmp before
        // real writers (`add`, `sar`, `sub`), 2+ iterations.
        for (lbl, prefix, step_op, cnt) in [
            (
                "yc_prefix_x87_add",
                "fldz; fstp %st(0); vaddps %xmm2, %xmm2, %xmm2",
                "add $-1, %ecx",
                4u64,
            ),
            (
                "yc_prefix_x87_zone_sub",
                "fldz; fstp %st(0)",
                "sub $1, %ecx",
                4u64,
            ),
            (
                "yc_prefix_dead_zero_idiom_sar",
                "xor %eax, %eax; cmp %edx, %edx",
                "sar $1, %ecx",
                0x28u64,
            ),
        ] {
            let body = format!(
                "0: vmovdqu (%rsi), %ymm0; vpaddw %ymm1, %ymm0, %ymm0; vmovdqu %ymm0, (%rdi); \
                 {prefix}; add $32, %rsi; add $32, %rdi; {step_op}; jg 0b; {consumer}"
            );
            cases.push((lbl, body, Box::new(move |c| c.gpr[1] = cnt)));
        }
        let _ = dx;

        // 5. Counted ycache_loop exiting directly to a RET (caller reads all 6 flags)
        let yc_ret_body = format!(
            "call 1f; {consumer}; jmp 2f; \
             1: vmovdqu (%rsi), %ymm0; vpaddw %ymm1, %ymm0, %ymm0; vmovdqu %ymm0, (%rdi); \
             add $32, %rsi; add $32, %rdi; sub $1, %ecx; jg 1b; ret; \
             2:"
        );
        cases.push(("yc_loop_to_ret", yc_ret_body, Box::new(|c| c.gpr[1] = 4)));

        // 6. ycache_loop whose body DOES read a flag (`adc`) before writing flags (conservative path!)
        let yc_reader_body = format!(
            "stc; \
             0: adc $0, %eax; vmovdqu (%rsi), %ymm0; vpaddw %ymm1, %ymm0, %ymm0; \
             vmovdqu %ymm0, (%rdi); add $32, %rsi; add $32, %rdi; sub $1, %ecx; jg 0b; {consumer}"
        );
        cases.push((
            "yc_loop_with_flag_reader",
            yc_reader_body,
            Box::new(|c| {
                c.gpr[0] = 0;
                c.gpr[1] = 4;
            }),
        ));

        // 7. Intact-NZCV CallInd (both clean prefix and NZCV-clobbering vmovdqa prefix)
        let callind_clean = format!(
            "add %ebx, %eax; jmp 3f; \
             3: lea 1f(%rip), %r10; mov %rdi, %r12; call *%r10; jmp 2f; \
             1: {consumer}; ret; \
             2:"
        );
        cases.push((
            "callind_intact_nzcv",
            callind_clean,
            Box::new(|c| {
                c.gpr[0] = 0x7fff_ff0f;
                c.gpr[3] = 0x11;
            }),
        ));

        let callind_clobber = format!(
            "add %ebx, %eax; jmp 3f; \
             3: vmovdqa (%rsi), %ymm0; lea 1f(%rip), %r10; call *%r10; jmp 2f; \
             1: {consumer}; ret; \
             2:"
        );
        cases.push((
            "callind_clobbered_nzcv_vmovdqa",
            callind_clobber,
            Box::new(|c| {
                c.gpr[0] = 0x7fff_ff0f;
                c.gpr[3] = 0x11;
            }),
        ));
    }

    for (lbl, body, setup_cpu) in cases {
        let code = assemble(&body, bits32);
        let mut cpu = base_cpu(bits32);
        setup_cpu(&mut cpu);
        let oracle = exec(&code, &cpu, Mode::Interp, Config::default());
        for (cname, cfg) in cfgs {
            let mut run_cfg = *cfg;
            if lbl == "inl_miss_sar8_materialize" {
                run_cfg.count_ind = true;
            }
            if lbl.starts_with("mmx_warm_jcc") || lbl.starts_with("mmx_warm_dead") {
                // Force `warm_head` even on engine configs where `loop_steady = true`.
                run_cfg.loop_steady = false;
            }
            let got = exec(&code, &cpu, Mode::Jit, run_cfg);
            let d = diff(&oracle, &got);
            if !d.is_empty() {
                bad.push(format!("{cname} b32={bits32} {lbl}:\n{d}"));
            }
        }
    }

    assert!(
        bad.is_empty(),
        "carrier_edge_trim differential (bits32={bits32}) failures:\n{}",
        bad.join("\n")
    );
}

#[test]
fn carrier_edge_trim_matches_interp_all_six_flags() {
    let Some(_g) = setup() else { return };
    run_diffs(false, &configs());
}

#[test]
fn carrier_edge_trim_matches_interp_all_six_flags_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    run_diffs(true, &configs32());
}

/// Fault exactness:
/// 1. Fault inside an inlined leaf (caller flags live);
/// 2. Fault right after an inlined RET (caller/leaf flags live);
/// 3. Fault inside a `ycache_loop` on iteration 1 (entry flags) AND on iteration 2 (after the
///    trimmed back edge — must report iteration 1's `sub` flags bit-for-bit).
fn run_faults(bits32: bool, cfgs: &[(String, Config)]) {
    let oracle_cfg = Config {
        interp_only: true,
        ..Config::default()
    };
    let mut bad = Vec::new();
    let (si, di, bp, dx, step) = if bits32 {
        ("%esi", "%edi", "%ebp", "%edx", 4usize)
    } else {
        ("%rsi", "%rdi", "%rbp", "%rdx", 8usize)
    };

    let mut cases: Vec<FaultCase> = vec![
        (
            "fault_inside_inlined_leaf",
            format!("add %ebx, %eax; call 1f; jmp 2f; 1: mov ({di}), %ecx; ret; 2:"),
            false,
            Box::new(|c| {
                c.gpr[0] = 0x7fff_ff0f;
                c.gpr[3] = 0x11;
                c.gpr[7] = 0x10; // RDI/EDI faults inside leaf
            }),
        ),
        (
            "fault_after_inlined_ret",
            format!(
                "add %ebx, %eax; call 1f; mov ({di}), %ecx; jmp 2f; 1: mov ({dx}), %ecx; ret; 2:"
            ),
            false,
            Box::new(|c| {
                c.gpr[0] = 0x7fff_ff0f;
                c.gpr[3] = 0x11;
                c.gpr[7] = 0x10; // RDI/EDI faults right after Inl::Ret
            }),
        ),
        (
            // Iteration 1 loads from valid [RBP/EBP+0], iteration 2 loads 0x10 from [RBP/EBP+step]
            // and faults after the trimmed `mmx_warm` back edge. Entry rflags = 0x202|0x8d5,
            // ecx = 0x10 -> 0x10 - 1 = 0x0f sets AF|PF (0x14), clearly distinct from entry flags!
            "fault_mmx_warm_iter2_after_back_edge",
            format!(
                "0: mov ({bp}), {si}; movq ({si}), %mm0; paddw %mm1, %mm0; \
                 movq %mm0, ({di}); add ${step}, {bp}; sub $1, %ecx; jg 0b; emms; ret"
            ),
            true,
            Box::new(|c| {
                c.set_rflags(0x202 | 0x8d5);
                c.gpr[1] = 0x10;
            }),
        ),
        (
            "mmx_warm_iter2_jmp_self_loop",
            format!(
                "0: mov ({bp}), {si}; movq ({si}), %mm0; paddw %mm1, %mm0; \
                 movq %mm0, ({di}); add ${step}, {bp}; sub $1, %ecx; jmp 0b"
            ),
            true,
            Box::new(|c| {
                c.set_rflags(0x202 | 0x8d5);
                c.gpr[1] = 0x10;
            }),
        ),
    ];

    if !bits32 {
        cases.push((
            "fault_ycache_loop_iter2_jmp_self_loop",
            "0: mov (%rbp), %rsi; vmovdqu (%rsi), %ymm0; vpaddw %ymm1, %ymm0, %ymm0; \
             vmovdqu %ymm0, (%rdi); add $8, %rbp; sub $1, %ecx; jmp 0b"
                .into(),
            true,
            Box::new(|c| {
                c.set_rflags(0x202 | 0x8d5);
                c.gpr[1] = 0x10;
            }),
        ));
        cases.push((
            "fault_ycache_loop_iter1",
            "add %ebx, %eax; jmp 0f; \
             0: vmovdqu (%rsi), %ymm0; vpaddw %ymm1, %ymm0, %ymm0; sub $1, %ecx; jg 0b; ret"
                .into(),
            false,
            Box::new(|c| {
                c.gpr[0] = 0x7fff_ff0f;
                c.gpr[3] = 0x11;
                c.gpr[1] = 3;
                c.gpr[6] = 0x10; // RSI faults on iteration 1
            }),
        ));
        cases.push((
            // Finding 2: non-vacuous EFLAGS on iter 2! Entry rflags = 0x202|0x8d5 (all 6 arith
            // flags set), ecx = 0x10 so iter 1's `sub $1, %ecx` produces 0x0f (AF|PF = 0x14).
            "fault_ycache_loop_iter2_after_back_edge",
            "0: mov (%rbp), %rsi; vmovdqu (%rsi), %ymm0; vpaddw %ymm1, %ymm0, %ymm0; \
             vmovdqu %ymm0, (%rdi); add $8, %rbp; sub $1, %ecx; jg 0b; ret"
                .into(),
            true,
            Box::new(|c| {
                c.set_rflags(0x202 | 0x8d5);
                c.gpr[1] = 0x10;
            }),
        ));
    }

    for (lbl, body, patch_table, setup_cpu) in cases {
        let code = assemble(&body, bits32);
        let mut cpu = base_cpu(bits32);
        setup_cpu(&mut cpu);
        let w = window_of(bits32);
        let run_one = |mode: Mode, mut cfg: Config| -> End {
            let init_data: Vec<u8> = (0..0x10000u32).map(|k| (k * 7 + 3) as u8).collect();
            // SAFETY: testkit::lock() serializes all access to the test window.
            unsafe {
                std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
                std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
                std::ptr::copy_nonoverlapping(
                    init_data.as_ptr(),
                    w.data as *mut u8,
                    init_data.len(),
                );
                if patch_table {
                    if bits32 {
                        let tbl = (w.data + 0x4000) as *mut u32;
                        tbl.write((w.data + 0x1000) as u32);
                        tbl.add(1).write(0x10);
                    } else {
                        let tbl = (w.data + 0x4000) as *mut u64;
                        tbl.write(w.data + 0x1000);
                        tbl.add(1).write(0x10);
                    }
                }
            }
            cfg.bits32 = bits32;
            let mut emu = Emulator::with_config(mode, cfg);
            emu.add_exit(w.code + code.len() as u64);
            let mut st = Box::new(cpu.clone());
            st.rip = w.code;
            // SAFETY: mapped test window.
            let exit = unsafe { emu.run(&mut st) };
            // SAFETY: the mapped test window's data region, at least init_data.len() bytes.
            let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, init_data.len()) }
                .to_vec();
            End {
                cpu: *st,
                data,
                exit,
            }
        };

        let oracle = run_one(Mode::Jit, oracle_cfg);
        assert!(
            matches!(oracle.exit, Exit::Fault(_)),
            "{lbl} (b32={bits32}): oracle did not fault: {:?}",
            oracle.exit
        );
        if patch_table {
            assert_ne!(
                oracle.cpu.rflags() & FLAGS,
                cpu.rflags() & FLAGS,
                "{lbl} (b32={bits32}): vacuous iter-2 fault test — oracle EFLAGS == entry EFLAGS"
            );
        }
        for (cname, cfg) in cfgs {
            let mut c = *cfg;
            c.fault_flags = true;
            if lbl.contains("mmx_warm") {
                c.loop_steady = false;
            }
            let got = run_one(Mode::Jit, c);
            if patch_table {
                assert_ne!(
                    got.cpu.rflags() & FLAGS,
                    cpu.rflags() & FLAGS,
                    "{cname} {lbl} (b32={bits32}): reported EFLAGS equal entry flags"
                );
            }
            let d = diff(&oracle, &got);
            if !d.is_empty() {
                bad.push(format!("{cname} b32={bits32} {lbl}:\n{d}"));
            }
        }
    }

    assert!(
        bad.is_empty(),
        "carrier_edge_trim fault exactness (bits32={bits32}) failures:\n{}",
        bad.join("\n")
    );
}

#[test]
fn carrier_edge_trim_faults_keep_exact_eflags() {
    let Some(_g) = setup() else { return };
    run_faults(false, &configs());
}

#[test]
fn carrier_edge_trim_faults_keep_exact_eflags_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    run_faults(true, &configs32());
}

static PARK_CPU: AtomicUsize = AtomicUsize::new(0);
static PARKED: AtomicBool = AtomicBool::new(false);
static RESUME: AtomicBool = AtomicBool::new(false);
static PARKED_AT: AtomicUsize = AtomicUsize::new(0);
static PARKED_FLAGS: AtomicUsize = AtomicUsize::new(0);

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

extern "C" fn park(cpu: *mut CpuState) -> u64 {
    // SAFETY: the run loop passes its own thread's live state.
    let c = unsafe { &mut *cpu };
    c.set_pending_byte(0, 0);
    if cpu as usize == PARK_CPU.load(SeqCst) && !PARKED.load(SeqCst) {
        PARKED_AT.store(c.rip as usize, SeqCst);
        PARKED_FLAGS.store(c.rflags() as usize, SeqCst);
        PARKED.store(true, SeqCst);
        let t0 = Instant::now();
        while !RESUME.load(SeqCst) && t0.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    0
}

/// Suspend/GetThreadContext at the `ycache_loop` back-edge safe point (`yc_head`):
/// with `carrier_edge_trim`, the back edge leaves the CMP's lazy record in `FOP/FRES/FS1/FS2`
/// instead of `NZCV_OP`; when a suspend arrives mid-loop, `yc_head`'s safe point must park at
/// the loop head with exact CMP flags (`ZF=1, PF=1` => `0x44`), then resume cleanly to exit.
#[test]
fn carrier_edge_trim_suspend_at_ycache_loop_safe_point() {
    let Some(_g) = setup() else { return };
    let body = "1: vpaddw %ymm1, %ymm0, %ymm0; movzbl (%r13), %edx; add $1, %rax; \
                mov %rax, (%r12); cmp $0, %edx; je 1b; nop";
    let code = assemble(body, false);
    let prev = SAFE_POINT.swap(park as *const () as usize, SeqCst);
    for (cname, c) in configs() {
        PARKED.store(false, SeqCst);
        RESUME.store(false, SeqCst);
        PARK_CPU.store(0, SeqCst);
        let w = testkit::window();
        // SAFETY: testkit::lock() serializes all access to the test window.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let (base, end) = (w.code, w.code + code.len() as u64);
        let stop = Box::into_raw(Box::new(0u8)) as u64;
        let laps = Box::into_raw(Box::new(0u64)) as u64;
        let j = SharedJit::new(c);
        j.lock().add_exit(end);
        let t = {
            let j = j.clone();
            std::thread::spawn(move || {
                let mut th = JitThread::new(j);
                let mut cpu = Box::new(base_cpu(false));
                cpu.rip = base;
                cpu.gpr[0] = 0;
                cpu.gpr[13] = stop;
                cpu.gpr[12] = laps;
                PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
                // SAFETY: code and boxed flags live until join.
                let e = unsafe { th.run(&mut cpu) };
                fault::forget_cpu(&mut *cpu);
                (e, cpu)
            })
        };
        wait_for("thread start", || PARK_CPU.load(SeqCst) != 0);
        // SAFETY: guest writes `laps` on every iteration.
        wait_for("ycache_loop iterations", || unsafe {
            std::ptr::read_volatile(laps as *const u64) >= 4
        });
        let cpu_ptr = PARK_CPU.load(SeqCst) as *mut CpuState;
        // SAFETY: sets pending byte 0 just as a suspend signal handler does.
        unsafe { std::ptr::write_volatile(&raw mut (*cpu_ptr).pending as *mut u8, 1) };
        wait_for("park at yc_head safe point", || PARKED.load(SeqCst));
        assert_eq!(
            PARKED_AT.load(SeqCst) as u64,
            base,
            "[{cname}] parked away from loop head"
        );
        assert_eq!(
            PARKED_FLAGS.load(SeqCst) as u64 & 0x8d5,
            0x44,
            "[{cname}] expected exact CMP flags (ZF|PF = 0x44) at yc_head safe point"
        );
        // SAFETY: tell the guest loop to exit on resume.
        unsafe { std::ptr::write_volatile(stop as *mut u8, 1) };
        RESUME.store(true, SeqCst);
        let (e, _cpu) = t.join().expect("thread join");
        // SAFETY: reclaim boxes after join.
        unsafe {
            drop(Box::from_raw(stop as *mut u8));
            drop(Box::from_raw(laps as *mut u64));
        }
        assert!(
            matches!(e, Exit::Boundary(_)),
            "[{cname}] unexpected exit after resume: {e:?}"
        );
    }
    SAFE_POINT.store(prev, SeqCst);
}

/// Suspend/GetThreadContext at the `mmx_warm` back-edge safe point (`warm_head`):
/// with `carrier_edge_trim`, the back edge leaves the CMP's lazy record in `FOP/FRES/FS1/FS2`
/// instead of `NZCV_OP`; when a suspend arrives mid-loop, `warm_head`'s safe point must park at
/// the loop head with exact CMP flags (`ZF=1, PF=1` => `0x44`), then resume cleanly to exit.
fn run_suspend_mmx_warm(bits32: bool, cfgs: &[(String, Config)]) {
    let body = if bits32 {
        "1: paddw %mm1, %mm0; movzbl (%esi), %edx; add $1, %eax; \
         mov %eax, (%edi); cmp $0, %edx; je 1b; emms; nop"
    } else {
        "1: paddw %mm1, %mm0; movzbl (%r13), %edx; add $1, %rax; \
         mov %rax, (%r12); cmp $0, %edx; je 1b; emms; nop"
    };
    let code = assemble(body, bits32);
    let prev = SAFE_POINT.swap(park as *const () as usize, SeqCst);
    for (cname, cfg) in cfgs {
        let mut c = *cfg;
        c.bits32 = bits32;
        c.loop_steady = false; // ensure `warm_head` is placed
        PARKED.store(false, SeqCst);
        RESUME.store(false, SeqCst);
        PARK_CPU.store(0, SeqCst);
        let w = window_of(bits32);
        // SAFETY: testkit::lock() serializes all access to the test window.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let (base, end) = (w.code, w.code + code.len() as u64);
        let stop_addr = w.data + 0x5000;
        let laps_addr = w.data + 0x5008;
        // SAFETY: the mapped test window's data region.
        unsafe {
            std::ptr::write_volatile(stop_addr as *mut u8, 0);
            std::ptr::write_volatile(laps_addr as *mut u64, 0);
        }
        let j = SharedJit::new(c);
        j.lock().add_exit(end);
        let t = {
            let j = j.clone();
            std::thread::spawn(move || {
                let mut th = JitThread::new(j);
                let mut cpu = Box::new(base_cpu(bits32));
                cpu.rip = base;
                cpu.gpr[0] = 0;
                if bits32 {
                    cpu.gpr[6] = stop_addr;
                    cpu.gpr[7] = laps_addr;
                } else {
                    cpu.gpr[13] = stop_addr;
                    cpu.gpr[12] = laps_addr;
                }
                PARK_CPU.store(&raw mut *cpu as usize, SeqCst);
                // SAFETY: code and data window live until join.
                let e = unsafe { th.run(&mut cpu) };
                fault::forget_cpu(&mut *cpu);
                (e, cpu)
            })
        };
        wait_for("thread start", || PARK_CPU.load(SeqCst) != 0);
        // SAFETY: the mapped test window's data region, written by the guest thread.
        wait_for("mmx_warm iterations", || unsafe {
            if bits32 {
                std::ptr::read_volatile(laps_addr as *const u32) >= 4
            } else {
                std::ptr::read_volatile(laps_addr as *const u64) >= 4
            }
        });
        let cpu_ptr = PARK_CPU.load(SeqCst) as *mut CpuState;
        // SAFETY: sets pending byte 0 just as a suspend signal handler does.
        unsafe { std::ptr::write_volatile(&raw mut (*cpu_ptr).pending as *mut u8, 1) };
        wait_for("park at warm_head safe point", || PARKED.load(SeqCst));
        assert_eq!(
            PARKED_AT.load(SeqCst) as u64,
            base,
            "[{cname} b32={bits32}] parked away from warm_head loop head"
        );
        assert_eq!(
            PARKED_FLAGS.load(SeqCst) as u64 & 0x8d5,
            0x44,
            "[{cname} b32={bits32}] expected exact CMP flags (ZF|PF = 0x44) at warm_head safe point"
        );
        // SAFETY: the mapped test window's data region.
        unsafe { std::ptr::write_volatile(stop_addr as *mut u8, 1) };
        RESUME.store(true, SeqCst);
        let (e, _cpu) = t.join().expect("thread join");
        assert!(
            matches!(e, Exit::Boundary(_)),
            "[{cname} b32={bits32}] unexpected exit after resume: {e:?}"
        );
    }
    SAFE_POINT.store(prev, SeqCst);
}

#[test]
fn carrier_edge_trim_suspend_at_mmx_warm_safe_point() {
    let Some(_g) = setup() else { return };
    run_suspend_mmx_warm(false, &configs());
}

#[test]
fn carrier_edge_trim_suspend_at_mmx_warm_safe_point_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    run_suspend_mmx_warm(true, &configs32());
}

/// Row 989 L1 positive test: exercises `carrier_edge_trim` trims next to an x87 zone
/// (`zone_in` / `zone_self` / `x87_f64` / `x87_screen_run`), an `mmxr` body (`mmxr` + `mmxv` +
/// `mmx_warm`), and a loop head (`loop_head` / `yc_head` / `warm_head` / `steady_head`), proving
/// exact interpreter agreement, real `msr nzcv, x7` trimming, and zero panics from `Tr::finish()`'s
/// post-fix structural window assert.
fn run_adjacent_zones_mmxr_loops(bits32: bool, cfgs: &[(String, Config)]) {
    let consumer = if bits32 { CONSUMER_32 } else { CONSUMER_64 };
    let cases: Vec<(&str, String)> = if bits32 {
        vec![
            (
                "x87_zone_plus_trimmed_exit",
                format!(
                    "mov $4, %ecx; \
                     1: fld1; fadd %st(0), %st(0); fadd %st(0), %st(0); fstpl (%edx); \
                     sub $1, %ecx; jnz 1b; \
                     call 2f; jmp 3f; \
                     2: mov (%edx), %eax; ret; \
                     3: {consumer}"
                ),
            ),
            (
                "x87_zone_entry_plus_flag_live_exit",
                format!(
                    "cmp $0, %eax; jmp 1f; \
                     1: fld1; fld1; faddp; fstpl (%edx); jmp 2f; \
                     2: mov (%edx), %eax; jmp 3f; \
                     3: {consumer}"
                ),
            ),
            (
                "mmxr_body_plus_trimmed_exit",
                format!(
                    "mov $4, %ecx; \
                     1: movq (%esi), %mm0; paddd (%edi), %mm0; movq %mm0, (%edx); \
                     sub $1, %ecx; jnz 1b; \
                     emms; call 2f; jmp 3f; \
                     2: mov (%edx), %eax; ret; \
                     3: {consumer}"
                ),
            ),
            (
                "mmx_warm_and_steady_loop_head_plus_trimmed_exit",
                format!(
                    "mov $5, %ecx; \
                     1: paddw %mm1, %mm0; add $1, %eax; sub $1, %ecx; jnz 1b; \
                     emms; mov %eax, %ebx; jmp 2f; \
                     2: {consumer}"
                ),
            ),
        ]
    } else {
        vec![
            (
                "x87_zone_plus_trimmed_exit",
                format!(
                    "mov $4, %ecx; \
                     1: fld1; fadd %st(0), %st(0); fadd %st(0), %st(0); fstpl (%rdx); \
                     sub $1, %ecx; jnz 1b; \
                     call 2f; jmp 3f; \
                     2: mov (%rdx), %eax; ret; \
                     3: {consumer}"
                ),
            ),
            (
                "x87_zone_entry_plus_flag_live_exit",
                format!(
                    "cmp $0, %eax; jmp 1f; \
                     1: fld1; fld1; faddp; fstpl (%rdx); jmp 2f; \
                     2: mov (%rdx), %eax; jmp 3f; \
                     3: {consumer}"
                ),
            ),
            (
                "mmxr_body_plus_trimmed_exit",
                format!(
                    "mov $4, %ecx; \
                     1: movq (%rsi), %mm0; paddd (%rdi), %mm0; movq %mm0, (%rdx); \
                     sub $1, %ecx; jnz 1b; \
                     emms; call 2f; jmp 3f; \
                     2: mov (%rdx), %eax; ret; \
                     3: {consumer}"
                ),
            ),
            (
                "ycache_and_steady_loop_head_plus_trimmed_exit",
                format!(
                    "mov $5, %ecx; \
                     1: vmovdqu (%rsi), %ymm0; vpaddw %ymm1, %ymm0, %ymm0; \
                     vmovdqu %ymm0, (%rdi); sub $1, %ecx; jnz 1b; \
                     mov (%rdi), %eax; jmp 2f; \
                     2: {consumer}"
                ),
            ),
        ]
    };

    // Also confirm that the trimmed tail block (`mov (%rdx), %eax; ret`) actually exercises an
    // intact-NZCV trim (`0` `msr nzcv, x7` with `carrier_edge_trim=true` vs `>= 1` with `false`).
    let trim_tail = if bits32 {
        assemble("mov (%edx), %eax; ret", true)
    } else {
        assemble("mov (%rdx), %eax; ret", false)
    };

    let mut bad = Vec::new();
    for (cname, cfg) in cfgs {
        for steady in [false, true] {
            let mut c = *cfg;
            c.bits32 = bits32;
            c.x87_zone_links = true;
            c.x87_f64 = true;
            c.x87_screen_run = true;
            c.mmxv = true;
            c.mmxr = true;
            c.mmx_warm = true;
            c.loop_steady = steady;
            c.carrier_edge_trim = true;

            for (name, body) in &cases {
                let code = assemble(body, bits32);
                let mut st = base_cpu(bits32);
                st.gpr[0] = 0x1234;
                st.set_rflags(0x202 | 0x8d5);
                let oracle = exec(&code, &st, Mode::Interp, c);
                let got = exec(&code, &st, Mode::Jit, c);
                let d = diff(&oracle, &got);
                if !d.is_empty() {
                    bad.push(format!(
                        "[{cname} b32={bits32} steady={steady}] {name}:\n{d}"
                    ));
                }
            }
        }

        let mut on = *cfg;
        on.bits32 = bits32;
        on.carrier_edge_trim = true;
        on.x64_flags_calls = true;
        let mut off = on;
        off.carrier_edge_trim = false;
        let ws_on = {
            let w = window_of(bits32);
            // SAFETY: testkit::lock() serializes all access to the test window.
            unsafe {
                std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
                std::ptr::copy_nonoverlapping(
                    trim_tail.as_ptr(),
                    w.code as *mut u8,
                    trim_tail.len(),
                );
            }
            jit::block_words(on, w.code).expect("block_words on")
        };
        let ws_off = {
            let w = window_of(bits32);
            // SAFETY: testkit::lock() serializes all access to the test window.
            unsafe {
                std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
                std::ptr::copy_nonoverlapping(
                    trim_tail.as_ptr(),
                    w.code as *mut u8,
                    trim_tail.len(),
                );
            }
            jit::block_words(off, w.code).expect("block_words off")
        };
        let msr_on = ws_on.iter().filter(|&&w| w == MSR_NZCV_X7).count();
        let msr_off = ws_off.iter().filter(|&&w| w == MSR_NZCV_X7).count();
        if msr_on != 0 || msr_off == 0 {
            bad.push(format!(
                "[{cname} b32={bits32}] trim_tail: expected msr_on=0 & msr_off>0, got on={msr_on} off={msr_off}"
            ));
        }
    }
    assert!(bad.is_empty(), "failures:\n{}", bad.join("\n"));
}

#[test]
fn carrier_edge_trim_next_to_x87_zone_mmxr_and_loop_head() {
    let Some(_g) = setup() else { return };
    run_adjacent_zones_mmxr_loops(false, &configs());
}

#[test]
fn carrier_edge_trim_next_to_x87_zone_mmxr_and_loop_head_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    run_adjacent_zones_mmxr_loops(true, &configs32());
}
