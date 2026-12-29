//! AVX2 hot-kernel codegen.
//!
//! Tests sub-items (a)–(d) under the x64 engine default `Config` (built as
//! `vmmate_xtajit::x64_config()` builds it: FLAGS2, units, CALLINL, YWB, AVXQ, SHUF1, MADDKEEP):
//! - (a) Wide `maddubs_keep` across non-clobbering ops (`vpaddw`, `vmovdqu`, `vinserti128`,
//!   `vpshufb`, `lea`, etc.), invalidated on multiplier write or branch join.
//! - (b) `lanes3` in-place `a1`/`b1` pool register reuse (eliminating 128-bit STLF
//!   spill/reload stalls while preserving shared YMMH and YWB fault records).
//! - (c) `l3()` completion for `Pack*` (`vpacksswb/dw`, `vpackuswb/dw`), `Pshufb`, `Psign*`,
//!   and `Phadd*`/`Phsub*`.
//! - (d) Single `mem_addr` + `ldp`/`stp q` for 256-bit loads/stores, skipping `tst #31` only on
//!   statically proven 32B-aligned RIP-relative constants in read-only image pages, keeping `#GP`
//!   and page-edge `#PF` state exact.

use vmmate_x86::jit::{
    self, AVXQ_ALL, BLOCK_SIMD_DEFAULT, CALL_INLINE_BIG, Config, Tso, UNIT_CAP_DEFAULT,
    UNIT_HEAT_DEFAULT, fault,
};
use vmmate_x86::testkit::{self, Rng, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

const DATA: usize = 0x10000;
const RBP_OFF: usize = 0x4000;

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    testkit::lock()
}

/// Build the x64 engine default `Config`, matching `vmmate_xtajit::x64_config()` (with
/// hardware-TSO fallback when unavailable), so FLAGS2, units, CALLINL, YWB, AVXQ, SHUF1 and
/// MADDKEEP are all on.
fn x64_engine_config() -> Config {
    let mut c = Config::default()
        .with_levers(
            "every,ic,fault_flags,statemap,flags2,ywb,avxq,shuf1,maddkeep,callinl,callinl_big,\
             callinl_tail,callinl_unit,unit_flags2,dispatch2,flagx,simdlower,shuf2,blendm,\
             intfast,zeroidiom,mmxv,mmxwb,mmxr",
        )
        .expect("engine levers");
    // Enable Item 3 switches when present (fails before Item 3, passes after).
    if let Some(w) = c.with_levers("maddkeep_wide") {
        c = w;
    }
    if let Some(w) = c.with_levers("avx2_fast") {
        c = w;
    }
    c.avxq = AVXQ_ALL;
    c.unit_cap = UNIT_CAP_DEFAULT;
    c.unit_heat = UNIT_HEAT_DEFAULT;
    c.call_inline_big = CALL_INLINE_BIG;
    c.max_block_insts_simd = BLOCK_SIMD_DEFAULT;
    c.tso = if jit::enable_hw_tso() {
        Tso::Hardware
    } else {
        Tso::Rcpc
    };
    c.vec_plain = true;
    c
}

struct ReadOnly(u64);
impl ReadOnly {
    fn new(w: &Window) -> ReadOnly {
        protect(w.code, libc::PROT_READ);
        ReadOnly(w.code)
    }
}
impl Drop for ReadOnly {
    fn drop(&mut self) {
        protect(self.0, libc::PROT_READ | libc::PROT_WRITE);
    }
}

fn protect(at: u64, prot: i32) {
    // SAFETY: testkit code region held under testkit::lock.
    let rc = unsafe { libc::mprotect(at as *mut libc::c_void, testkit::CODE_REGION, prot) };
    assert_eq!(rc, 0, "mprotect");
}

fn asm(src: &str) -> Vec<u8> {
    let full = format!(".text\n_p:\n{}\n_e:\n", src.replace("; ", "\n"));
    testkit::assemble(&full)
        .unwrap_or_else(|e| panic!("assemble failed:\n{full}\n{e}"))
        .func("p")
        .to_vec()
}

fn load_window(code: &[u8], data: &[u8]) {
    let w = testkit::window();
    assert!(code.len() <= testkit::CODE_LIMIT);
    assert!(data.len() <= DATA);
    // SAFETY: testkit window held under testkit::lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
}

fn code_words(code: &[u8], cfg: Config, ro: bool) -> Vec<u32> {
    let w = testkit::window();
    let data = vec![0u8; DATA];
    load_window(code, &data);
    let _ro = ro.then(|| ReadOnly::new(&w));
    let mut j = jit::Jit::new(cfg);
    jit::codegen_words_in_place(&mut [&mut j], w.code)
        .remove(0)
        .expect("block translates")
}

#[derive(Debug)]
struct RunOut {
    cpu: CpuState,
    data: Vec<u8>,
    exit: Exit,
}

fn exec_one(
    code: &[u8],
    data: &[u8],
    init: &CpuState,
    mode: Mode,
    cfg: Config,
    ro: bool,
) -> RunOut {
    let w = testkit::window();
    load_window(code, data);
    let _ro = (ro && mode == Mode::Jit && !cfg.interp_only).then(|| ReadOnly::new(&w));
    let mut emu = Emulator::with_config(mode, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let mut cpu = Box::new(init.clone());
    cpu.rip = w.code;
    // SAFETY: code, data and stack live in testkit window (plus any test mmap).
    let exit = unsafe { emu.run(&mut cpu) };
    assert!(
        !matches!(exit, Exit::Boundary(a) if a != end),
        "unexpected boundary: {exit:x?}"
    );
    // SAFETY: data slice mapped for process lifetime.
    let out_data = unsafe { std::slice::from_raw_parts(w.data as *const u8, data.len()) }.to_vec();
    RunOut {
        cpu: *cpu,
        data: out_data,
        exit,
    }
}

fn oracle(code: &[u8], data: &[u8], init: &CpuState, may_fault: bool) -> RunOut {
    if may_fault {
        let cfg = Config {
            interp_only: true,
            ..Config::default()
        };
        exec_one(code, data, init, Mode::Jit, cfg, false)
    } else {
        exec_one(code, data, init, Mode::Interp, Config::default(), false)
    }
}

fn diff_out(a: &RunOut, b: &RunOut) -> String {
    let mut s = String::new();
    if a.exit != b.exit {
        s += &format!("  exit: interp {:x?} jit {:x?}\n", a.exit, b.exit);
    }
    if a.cpu.rip != b.cpu.rip {
        s += &format!("  rip: interp {:#x} jit {:#x}\n", a.cpu.rip, b.cpu.rip);
    }
    for r in 0..16 {
        if a.cpu.gpr[r] != b.cpu.gpr[r] {
            s += &format!(
                "  r{r}: interp {:#x} jit {:#x}\n",
                a.cpu.gpr[r], b.cpu.gpr[r]
            );
        }
        if a.cpu.xmm[r] != b.cpu.xmm[r] || a.cpu.ymmh[r] != b.cpu.ymmh[r] {
            s += &format!(
                "  ymm{r}: interp {:016x?}{:016x?} jit {:016x?}{:016x?}\n",
                a.cpu.ymmh[r], a.cpu.xmm[r], b.cpu.ymmh[r], b.cpu.xmm[r]
            );
        }
    }
    if a.cpu.mxcsr != b.cpu.mxcsr {
        s += &format!(
            "  mxcsr: interp {:#x} jit {:#x}\n",
            a.cpu.mxcsr, b.cpu.mxcsr
        );
    }
    if a.cpu.rflags() != b.cpu.rflags() {
        s += &format!(
            "  rflags: interp {:#x} jit {:#x}\n",
            a.cpu.rflags(),
            b.cpu.rflags()
        );
    }
    if let Some(k) = (0..a.data.len()).find(|&k| a.data[k] != b.data[k]) {
        s += &format!(
            "  data[{k:#x}]: interp {:#04x} jit {:#04x}\n",
            a.data[k], b.data[k]
        );
    }
    s
}

fn rand_cpu(rng: &mut Rng) -> CpuState {
    let w = testkit::window();
    let mut c = CpuState::new();
    for r in 0..16 {
        c.gpr[r] = rng.u64();
        c.xmm[r] = [rng.u64(), rng.u64()];
        c.ymmh[r] = [rng.u64(), rng.u64()];
    }
    c.gpr[4] = w.data + 0x8000; // RSP
    c.gpr[5] = w.data + RBP_OFF as u64; // RBP (32B aligned)
    c.gpr[6] = w.data + RBP_OFF as u64 + 0x400; // RSI (32B aligned)
    c.gpr[7] = w.data + RBP_OFF as u64 + 0x800; // RDI (32B aligned)
    c.gpr[0] = w.data + RBP_OFF as u64 + 0x200; // RAX (32B aligned)
    c.gpr[2] = 0x20; // RDX (index)
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    c
}

fn rand_data(rng: &mut Rng) -> Vec<u8> {
    let mut d = vec![0u8; DATA];
    for chunk in d.as_chunks_mut::<8>().0 {
        *chunk = rng.u64().to_le_bytes();
    }
    d
}

fn is_ldp_q(w: u32) -> bool {
    (w & 0xffc0_0000) == 0xad40_0000
}

fn is_stp_q(w: u32) -> bool {
    (w & 0xffc0_0000) == 0xad00_0000
}

fn is_tst_imm_31(w: u32) -> bool {
    // TST Xn, #31 == ANDS XZR, Xn, #0x1f (sf=1, opc=3, N=1, immr=0, imms=4, rd=31)
    (w & 0xffff_fc1f) == 0xf240_101f
}

fn is_ymmh_ldr(w: u32) -> bool {
    // LDR Qt, [x28, #uimm] where uimm is in off::YMMH..off::YMMH+256
    let op = w & 0xffc0_0000;
    let rn = (w >> 5) & 31;
    if rn != 28 || op != 0x3dc0_0000 {
        return false;
    }
    let imm = ((w >> 10) & 0xfff) * 16;
    (0x280..=0x3c0).contains(&imm)
}

/// Item 3(a): wide `maddubs_keep` keeps the multiplier halves across non-clobbering ops
/// (`vpaddw`, `vmovdqu`, `vinserti128`, `vpshufb`, `lea`, `vpackuswb`, `vpmulhrsw`), saving 7
/// host words per non-adjacent `vpmaddubsw` site while matching the interpreter on random,
/// saturation-edge, multiplier-clobber, and join cases.
#[test]
fn item3a_maddubs_keep_wide_words_and_exact() {
    let _g = setup();
    let cfg = x64_engine_config();
    let base_cfg = Config {
        maddubs_keep: false,
        ..cfg
    };

    // Non-adjacent vpmaddubsw chain: 4 vpmaddubsw with %ymm7
    // separated by vpaddw, vmovdqu, vinserti128, vpshufb, lea, vpmulhrsw.
    let chain = "\
        vpmaddubsw %ymm7,%ymm0,%ymm1; \
        vpaddw %ymm1,%ymm2,%ymm2; \
        vmovdqu 0x40(%rbp),%ymm8; \
        vpmaddubsw %ymm7,%ymm8,%ymm3; \
        vinserti128 $1,0x60(%rbp),%ymm4,%ymm4; \
        lea 0x20(%rbp),%rax; \
        vpshufb %ymm5,%ymm4,%ymm4; \
        vpmaddubsw %ymm7,%ymm4,%ymm9; \
        vpmulhrsw %ymm6,%ymm9,%ymm9; \
        vpmaddubsw %ymm7,%ymm10,%ymm11; \
        ret";
    let code = asm(chain);
    let w_off = code_words(&code, base_cfg, false);
    let w_on = code_words(&code, cfg, false);
    eprintln!(
        "item3a vpmaddubsw non-adjacent chain: maddkeep=off {}w, engine(wide)=on {}w (saved {}w)",
        w_off.len(),
        w_on.len(),
        w_off.len().saturating_sub(w_on.len())
    );
    // 3 non-adjacent reuse sites * 7 words each = 21 words saved (baseline saved 0).
    assert!(
        w_on.len() + 21 <= w_off.len(),
        "item3a: expected >=21 words saved on 4-site non-adjacent chain (off={}, on={})",
        w_off.len(),
        w_on.len()
    );

    // Exactness vs interpreter: random + saturation edge inputs + multiplier overwrite + different
    // multiplier + 128b/256b mix + branch join.
    let full_prog = "\
        vpmaddubsw %ymm7,%ymm0,%ymm1; \
        vpaddw %ymm1,%ymm2,%ymm2; \
        vmovdqu 0x40(%rbp),%ymm8; \
        vpmaddubsw %ymm7,%ymm8,%ymm3; \
        vinserti128 $1,0x60(%rbp),%ymm4,%ymm4; \
        lea 0x20(%rbp),%rax; \
        vpshufb %ymm5,%ymm4,%ymm4; \
        vpmaddubsw %ymm7,%ymm4,%ymm9; \
        vpmaddubsw %xmm7,%xmm10,%xmm11; \
        vpmaddubsw %ymm7,%ymm12,%ymm13; \
        vpaddb %ymm1,%ymm7,%ymm7; \
        vpmaddubsw %ymm7,%ymm0,%ymm14; \
        vpmaddubsw %ymm6,%ymm2,%ymm15; \
        vpaddw %ymm15,%ymm14,%ymm14; \
        vpmaddubsw %ymm6,%ymm3,%ymm12; \
        test $1,%ecx; \
        jz 1f; \
        vpmaddubsw %ymm6,%ymm4,%ymm1; \
        1: \
        vpmaddubsw %ymm6,%ymm5,%ymm2; \
        vmovdqu %ymm1,0x100(%rbp); \
        vmovdqu %ymm2,0x120(%rbp); \
        vmovdqu %ymm14,0x140(%rbp)";
    let prog_code = asm(full_prog);
    let mut rng = Rng(0x17e3_a001);
    for iter in 0..12 {
        let mut cpu = rand_cpu(&mut rng);
        let data = rand_data(&mut rng);
        if iter == 0 {
            // Saturation extremes: unsigned 0xff * signed 0x7f (+32385*2 -> +32767) and
            // unsigned 0xff * signed 0x80 (-32640*2 -> -32768).
            cpu.xmm[0] = [0xffff_ffff_ffff_ffff, 0xffff_ffff_ffff_ffff];
            cpu.ymmh[0] = [0xffff_ffff_ffff_ffff, 0x00ff_ff00_ff80_80ff];
            cpu.xmm[7] = [0x7f7f_8080_7f80_807f, 0x8080_7f7f_01ff_fe02];
            cpu.ymmh[7] = [0x8080_8080_7f7f_7f7f, 0x807f_0000_ffff_0180];
            cpu.gpr[1] = 0; // take branch to join
        } else if iter == 1 {
            cpu.gpr[1] = 1; // fall through into join
        }
        let want = oracle(&prog_code, &data, &cpu, false);
        let got = exec_one(&prog_code, &data, &cpu, Mode::Jit, cfg, false);
        let d = diff_out(&want, &got);
        assert!(d.is_empty(), "item3a iter {iter}:\n{d}");
    }
}

/// Item 3(b): `lanes3` reuses `a1` (or `b1`) in place instead of allocating a fresh `ytmp()`,
/// eliminating 128-bit STLF spill+reload in a full-pool kernel while keeping shared YMMH and YWB
/// faults exact.
#[test]
fn item3b_lanes3_inplace_a1_words_and_exact() {
    let _g = setup();
    let cfg = x64_engine_config();

    // 8 live YMMs filling the 8-reg pool, then 2-address
    // `vpaddw %ymm4,%ymm3,%ymm3`, `vpmulhrsw %ymm1,%ymm8,%ymm1`, `vpaddw %ymm2,%ymm1,%ymm1`,
    // and mem-source `vpaddw 0x40(%rbp),%ymm3,%ymm3`. Without in-place reuse, each 2-address
    // op allocates a fresh ytmp() and evicts+reloads a live YMMH from the full 8-reg pool!
    let kernel = "\
        vmovdqu 0x00(%rbp),%ymm0; \
        vmovdqu 0x20(%rbp),%ymm1; \
        vmovdqu 0x40(%rbp),%ymm2; \
        vmovdqu 0x60(%rbp),%ymm3; \
        vmovdqu 0x80(%rbp),%ymm4; \
        vmovdqu 0xa0(%rbp),%ymm5; \
        vmovdqu 0xc0(%rbp),%ymm6; \
        vmovdqu 0xe0(%rbp),%ymm8; \
        vpaddw %ymm4,%ymm3,%ymm3; \
        vpmulhrsw %ymm1,%ymm8,%ymm1; \
        vpaddw %ymm2,%ymm1,%ymm1; \
        vpaddw %ymm5,%ymm0,%ymm0; \
        vpsubw %ymm6,%ymm2,%ymm2; \
        vpaddw %ymm0,%ymm3,%ymm3; \
        vpaddw %ymm8,%ymm6,%ymm6; \
        vpaddw %ymm4,%ymm5,%ymm5; \
        ret";
    let code = asm(kernel);
    let w = code_words(&code, cfg, false);
    let ymmh_ldr = w.iter().filter(|&&x| is_ymmh_ldr(x)).count();
    eprintln!(
        "item3b 8-live-YMM lanes3 kernel: {} words, {} ymmh reloads",
        w.len(),
        ymmh_ldr
    );
    // All 8 YMMs fit in v24..v31! With in-place a1/b1 reuse, the 8 ALU ops need ZERO extra pool
    // regs -> 0 YMMH reloads (eliminating the 128-bit STLF stall). Before Item 3(b), each
    // fresh ytmp() evicts a resident YMMH and forces a reload on subsequent ops (>= 6 reloads).
    assert_eq!(
        ymmh_ldr,
        0,
        "item3b: expected 0 ymmh reloads in 8-live-YMM kernel (got {ymmh_ldr}, total {}w)",
        w.len()
    );

    // Exactness: shared YMMH (`vmovdqa %ymm3, %ymm9` shares pool reg with %ymm3, so modifying
    // %ymm3 must NOT clobber %ymm9!), dn == vreg, dn == sn, dn == vreg == sn, mem-source, and
    // YWB faulting load with dirty pool regs.
    let shared_prog = "\
        vmovdqu 0x00(%rbp),%ymm0; \
        vmovdqu 0x20(%rbp),%ymm1; \
        vmovdqu 0x40(%rbp),%ymm2; \
        vmovdqu 0x60(%rbp),%ymm3; \
        vmovdqu 0x80(%rbp),%ymm4; \
        vmovdqu 0xa0(%rbp),%ymm5; \
        vmovdqu 0xc0(%rbp),%ymm6; \
        vmovdqu 0xe0(%rbp),%ymm8; \
        vmovdqa %ymm3,%ymm9; \
        vpaddw %ymm4,%ymm3,%ymm3; \
        vpmulhrsw %ymm1,%ymm8,%ymm1; \
        vpaddw %ymm2,%ymm2,%ymm2; \
        vpaddw 0x100(%rbp),%ymm3,%ymm3; \
        vpsubw 0x120(%rbp),%ymm5,%ymm10; \
        vpaddw %ymm9,%ymm3,%ymm0; \
        vmovdqu %ymm0,0x200(%rbp); \
        vmovdqu %ymm1,0x220(%rbp); \
        vmovdqu %ymm2,0x240(%rbp); \
        vmovdqu %ymm3,0x260(%rbp); \
        vmovdqu %ymm9,0x280(%rbp); \
        vmovdqu %ymm10,0x2a0(%rbp)";
    let prog_code = asm(shared_prog);
    let mut rng = Rng(0x17e3_b002);
    for iter in 0..8 {
        let cpu = rand_cpu(&mut rng);
        let data = rand_data(&mut rng);
        let want = oracle(&prog_code, &data, &cpu, false);
        let got = exec_one(&prog_code, &data, &cpu, Mode::Jit, cfg, false);
        let d = diff_out(&want, &got);
        assert!(d.is_empty(), "item3b shared iter {iter}:\n{d}");
    }

    // YWB fault check: dirty in-place updated YMMs followed by a faulting mem-source lanes3 op.
    let fault_prog = "\
        vmovdqu 0x00(%rbp),%ymm0; \
        vmovdqu 0x20(%rbp),%ymm1; \
        vpaddw %ymm1,%ymm0,%ymm0; \
        vpaddw (%rax),%ymm0,%ymm0";
    let fault_code = asm(fault_prog);
    let mut cpu = rand_cpu(&mut rng);
    cpu.gpr[0] = 0x10; // unmapped -> #PF
    let data = rand_data(&mut rng);
    let want = oracle(&fault_code, &data, &cpu, true);
    let got = exec_one(&fault_code, &data, &cpu, Mode::Jit, cfg, false);
    assert!(matches!(want.exit, Exit::Fault(Fault::PageFault)));
    let d = diff_out(&want, &got);
    assert!(d.is_empty(), "item3b YWB fault:\n{d}");
}

/// Item 3(c): `l3()` completion for `Pack*`, `Pshufb`, `Psign*`, and `Phadd*`/`Phsub*`:
/// strictly fewer host words than `lanes()` fallback, and exact vs interpreter on random + edge
/// values (`0x80`, saturation extremes, `vd == a`, `vd == b`, `vd == a == b`, reg & mem, 128b & 256b).
#[test]
fn item3c_l3_pack_pshufb_psign_phadd_words_and_exact() {
    let _g = setup();
    let cfg = x64_engine_config();
    let no_lanes = Config { avxq: 0, ..cfg };

    let word_cases = [
        ("vpackuswb ymm", "vpackuswb %ymm3,%ymm1,%ymm1; ret", 3),
        ("vpacksswb ymm", "vpacksswb %ymm3,%ymm1,%ymm2; ret", 2),
        ("vpackssdw ymm", "vpackssdw %ymm3,%ymm1,%ymm2; ret", 2),
        ("vpackusdw ymm", "vpackusdw %ymm3,%ymm1,%ymm2; ret", 2),
        ("vpshufb ymm", "vpshufb %ymm5,%ymm3,%ymm3; ret", 4),
        ("vpsignb ymm", "vpsignb %ymm3,%ymm1,%ymm2; ret", 2),
        ("vpsignw ymm", "vpsignw %ymm3,%ymm1,%ymm2; ret", 2),
        ("vpsignd ymm", "vpsignd %ymm3,%ymm1,%ymm2; ret", 2),
        ("vphaddw ymm", "vphaddw %ymm3,%ymm1,%ymm2; ret", 2),
        ("vphaddd ymm", "vphaddd %ymm3,%ymm1,%ymm2; ret", 2),
        ("vphaddsw ymm", "vphaddsw %ymm3,%ymm1,%ymm2; ret", 2),
        ("vphsubw ymm", "vphsubw %ymm3,%ymm1,%ymm2; ret", 2),
        ("vphsubd ymm", "vphsubd %ymm3,%ymm1,%ymm2; ret", 2),
        ("vphsubsw ymm", "vphsubsw %ymm3,%ymm1,%ymm2; ret", 2),
    ];
    for (name, body, min_save) in word_cases {
        let code = asm(body);
        let w_off = code_words(&code, no_lanes, false);
        let w_on = code_words(&code, cfg, false);
        let saved = w_off.len().saturating_sub(w_on.len());
        eprintln!(
            "item3c {name}: avxq=0 {}w, engine {}w (saved {}w)",
            w_off.len(),
            w_on.len(),
            saved
        );
        assert!(
            w_on.len() + min_save <= w_off.len(),
            "item3c {name}: expected >={min_save} words saved (off={}, on={})",
            w_off.len(),
            w_on.len()
        );
    }

    // Comprehensive execution vs interpreter across all 14 ops (256b + 128b, vd==a, vd==b,
    // vd==a==b, distinct dst, and memory operand).
    let exec_prog = "\
        vpacksswb %ymm1,%ymm0,%ymm2; \
        vpacksswb %ymm3,%ymm3,%ymm3; \
        vpacksswb %ymm0,%ymm4,%ymm0; \
        vpacksswb 0x20(%rbp),%ymm5,%ymm6; \
        vpackssdw %ymm1,%ymm2,%ymm7; \
        vpackssdw %ymm7,%ymm0,%ymm7; \
        vpackuswb %ymm3,%ymm4,%ymm8; \
        vpackuswb %ymm8,%ymm8,%ymm8; \
        vpackuswb 0x40(%rbp),%ymm1,%ymm9; \
        vpackusdw %ymm5,%ymm6,%ymm10; \
        vpackusdw %ymm10,%ymm2,%ymm10; \
        vpshufb %ymm1,%ymm0,%ymm11; \
        vpshufb %ymm11,%ymm11,%ymm11; \
        vpshufb %ymm3,%ymm12,%ymm3; \
        vpshufb 0x60(%rbp),%ymm4,%ymm12; \
        vpsignb %ymm1,%ymm0,%ymm13; \
        vpsignb %ymm13,%ymm13,%ymm13; \
        vpsignw %ymm2,%ymm3,%ymm14; \
        vpsignd 0x80(%rbp),%ymm4,%ymm15; \
        vphaddw %ymm5,%ymm6,%ymm0; \
        vphaddw %ymm0,%ymm0,%ymm0; \
        vphaddd %ymm7,%ymm8,%ymm1; \
        vphaddsw %ymm9,%ymm10,%ymm2; \
        vphsubw %ymm11,%ymm12,%ymm3; \
        vphsubd %ymm13,%ymm14,%ymm4; \
        vphsubsw 0xa0(%rbp),%ymm15,%ymm5; \
        vpackuswb %xmm1,%xmm0,%xmm6; \
        vpshufb %xmm2,%xmm3,%xmm7; \
        vpsignb %xmm4,%xmm5,%xmm8; \
        vpsignw %xmm5,%xmm4,%xmm9; \
        vpsignd %xmm6,%xmm7,%xmm10; \
        vphaddw %xmm8,%xmm9,%xmm11; \
        vphaddsw %xmm10,%xmm11,%xmm12; \
        vphsubsw %xmm12,%xmm13,%xmm14";
    let code = asm(exec_prog);
    let mut rng = Rng(0x17e3_c003);
    for iter in 0..16 {
        let mut cpu = rand_cpu(&mut rng);
        let mut data = rand_data(&mut rng);
        if iter == 0 {
            // Edge values: 0x80 for pshufb/psignb, 0x8000 for psignw/pack/phaddsw,
            // 0x80000000 for psignd/packdw, 0x00, 0x7f, 0xff, +/-128, +/-32768.
            let edges: [u64; 8] = [
                0x8080_8080_007f_ff01,
                0x8000_7fff_0000_ffff,
                0x8000_0000_7fff_ffff,
                0x0000_0000_ffff_ffff,
                0x0102_0304_8081_8f90,
                0x7f80_ff00_00ff_807f,
                0x0080_ff7f_0100_feff,
                0xdead_beef_8000_0000,
            ];
            for r in 0..16 {
                cpu.xmm[r] = [edges[r % edges.len()], edges[(r + 3) % edges.len()]];
                cpu.ymmh[r] = [edges[(r + 1) % edges.len()], edges[(r + 5) % edges.len()]];
            }
            for k in (0..0x200).step_by(8) {
                let v = edges[(k / 8) % edges.len()];
                data[RBP_OFF + k..RBP_OFF + k + 8].copy_from_slice(&v.to_le_bytes());
            }
        }
        let want = oracle(&code, &data, &cpu, false);
        let got = exec_one(&code, &data, &cpu, Mode::Jit, cfg, false);
        let d = diff_out(&want, &got);
        assert!(d.is_empty(), "item3c iter {iter}:\n{d}");
    }
}

/// Item 3(d): single `mem_addr` + `ldp`/`stp q` for 256-bit loads/stores, skipping `tst #31`
/// only for statically proven 32B-aligned RIP-relative constants in read-only image pages,
/// keeping `#GP` and page-edge `#PF` state exact.
#[test]
fn item3d_256bit_ldp_stp_and_riprel_align32_words_and_exact() {
    let _g = setup();
    let cfg = x64_engine_config();

    // 1. Word-count test: RIP-relative 32B-aligned vmovdqa in a read-only image page.
    // On d1b830278e this emits 13 words for vmovdqa alone (3x mem_addr + tst #31 + b.ne + 2x ldur).
    // With Item 3(d), it emits 4 words (movz/movk/movk + ldp q) and ZERO tst #31!
    let riprel_ro_src = "\
        vmovdqa K32(%rip),%ymm2; \
        ret; \
        .balign 32; \
        K32: .quad 0x0102030405060708, 0x1112131415161718, 0x2122232425262728, 0x3132333435363738";
    let riprel_ro = asm(riprel_ro_src);
    let w_ro = code_words(&riprel_ro, cfg, true);
    let w_rw = code_words(&riprel_ro, cfg, false);
    eprintln!(
        "item3d RIP-rel 32B-aligned vmovdqa: RO-image {}w (ldp={}, tst31={}), RW {}w (ldp={}, tst31={})",
        w_ro.len(),
        w_ro.iter().filter(|&&x| is_ldp_q(x)).count(),
        w_ro.iter().filter(|&&x| is_tst_imm_31(x)).count(),
        w_rw.len(),
        w_rw.iter().filter(|&&x| is_ldp_q(x)).count(),
        w_rw.iter().filter(|&&x| is_tst_imm_31(x)).count()
    );
    assert!(
        w_ro.iter().any(|&x| is_ldp_q(x)),
        "item3d: RO RIP-rel vmovdqa must emit ldp q"
    );
    assert!(
        !w_ro.iter().any(|&x| is_tst_imm_31(x)),
        "item3d: RO 32B-aligned RIP-rel vmovdqa must skip tst #31"
    );
    assert!(
        w_rw.iter().any(|&x| is_tst_imm_31(x)),
        "item3d: RW RIP-rel vmovdqa must KEEP tst #31"
    );
    assert!(
        w_ro.len() + 2 <= w_rw.len(),
        "item3d: RO ({}) must save at least tst+b.ne vs RW ({})",
        w_ro.len(),
        w_rw.len()
    );

    // 2. Unaligned RIP-relative vmovdqa in RO image MUST keep tst #31 and fault with #GP!
    let riprel_unaligned_src = "\
        vmovdqa K16(%rip),%ymm2; \
        ret; \
        .balign 32; \
        .space 16; \
        K16: .quad 1, 2, 3, 4";
    let riprel_unaligned = asm(riprel_unaligned_src);
    let w_un = code_words(&riprel_unaligned, cfg, true);
    assert!(
        w_un.iter().any(|&x| is_tst_imm_31(x)),
        "item3d: unaligned RIP-rel vmovdqa in RO image must KEEP tst #31"
    );

    // 3. Register-base 256-bit vmovdqu/vmovdqa/vmovntdq load/store & ALU mem operand emit ldp/stp q.
    let reg_moves = asm("\
        vmovdqu 0x40(%rbp),%ymm0; \
        vmovdqa 0x100(%rbp),%ymm1; \
        vpaddw 0x200(%rbp),%ymm1,%ymm2; \
        vmovdqu %ymm0,0x300(%rbp); \
        vmovntdq %ymm2,0x320(%rbp); \
        ret");
    let w_reg = code_words(&reg_moves, cfg, false);
    let n_ldp = w_reg.iter().filter(|&&x| is_ldp_q(x)).count();
    let n_stp = w_reg.iter().filter(|&&x| is_stp_q(x)).count();
    eprintln!(
        "item3d reg-base 256b moves+ALU: {}w (ldp_q={}, stp_q={})",
        w_reg.len(),
        n_ldp,
        n_stp
    );
    assert!(n_ldp >= 3, "item3d: expected >=3 ldp_q (got {n_ldp})");
    assert!(n_stp >= 2, "item3d: expected >=2 stp_q (got {n_stp})");

    // 4. Execution vs interpreter: RIP-rel RO aligned, reg-base aligned/unaligned, indexed,
    // large offsets, and both Tso::Hardware/Rcpc modes.
    let exec_moves = asm("\
        vmovdqa K32(%rip),%ymm0; \
        vmovdqu 0x00(%rbp),%ymm1; \
        vmovdqu 0x07(%rbp),%ymm2; \
        vmovdqu 0x10(%rbp),%ymm3; \
        vmovdqu 0x200(%rbp),%ymm4; \
        vmovdqu (%rbp,%rdx,2),%ymm5; \
        vmovdqa 0x100(%rbp),%ymm6; \
        vmovaps 0x120(%rbp),%ymm7; \
        vpaddw 0x140(%rbp),%ymm6,%ymm8; \
        vpaddw 0x145(%rbp),%ymm7,%ymm9; \
        vmovdqu %ymm0,0x400(%rbp); \
        vmovdqu %ymm2,0x423(%rbp); \
        vmovdqa %ymm8,0x460(%rbp); \
        vmovntdq %ymm9,0x480(%rbp); \
        vmovdqu %ymm5,0x600(%rbp); \
        jmp 99f; \
        .balign 32; \
        K32: .quad 0x1122334455667788, 0x99aabbccddeeff00, 0x0f1e2d3c4b5a6978, 0x8796a5b4c3d2e1f0; \
        99: nop");
    let mut rng = Rng(0x17e3_d004);
    for (label, c) in [
        ("engine", cfg),
        (
            "rcpc-strict",
            Config {
                tso: Tso::Rcpc,
                vec_plain: false,
                vec_fence: false,
                ..cfg
            },
        ),
        (
            "rcpc-fence",
            Config {
                tso: Tso::Rcpc,
                vec_plain: false,
                vec_fence: true,
                ..cfg
            },
        ),
    ] {
        for iter in 0..4 {
            let cpu = rand_cpu(&mut rng);
            let data = rand_data(&mut rng);
            let want = oracle(&exec_moves, &data, &cpu, false);
            let got = exec_one(&exec_moves, &data, &cpu, Mode::Jit, c, true);
            let d = diff_out(&want, &got);
            assert!(d.is_empty(), "item3d {label} iter {iter}:\n{d}");
        }
    }

    // 5. Exact #GP on unaligned vmovdqa / vmovntdq (reg offsets +1, +8, +16, +31 AND unaligned
    // RIP-rel in RO image).
    let gp_load = asm("vmovdqu 0x00(%rbp),%ymm3; vmovdqa (%rax),%ymm3");
    let gp_store = asm("vmovdqu 0x00(%rbp),%ymm3; vmovntdq %ymm3,(%rax)");
    let gp_off16 = asm("vmovdqu 0x00(%rbp),%ymm3; vmovdqa 0x10(%rax),%ymm3");
    let data = rand_data(&mut rng);
    for off in [1u64, 8, 16, 31] {
        let mut cpu = rand_cpu(&mut rng);
        cpu.gpr[0] = testkit::window().data + RBP_OFF as u64 + off;
        for (name, cbytes) in [("vmovdqa load", &gp_load), ("vmovntdq store", &gp_store)] {
            let want = oracle(cbytes, &data, &cpu, true);
            let got = exec_one(cbytes, &data, &cpu, Mode::Jit, cfg, false);
            assert!(
                matches!(want.exit, Exit::Fault(Fault::GeneralProtection)),
                "{name} +{off}: expected #GP, got {:?}",
                want.exit
            );
            let d = diff_out(&want, &got);
            assert!(d.is_empty(), "item3d #GP {name} +{off}:\n{d}");
        }
    }
    // Base is 32B-aligned, displacement +16 makes effective address unaligned -> must #GP!
    {
        let cpu = rand_cpu(&mut rng);
        let want = oracle(&gp_off16, &data, &cpu, true);
        let got = exec_one(&gp_off16, &data, &cpu, Mode::Jit, cfg, false);
        assert!(matches!(want.exit, Exit::Fault(Fault::GeneralProtection)));
        let d = diff_out(&want, &got);
        assert!(d.is_empty(), "item3d #GP disp+16:\n{d}");
    }
    // Unaligned RIP-rel vmovdqa in RO image -> exact #GP!
    {
        let cpu = rand_cpu(&mut rng);
        let want = oracle(&riprel_unaligned, &data, &cpu, true);
        let got = exec_one(&riprel_unaligned, &data, &cpu, Mode::Jit, cfg, true);
        assert!(matches!(want.exit, Exit::Fault(Fault::GeneralProtection)));
        let d = diff_out(&want, &got);
        assert!(d.is_empty(), "item3d #GP unaligned RIP-rel:\n{d}");
    }

    // 6. Exact #PF on faulting 256-bit vmovdqu load at a PAGE EDGE (page 0 mapped RW, page 1
    // PROT_NONE; load starts at page1 - 16 so low 16B is mapped and high 16B faults).
    // XMM[dn] and all dirty YMMH must be 100% unmodified at the fault!
    let ps = jit::smc::page_size() as usize;
    // SAFETY: fresh 2-page anonymous mapping, unmapped below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ps * 2,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED, "mmap 2 pages");
    // Fill page 0 with recognizable non-zero sentinel bytes so any premature clobber of XMM[dn]
    // by an unsafe direct `ldp q(dn), q(h), [rax]` would immediately diverge from the oracle!
    // SAFETY: page 0 is RW.
    unsafe {
        std::ptr::write_bytes(map as *mut u8, 0xa5, ps);
        assert_eq!(
            libc::mprotect(
                (map as *mut u8).add(ps) as *mut libc::c_void,
                ps,
                libc::PROT_NONE
            ),
            0
        );
    }
    let edge_prog = asm("\
        vmovdqu 0x00(%rbp),%ymm0; \
        vmovdqu 0x20(%rbp),%ymm1; \
        vpaddw %ymm1,%ymm0,%ymm0; \
        vmovdqu (%rax),%ymm0");
    let edge_alu = asm("\
        vmovdqu 0x00(%rbp),%ymm0; \
        vmovdqu 0x20(%rbp),%ymm1; \
        vpaddw %ymm1,%ymm0,%ymm0; \
        vpaddw (%rax),%ymm0,%ymm2");
    for (name, prog) in [
        ("vmovdqu page-edge", &edge_prog),
        ("vpaddw m256 page-edge", &edge_alu),
    ] {
        for delta in [16usize, 24, 8, 1] {
            let mut cpu = rand_cpu(&mut rng);
            cpu.gpr[0] = (map as u64) + (ps - delta) as u64;
            let want = oracle(prog, &data, &cpu, true);
            let got = exec_one(prog, &data, &cpu, Mode::Jit, cfg, false);
            assert!(
                matches!(want.exit, Exit::Fault(Fault::PageFault)),
                "{name} -{delta}: expected #PF, got {:?}",
                want.exit
            );
            let d = diff_out(&want, &got);
            assert!(d.is_empty(), "item3d {name} -{delta}:\n{d}");
        }
    }
    // SAFETY: unmap our 2-page mapping.
    unsafe {
        assert_eq!(libc::munmap(map, ps * 2), 0);
    }
}

/// Task 1 (mb_preserves soundness): exhaustive differential test over every VEX form allowed by
/// `avx::mb_preserves` (every allowed `L3` kind, zero idioms, `MovX`/`Lddqu`, `Vbcast`,
/// `Vins128`, `Vext128`, `Vperm2`, `Vperm(8)`, `Blendv`, plus `keeps_ycache` integer forms and
/// a helper-calling integer op). For each form `X`, runs:
///   `vpmaddubsw %ymm7,%ymm0,%ymm1; X; vpmaddubsw %ymm7,%ymm2,%ymm3`
/// with fixed-seed random inputs and verifies (1) `maddkeep_wide` actually fires (saves 7 words
/// on the 2nd `vpmaddubsw` for every preserved form) and (2) exact equality with the interpreter
/// across all 16 YMMs, GPRs, RFLAGS, MXCSR, and memory.
#[test]
fn item3a_mb_preserves_exhaustive_diff() {
    let _g = setup();
    let cfg = x64_engine_config();
    let no_wide = Config {
        maddubs_keep_wide: false,
        ..cfg
    };

    // Every allowed form X (writing dst != %ymm7, sometimes writing %ymm0/%ymm1/%ymm2/%ymm4 or
    // in-place dn==vreg / dn==sn, plus memory operands).
    let preserved: &[(&str, &str)] = &[
        // L3::Vvv (Pi + P4)
        ("vpaddb", "vpaddb %ymm4,%ymm1,%ymm1"),
        ("vpaddw", "vpaddw %ymm4,%ymm1,%ymm5"),
        ("vpaddd", "vpaddd 0x40(%rbp),%ymm1,%ymm1"),
        ("vpaddq", "vpaddq %ymm5,%ymm4,%ymm6"),
        ("vpsubb", "vpsubb %ymm4,%ymm1,%ymm1"),
        ("vpsubw", "vpsubw %ymm5,%ymm4,%ymm5"),
        ("vpsubd", "vpsubd %ymm6,%ymm1,%ymm8"),
        ("vpsubq", "vpsubq 0x60(%rbp),%ymm4,%ymm9"),
        ("vpaddsb", "vpaddsb %ymm4,%ymm1,%ymm5"),
        ("vpaddsw", "vpaddsw %ymm4,%ymm1,%ymm1"),
        ("vpaddusb", "vpaddusb %ymm5,%ymm4,%ymm6"),
        ("vpaddusw", "vpaddusw %ymm6,%ymm1,%ymm8"),
        ("vpsubsb", "vpsubsb %ymm4,%ymm1,%ymm5"),
        ("vpsubsw", "vpsubsw %ymm5,%ymm4,%ymm6"),
        ("vpsubusb", "vpsubusb %ymm6,%ymm1,%ymm8"),
        ("vpsubusw", "vpsubusw %ymm4,%ymm1,%ymm1"),
        ("vpcmpeqb", "vpcmpeqb %ymm4,%ymm1,%ymm5"),
        ("vpcmpeqw", "vpcmpeqw %ymm5,%ymm4,%ymm6"),
        ("vpcmpeqd", "vpcmpeqd %ymm6,%ymm1,%ymm8"),
        ("vpcmpeqq", "vpcmpeqq %ymm4,%ymm5,%ymm9"),
        ("vpcmpgtb", "vpcmpgtb %ymm4,%ymm1,%ymm5"),
        ("vpcmpgtw", "vpcmpgtw %ymm5,%ymm4,%ymm6"),
        ("vpcmpgtd", "vpcmpgtd %ymm6,%ymm1,%ymm8"),
        ("vpcmpgtq", "vpcmpgtq %ymm4,%ymm5,%ymm9"),
        ("vpmullw", "vpmullw %ymm4,%ymm1,%ymm5"),
        ("vpmulld", "vpmulld %ymm5,%ymm4,%ymm6"),
        ("vpminub", "vpminub %ymm4,%ymm1,%ymm5"),
        ("vpmaxub", "vpmaxub %ymm5,%ymm4,%ymm6"),
        ("vpminsw", "vpminsw %ymm6,%ymm1,%ymm8"),
        ("vpmaxsw", "vpmaxsw %ymm4,%ymm5,%ymm9"),
        ("vpminsb", "vpminsb %ymm4,%ymm1,%ymm5"),
        ("vpmaxsb", "vpmaxsb %ymm5,%ymm4,%ymm6"),
        ("vpminsd", "vpminsd %ymm6,%ymm1,%ymm8"),
        ("vpmaxsd", "vpmaxsd %ymm4,%ymm5,%ymm9"),
        ("vpminuw", "vpminuw %ymm4,%ymm1,%ymm5"),
        ("vpmaxuw", "vpmaxuw %ymm5,%ymm4,%ymm6"),
        ("vpminud", "vpminud %ymm6,%ymm1,%ymm8"),
        ("vpmaxud", "vpmaxud %ymm4,%ymm5,%ymm9"),
        ("vpavgb", "vpavgb %ymm4,%ymm1,%ymm5"),
        ("vpavgw", "vpavgw %ymm5,%ymm4,%ymm6"),
        ("vpunpcklbw", "vpunpcklbw %ymm4,%ymm1,%ymm5"),
        ("vpunpcklwd", "vpunpcklwd %ymm5,%ymm4,%ymm6"),
        ("vpunpckldq", "vpunpckldq %ymm6,%ymm1,%ymm8"),
        ("vpunpcklqdq", "vpunpcklqdq %ymm4,%ymm5,%ymm9"),
        ("vpunpckhbw", "vpunpckhbw %ymm4,%ymm1,%ymm5"),
        ("vpunpckhwd", "vpunpckhwd %ymm5,%ymm4,%ymm6"),
        ("vpunpckhdq", "vpunpckhdq %ymm6,%ymm1,%ymm8"),
        ("vpunpckhqdq", "vpunpckhqdq %ymm4,%ymm5,%ymm9"),
        // L3::Logic & L3::AndN
        ("vpand", "vpand %ymm4,%ymm1,%ymm5"),
        ("vpor", "vpor %ymm5,%ymm4,%ymm6"),
        ("vpxor", "vpxor %ymm6,%ymm1,%ymm8"),
        ("vpandn", "vpandn %ymm4,%ymm5,%ymm9"),
        // L3::Abs
        ("vpabsb", "vpabsb %ymm1,%ymm5"),
        ("vpabsw", "vpabsw %ymm4,%ymm4"),
        ("vpabsd", "vpabsd 0x40(%rbp),%ymm6"),
        // L3::Shift
        ("vpsrlw imm", "vpsrlw $3,%ymm1,%ymm5"),
        ("vpsllw imm", "vpsllw $5,%ymm4,%ymm4"),
        ("vpsraw imm", "vpsraw $4,%ymm5,%ymm6"),
        ("vpsrldq imm", "vpsrldq $3,%ymm1,%ymm8"),
        ("vpslldq imm", "vpslldq $5,%ymm4,%ymm9"),
        // L3::Mulhrs / MulHi / Maddwd / Sad / Alignr
        ("vpmulhrsw", "vpmulhrsw %ymm4,%ymm1,%ymm5"),
        ("vpmulhw", "vpmulhw %ymm5,%ymm4,%ymm6"),
        ("vpmulhuw", "vpmulhuw %ymm6,%ymm1,%ymm8"),
        ("vpmaddwd", "vpmaddwd %ymm4,%ymm5,%ymm9"),
        ("vpsadbw", "vpsadbw %ymm4,%ymm1,%ymm5"),
        ("vpalignr 5", "vpalignr $5,%ymm4,%ymm1,%ymm5"),
        ("vpalignr 21", "vpalignr $21,%ymm5,%ymm4,%ymm6"),
        // L3::Pack / Pshufb / Psign / Phadd
        ("vpacksswb", "vpacksswb %ymm4,%ymm1,%ymm5"),
        ("vpackssdw", "vpackssdw %ymm5,%ymm4,%ymm5"),
        ("vpackuswb", "vpackuswb %ymm4,%ymm1,%ymm1"),
        ("vpackusdw", "vpackusdw 0x40(%rbp),%ymm5,%ymm6"),
        ("vpshufb", "vpshufb %ymm4,%ymm1,%ymm5"),
        ("vpshufb inplace", "vpshufb %ymm5,%ymm4,%ymm4"),
        ("vpsignb", "vpsignb %ymm4,%ymm1,%ymm5"),
        ("vpsignw", "vpsignw %ymm5,%ymm4,%ymm6"),
        ("vpsignd", "vpsignd 0x40(%rbp),%ymm1,%ymm8"),
        ("vphaddw", "vphaddw %ymm4,%ymm1,%ymm5"),
        ("vphaddd", "vphaddd %ymm5,%ymm4,%ymm6"),
        ("vphaddsw", "vphaddsw %ymm6,%ymm1,%ymm8"),
        ("vphsubw", "vphsubw %ymm4,%ymm5,%ymm9"),
        ("vphsubd", "vphsubd %ymm5,%ymm6,%ymm10"),
        ("vphsubsw", "vphsubsw %ymm6,%ymm4,%ymm11"),
        // Zero idioms
        ("zero vpxor", "vpxor %ymm5,%ymm5,%ymm5"),
        ("zero vpsubd", "vpsubd %ymm6,%ymm6,%ymm6"),
        ("zero vpandn", "vpandn %ymm8,%ymm8,%ymm8"),
        // MovX & Lddqu
        ("vmovdqu ld", "vmovdqu 0x40(%rbp),%ymm5"),
        ("vmovdqa ld", "vmovdqa 0x40(%rbp),%ymm6"),
        ("vlddqu ld", "vlddqu 0x43(%rbp),%ymm8"),
        ("vmovdqu st", "vmovdqu %ymm1,0x100(%rbp)"),
        ("vmovdqa reg", "vmovdqa %ymm1,%ymm5"),
        ("vmovdqu xmm", "vmovdqu %xmm1,%xmm5"),
        // Vbcast
        ("vpbroadcastb", "vpbroadcastb %xmm1,%ymm5"),
        ("vpbroadcastw", "vpbroadcastw 0x40(%rbp),%ymm6"),
        ("vpbroadcastd", "vpbroadcastd %xmm4,%ymm8"),
        ("vpbroadcastq", "vpbroadcastq 0x40(%rbp),%ymm9"),
        ("vbroadcasti128", "vbroadcasti128 0x40(%rbp),%ymm10"),
        // Vins128 / Vext128
        ("vinserti128 0", "vinserti128 $0,0x40(%rbp),%ymm1,%ymm5"),
        ("vinserti128 1", "vinserti128 $1,%xmm4,%ymm1,%ymm6"),
        ("vextracti128 reg", "vextracti128 $1,%ymm1,%xmm5"),
        ("vextracti128 mem", "vextracti128 $1,%ymm1,0x120(%rbp)"),
        // Vperm2 / Vperm(8) / Blendv
        ("vperm2i128 reg", "vperm2i128 $0x21,%ymm4,%ymm1,%ymm5"),
        ("vperm2i128 mem", "vperm2i128 $0x30,0x40(%rbp),%ymm1,%ymm6"),
        ("vpermq reg", "vpermq $0x93,%ymm1,%ymm5"),
        ("vpermq mem", "vpermq $0x4e,0x40(%rbp),%ymm6"),
        ("vpblendvb", "vpblendvb %ymm5,%ymm4,%ymm1,%ymm6"),
        ("vblendvps mem", "vblendvps %ymm5,0x40(%rbp),%ymm1,%ymm8"),
        ("vblendvpd", "vblendvpd %ymm5,%ymm4,%ymm1,%ymm9"),
        // Non-VEX keeps_ycache integer forms
        ("int lea", "lea 0x10(%rbp,%rdx,2),%rax"),
        ("int add", "add $7,%r8d"),
        ("int sub", "sub %r9,%r10"),
        ("int mov ld", "mov 0x40(%rbp),%r11"),
        ("int xor", "xor %r8d,%r9d"),
        ("int imul", "imul $13,%r8d,%r10d"),
        ("int shr", "shr $3,%r11d"),
    ];

    let mut rng = Rng(0x17e3_e005);
    for &(name, op) in preserved {
        let snippet = format!("vpmaddubsw %ymm7,%ymm0,%ymm1; {op}; vpmaddubsw %ymm7,%ymm2,%ymm3");
        let code = asm(&snippet);
        let code_ret = asm(&format!("{snippet}; ret"));
        let w_off = code_words(&code_ret, no_wide, false);
        let w_on = code_words(&code_ret, cfg, false);
        assert!(
            w_on.len() + 7 <= w_off.len(),
            "mb_preserves {name} ({op}): expected wide to save >=7 words (no_wide={}, wide={})",
            w_off.len(),
            w_on.len()
        );
        for iter in 0..2 {
            let cpu = rand_cpu(&mut rng);
            let data = rand_data(&mut rng);
            let want = oracle(&code, &data, &cpu, false);
            let got = exec_one(&code, &data, &cpu, Mode::Jit, cfg, false);
            let d = diff_out(&want, &got);
            assert!(d.is_empty(), "mb_preserves {name} iter {iter}:\n{d}");
        }
    }

    // Non-preserved / helper-calling integer op + excluded clobbering forms: must match the
    // interpreter (and NOT reuse clobbered scratch).
    let clobber_or_helper: &[(&str, &str)] = &[
        ("helper shr4+rol1", "shr $4,%r8d; rol $1,%r8d"),
        ("clobber vblendps", "vblendps $0x55,%ymm4,%ymm1,%ymm5"),
        ("clobber vpblendw", "vpblendw $0x03,%ymm4,%ymm1,%ymm5"),
        ("clobber vpmovmskb", "vpmovmskb %ymm1,%r8d"),
        ("clobber vpermd", "vpermd %ymm4,%ymm1,%ymm5"),
        ("overwrite mult", "vpaddb %ymm1,%ymm7,%ymm7"),
    ];
    for &(name, op) in clobber_or_helper {
        let snippet = format!("vpmaddubsw %ymm7,%ymm0,%ymm1; {op}; vpmaddubsw %ymm7,%ymm2,%ymm3");
        let code = asm(&snippet);
        for iter in 0..2 {
            let cpu = rand_cpu(&mut rng);
            let data = rand_data(&mut rng);
            let want = oracle(&code, &data, &cpu, false);
            let got = exec_one(&code, &data, &cpu, Mode::Jit, cfg, false);
            let d = diff_out(&want, &got);
            assert!(d.is_empty(), "mb_clobber {name} iter {iter}:\n{d}");
        }
    }
}
