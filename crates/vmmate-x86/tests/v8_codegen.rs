//! OPT-OCTANE-FLAGS S3 parts 1-3 (`Config::v8_codegen`):
//! - S3.1: `IMUL r32/r64` + `JO`/`JNO` NZCV fusion when both edges are flag-dead;
//! - S3.2: narrow 8-bit `TEST`/`AND` immediate fast paths (encodable logical imms, High8, non-encodable fallback);
//! - S3.3: `TBZ`/`TBNZ` and `CBZ`/`CBNZ` direct branches for elided bit/zero/sign tests;
//! - Carrier stand-down (`Config::nzcv_carrier`) and exact fault-time EFLAGS preservation.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use vmmate_x86::flags::FlagState;
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, a64, fault, smc};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Snap};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

struct StatemapCheckGuard;

impl StatemapCheckGuard {
    fn enable() -> Self {
        jit::set_statemap_check(Some(true));
        Self
    }
}

impl Drop for StatemapCheckGuard {
    fn drop(&mut self) {
        jit::set_statemap_check(None);
    }
}

fn assemble(src: &str) -> testkit::Object {
    testkit::assemble(&format!(
        ".globl _p\n_p:\n{}\n.globl _e\n_e:\n",
        src.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{src}: {e}"))
}

fn bad_page() -> u64 {
    static P: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        // SAFETY: anonymous PROT_NONE page; every access raises a guest page fault.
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

fn map_code(bytes: &[u8]) -> u64 {
    let len = bytes.len().max(0x4000).next_multiple_of(0x4000);
    // SAFETY: fresh RW mapping for snippet translation; leaked so SMC memos stay valid.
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
    assert_ne!(p, libc::MAP_FAILED);
    // SAFETY: `p` is `len` writable bytes and `bytes.len() <= len`.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len()) };
    p as u64
}

fn base_cfg(v8: bool, jcc_sink: bool, carrier: bool) -> Config {
    let mut c = Config::default()
        .with_levers("every,ic,fault_flags,statemap,flags2,flagx,rmw_pend,narrow")
        .expect("levers");
    c.v8_codegen = v8;
    c.jcc_sink = jcc_sink;
    c.nzcv_carrier = carrier;
    c
}

fn oracle_cfg() -> Config {
    Config {
        interp_only: true,
        ..Config::default()
    }
}

fn translate_at(m: u64, cfg: Config) -> (Vec<u32>, u64) {
    smc::enable();
    let _sm = StatemapCheckGuard::enable();
    let e0 = jit::STATEMAP_EAGER.load(Relaxed);
    let eb0 = jit::STATEMAP_EAGER_BLOCKS.load(Relaxed);
    let r0 = jit::STATEMAP_RETRIES.load(Relaxed);
    let j = SharedJit::new(cfg);
    let mut g = j.lock();
    let (w, _region) = jit::test_translate_code(&mut g, m).expect("translation");
    let de = jit::STATEMAP_EAGER.load(Relaxed) - e0;
    let deb = jit::STATEMAP_EAGER_BLOCKS.load(Relaxed) - eb0;
    let dr = jit::STATEMAP_RETRIES.load(Relaxed) - r0;
    assert_eq!(dr, 0, "STATEMAP_RETRIES != 0");
    assert_eq!(deb, 0, "STATEMAP_EAGER_BLOCKS != 0");
    (w, de)
}

fn translate_words(bytes: &[u8], cfg: Config) -> (Vec<u32>, u64) {
    translate_at(map_code(bytes), cfg)
}

fn run_one(src: &str, init: impl FnOnce(&mut Snap), cfg: Config) -> (Exit, Snap, u64) {
    let obj = assemble(src);
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    let w = testkit::window();
    // SAFETY: window is mapped RW and owned while caller holds `testkit::lock()`.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000);
    }
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[10] = bad_page();
    init(&mut s);
    let _sm = (!cfg.interp_only).then(StatemapCheckGuard::enable);
    let mut cpu: Box<CpuState> = Box::new(s.to_cpu(w.code));
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(w.code + code.len() as u64);
    // SAFETY: code/data/stack live in the window, bad_page faults cleanly under guest faults.
    let exit = unsafe { emu.run(&mut cpu) };
    (exit, Snap::from_cpu(&cpu), cpu.rip)
}

fn check_diff(name: &str, src: &str, init: impl Fn(&mut Snap), cfg: Config) {
    let (ei, si, ripi) = run_one(src, &init, oracle_cfg());
    let (ej, sj, ripj) = run_one(src, &init, cfg);
    assert_eq!(ej, ei, "{name}: exit");
    assert_eq!(ripj, ripi, "{name}: rip");
    assert_eq!(sj.gpr, si.gpr, "{name}: gpr");
    let mask = if matches!(ei, Exit::Fault(_)) {
        fl::ARITH
    } else {
        fl::ARITH & !fl::AF
    };
    assert_eq!(
        sj.rflags & mask,
        si.rflags & mask,
        "{name}: rflags {:#x} vs oracle {:#x}",
        sj.rflags,
        si.rflags,
    );
}

fn carrier_forced() -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"))
}

fn v8_forced() -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "v8_codegen"))
}

fn has_tbz(w: &[u32]) -> bool {
    w.iter().any(|&x| x & 0x7e00_0000 == 0x3600_0000)
}

fn has_cbz(w: &[u32]) -> bool {
    // (skip the block entry's safe-point CBNZ at word 1)
    w.iter().skip(2).any(|&x| x & 0x7e00_0000 == 0x3400_0000)
}

/// S3.1: `IMUL r32/r64` + `JO`/`JNO` elides `mul_flags` when both edges are flag-dead, and keeps
/// full `mul_flags` materialisation whenever either edge reads flags or may fault.
#[test]
fn s3_1_imul_jo_fuses_only_when_flags_dead_and_matches_oracle() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let dead_cases = [
        (
            "imul32_jo_dead",
            "imul %ecx, %eax; jo 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
        ),
        (
            "imul64_jno_dead",
            "imul %rcx, %rax; jno 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
        ),
        (
            "imul32_imm_jo_dead",
            "imul $1000, %ecx, %eax; jo 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
        ),
    ];
    for (name, src) in dead_cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, base_cfg(false, false, false));
        let (w_on, de) = translate_words(bytes, base_cfg(true, false, false));
        assert_eq!(de, 0, "{name}: eager retries");
        if !carrier_forced() && !v8_forced() {
            assert!(
                w_on.len() + 10 <= w_off.len(),
                "{name}: expected >=10 fewer words with IMUL+JO fusion (on {} vs off {})",
                w_on.len(),
                w_off.len(),
            );
        }
        for (a, c) in [
            (0u64, 0u64),
            (100, 200),
            (0x7fff_ffff, 2),
            (0x8000_0000, 0xffff_ffff),
            (0x1_0000, 0x1_0000),
            (i64::MAX as u64, 2),
            (i64::MIN as u64, u64::MAX),
            ((-5i64) as u64, 7),
        ] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[0] = a;
                    s.gpr[1] = c;
                },
                base_cfg(true, false, false),
            );
        }
    }

    // Live / faulting edges MUST NOT fuse (exact fault-time EFLAGS including ZF/SF/PF/CF/OF).
    let live_cases = [
        (
            "imul32_jo_taken_faults",
            "imul %ecx, %eax; jo 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop",
        ),
        (
            "imul64_jo_fall_faults",
            "imul %rcx, %rax; jo 1f; mov (%r10), %edx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "imul_mem_load_faults",
            "add %esi, %edi; imul (%r10), %eax; jo 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
        ),
    ];
    for (name, src) in live_cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, base_cfg(false, false, false));
        let (w_on, de) = translate_words(bytes, base_cfg(true, false, false));
        assert_eq!(de, 0, "{name}: eager retries");
        if !carrier_forced() && !v8_forced() && name != "imul_mem_load_faults" {
            assert_eq!(
                w_on.len(),
                w_off.len(),
                "{name}: must not fuse IMUL+JO when an edge can fault",
            );
        }
        for (a, c) in [(100u64, 200u64), (0x7fff_ffff, 2), (i64::MAX as u64, 2)] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[0] = a;
                    s.gpr[1] = c;
                    s.gpr[6] = 17;
                    s.gpr[7] = 0xffff_fff0;
                },
                base_cfg(true, false, false),
            );
        }
    }
}

/// S3.2: narrow 8-bit `TEST`/`AND` immediate fast paths — all single bits 0..7, multi-bit
/// encodable, non-encodable `0x05` fallback, `High8` (`ah`), and `FLAGX` pending Case B.
#[test]
fn s3_2_narrow_test_and_imm_codegen_and_exactness() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    // Case A (elided) into SETcc (not Jcc, so exercises S3.2 directly without S3.3 TBZ):
    for bit in 0u32..8 {
        let imm = 1u8 << bit;
        for cc in ["setz", "setnz", "sets", "setns"] {
            let src = format!("test ${imm:#x}, %al; {cc} %bl; xor %ecx, %ecx; jmp 9f; 9: nop");
            let obj = assemble(&src);
            let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
            let (w_off, _) = translate_words(bytes, base_cfg(false, false, false));
            let (w_on, _) = translate_words(bytes, base_cfg(true, false, false));
            if !carrier_forced() && !v8_forced() && (imm < 0x80 || matches!(cc, "setz" | "setnz")) {
                assert!(
                    w_on.len() < w_off.len(),
                    "test {imm:#x} + {cc}: expected fewer words (on {} vs off {})",
                    w_on.len(),
                    w_off.len(),
                );
            }
            for v in [
                0u64,
                imm as u64,
                0xff,
                0x1234_5600 | (imm as u64),
                0x1234_5600 | (!(imm as u64) & 0xff),
            ] {
                check_diff(
                    &format!("test_al_{imm:#x}_{cc}_{v:#x}"),
                    &src,
                    |s| s.gpr[0] = v,
                    base_cfg(true, false, false),
                );
            }
        }
    }

    // Non-encodable logical imm (`0x05`) must fall back cleanly and match oracle.
    let non_enc = "test $0x05, %al; setz %bl; xor %ecx, %ecx; jmp 9f; 9: nop";
    for v in [0u64, 1, 2, 4, 5, 0xfa, 0xff, 0xdead_be00] {
        check_diff(
            "test_al_0x05",
            non_enc,
            |s| s.gpr[0] = v,
            base_cfg(true, false, false),
        );
    }

    // High8 (`ah`) encodable + non-encodable + bit 7 (`0x80`).
    for imm in [0x01u8, 0x03, 0x05, 0x40, 0x80] {
        for cc in ["setz", "sets"] {
            let src = format!("test ${imm:#x}, %ah; {cc} %bl; xor %ecx, %ecx; jmp 9f; 9: nop");
            let obj = assemble(&src);
            let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
            let (w_off, _) = translate_words(bytes, base_cfg(false, false, false));
            let (w_on, _) = translate_words(bytes, base_cfg(true, false, false));
            if !carrier_forced() && !v8_forced() && imm != 0x05 && (imm < 0x80 || cc == "setz") {
                assert!(
                    w_on.len() < w_off.len(),
                    "test ah, {imm:#x} + {cc}: expected fewer words (on {} vs off {})",
                    w_on.len(),
                    w_off.len(),
                );
            }
            for v in [0u64, (imm as u64) << 8, 0x00ff_00ff, 0x1234_ff56] {
                check_diff(
                    &format!("test_ah_{imm:#x}_{cc}_{v:#x}"),
                    &src,
                    |s| s.gpr[0] = v,
                    base_cfg(true, false, false),
                );
            }
        }
    }

    // `and al, imm8` with live elided flags (encodable `0x03`, non-encodable `0x05`, and bit 7
    // `0x80` with both `setz` and `sets` (`live & fl::SF != 0`)): preserve bits 8..63 & match oracle.
    for imm in [0x01u8, 0x03, 0x05, 0x80] {
        for cc in ["setz", "sets"] {
            let src = format!("and ${imm:#x}, %al; {cc} %bl; xor %ecx, %ecx; jmp 9f; 9: nop");
            let obj = assemble(&src);
            let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
            let (w_off, _) = translate_words(bytes, base_cfg(false, false, false));
            let (w_on, _) = translate_words(bytes, base_cfg(true, false, false));
            if !carrier_forced() && !v8_forced() && imm != 0x05 && (imm < 0x80 || cc == "setz") {
                assert!(
                    w_on.len() < w_off.len(),
                    "and al, {imm:#x} + {cc}: expected fewer words (on {} vs off {})",
                    w_on.len(),
                    w_off.len(),
                );
            }
            for v in [
                0xdead_beef_1234_5600u64,
                0xdead_beef_1234_56ff,
                0xdead_beef_1234_5605,
                0xdead_beef_1234_5680,
            ] {
                check_diff(
                    &format!("and_al_{imm:#x}_{cc}_{v:#x}"),
                    &src,
                    |s| s.gpr[0] = v,
                    base_cfg(true, false, false),
                );
            }
        }
    }

    // Case B (`FLAGX` pending record, `!elide`): `v < 0x80`, `v == 0x80`, and `Operand::Mem`.
    for (name, src, init_mem) in [
        (
            "case_b_test_al_1",
            "test $1, %al; jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop",
            false,
        ),
        (
            "case_b_test_al_0x80",
            "test $0x80, %al; jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop",
            false,
        ),
        (
            "case_b_test_mem_1",
            "mov %al, (%rbx); testb $1, (%rbx); jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop",
            true,
        ),
    ] {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, base_cfg(false, true, false));
        let (w_on, de) = translate_words(bytes, base_cfg(true, true, false));
        assert_eq!(de, 0, "{name}: eager retries");
        if !carrier_forced() && !v8_forced() {
            assert!(
                w_on.len() < w_off.len(),
                "{name}: expected fewer words (on {} vs off {})",
                w_on.len(),
                w_off.len(),
            );
        }
        let _ = init_mem;
        for v in [0u64, 1, 2, 0x80, 0x1234_56fe, 0x1234_56ff] {
            check_diff(name, src, |s| s.gpr[0] = v, base_cfg(true, true, false));
        }
    }
}

/// S3.3: `TBZ`/`TBNZ` and `CBZ`/`CBNZ` direct branches for elided bit/zero/sign tests.
#[test]
fn s3_3_tbz_cbz_direct_branches() {
    let _g = testkit::lock();
    let tbz_cases = [
        (
            "test_al_bit0_jz",
            "test $1, %al; jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "test_al_bit7_jnz",
            "test $0x80, %al; jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "test_ah_bit2_jz",
            "test $4, %ah; jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "test_eax_bit16_jnz",
            "test $0x10000, %eax; jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "test_rax_sign_js",
            "test %rax, %rax; js 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "cmp_eax_0_jns",
            "cmp $0, %eax; jns 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
    ];
    for (name, src) in tbz_cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, base_cfg(false, false, false));
        let (w_on, de) = translate_words(bytes, base_cfg(true, false, false));
        assert_eq!(de, 0, "{name}: eager retries");
        if !carrier_forced() && !v8_forced() {
            assert!(has_tbz(&w_on), "{name}: expected TBZ/TBNZ in {w_on:08x?}");
            assert!(
                w_on.len() < w_off.len(),
                "{name}: expected fewer words (on {} vs off {})",
                w_on.len(),
                w_off.len(),
            );
        }
        for v in [
            0u64,
            1,
            0x80,
            0x400,
            0x1_0000,
            0x8000_0000,
            0x8000_0000_0000_0000,
            u64::MAX,
        ] {
            check_diff(name, src, |s| s.gpr[0] = v, base_cfg(true, false, false));
        }
    }

    let cbz_cases = [
        (
            "test_eax_eax_jz",
            "test %eax, %eax; jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "test_rax_rax_jnz",
            "test %rax, %rax; jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "cmp_eax_0_je",
            "cmp $0, %eax; je 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "cmp_rax_0_jne",
            "cmp $0, %rax; jne 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
    ];
    for (name, src) in cbz_cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, base_cfg(false, false, false));
        let (w_on, de) = translate_words(bytes, base_cfg(true, false, false));
        assert_eq!(de, 0, "{name}: eager retries");
        if !carrier_forced() && !v8_forced() {
            assert!(has_cbz(&w_on), "{name}: expected CBZ/CBNZ in {w_on:08x?}");
            assert!(
                w_on.len() < w_off.len(),
                "{name}: expected fewer words (on {} vs off {})",
                w_on.len(),
                w_off.len(),
            );
        }
        for v in [0u64, 1, 0x1_0000_0000, 0x8000_0000, u64::MAX] {
            check_diff(name, src, |s| s.gpr[0] = v, base_cfg(true, false, false));
        }
    }

    // Self-loop back edge with `test`/`cmp` -> exact loop execution.
    let loop_src = "1: lea -1(%rcx), %rcx; cmp $0, %rcx; jne 1b; xor %edx, %edx";
    check_diff(
        "cbnz_self_loop",
        loop_src,
        |s| s.gpr[1] = 10,
        base_cfg(true, false, false),
    );
}

/// Finding 1 regression: a self-loop whose host body exceeds TBZ's ±32 KiB reach takes the
/// `FusedBr::materialize` fallback (`tst` + `b.ne`) and must target `0` (not `0 + 4`) and match
/// the interpreter over multiple iterations.
#[test]
fn s3_3_large_self_loop_materialize_fallback() {
    let _g = testkit::lock();
    let mut body = String::from("1:\nlea 1(%rdx), %rdx\nshr $1, %rax\n");
    for _ in 0..2200 {
        body.push_str("movabs $0x123456789abcdef0, %r8\n");
    }
    body.push_str("test $1, %al\njnz 1b\nxor %ecx, %ecx\n");
    let obj = assemble(&body);
    let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
    let mut cfg = base_cfg(true, false, false);
    cfg.max_block_insts = 3000;
    let (w_on, de) = translate_words(bytes, cfg);
    assert_eq!(de, 0, "large self-loop: eager retries");
    assert!(
        w_on.len() * 4 > 32768,
        "expected >32 KiB host code to exceed TBZ reach, got {} bytes",
        w_on.len() * 4
    );
    if !carrier_forced() {
        assert!(
            !has_tbz(&w_on),
            "expected materialize fallback (no TBZ) when loop body exceeds 32 KiB"
        );
        // Find the backward B.ne word (`cond == 1`) emitted after `tst` and verify its exact target.
        let (idx, word) = w_on
            .iter()
            .copied()
            .enumerate()
            .find(|&(_, x)| x & 0xff00_001f == 0x5400_0001)
            .expect("expected materialized B.ne");
        let imm19 = (((word >> 5) & 0x7ffff) << 13) as i32 >> 13;
        let target = (idx as i64 + imm19 as i64) * 4;
        assert_eq!(
            target, 0,
            "materialized B.ne at word {idx} targeted byte {target} instead of 0 (stale `from`)"
        );
    }
    check_diff(
        "large_self_loop_materialize",
        &body,
        |s| {
            s.gpr[0] = 0b1111;
            s.gpr[2] = 0;
        },
        cfg,
    );
}

/// Finding 2 + 4a regression: real `p.names(FOP)` (`add %esi, %edi; add %eax, (%rbx)` storing
/// `8` = SAR size 0 in `FOP`) across S3.2 Case A, S3.2 Case B (GPR & Mem), and S3.3 fusion:
/// `FOP` is reset to `MATERIALIZED` so a dead exit safe point never panics in `FlagState::rflags()`.
#[test]
fn s3_2_case_b_rmw_pend_fop_reset() {
    static SEEN_FLAGS: Mutex<Option<FlagState>> = Mutex::new(None);
    static SEEN_HITS: AtomicU64 = AtomicU64::new(0);
    extern "C" fn capture_flags(cpu: *mut CpuState) -> u64 {
        // SAFETY: `cpu` is the running thread's `CpuState` at the block-entry safe point.
        unsafe {
            *SEEN_FLAGS.lock().unwrap_or_else(|e| e.into_inner()) = Some((*cpu).flags);
            SEEN_HITS.fetch_add(1, SeqCst);
            (*cpu).set_pending_byte(0, 0);
        }
        0
    }
    struct SafePointGuard;
    impl Drop for SafePointGuard {
        fn drop(&mut self) {
            jit::SAFE_POINT.store(0, SeqCst);
        }
    }

    fault::install_guest_faults();
    smc::enable();
    let _g = testkit::lock();
    let _sp = SafePointGuard;
    jit::SAFE_POINT.store(capture_flags as *const () as usize, SeqCst);

    let cfg = base_cfg(true, true, false);
    let w = testkit::window();
    let cases = [
        (
            "s3_2_case_b_gpr",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; test $1, %al; \
             movb $1, (%r11); jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; \
             1: mov (%r10), %edx; 9: nop",
        ),
        (
            "s3_2_case_b_mem",
            "add %esi, %edi; add %eax, (%rbx); testb $1, (%rbx); \
             movb $1, (%r11); jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; \
             1: mov (%r10), %edx; 9: nop",
        ),
        (
            "s3_2_case_a_setz",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; movb $1, (%r11); \
             test $1, %al; setz %dl; jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; \
             1: xor %edx, %edx; 9: nop",
        ),
        (
            "s3_3_fused_tbz",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; movb $1, (%r11); \
             test $1, %al; jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "s3_2_case_b_two_step_gpr",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; add %eax, %edx; \
             mov (%rbx), %r9d; test $1, %al; movb $1, (%r11); jnz 1f; xor %ecx, %ecx; jmp 9f; \
             .skip 64; 1: mov (%r10), %edx; 9: nop",
        ),
        (
            "s3_2_case_a_two_step_setz",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; add %eax, %edx; \
             mov (%rbx), %r9d; movb $1, (%r11); test $1, %al; setz %dl; jnz 1f; \
             xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "s3_3_fused_tbz_two_step",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; add %eax, %edx; \
             mov (%rbx), %r9d; movb $1, (%r11); test $1, %al; jnz 1f; xor %ecx, %ecx; jmp 9f; \
             .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
        (
            "s3_1_imul_jo_two_step_rmw_pend",
            "add %esi, %edi; add %eax, (%rbx); movb $1, (%r11); xor %r8d, %r8d; \
             imul %ecx, %eax; jo 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: xor %r9d, %r9d; 9: nop",
        ),
    ];
    let mut errs = Vec::new();
    for (name, src) in cases {
        let obj = assemble(src);
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let m = map_code(code);
        let (_, de) = translate_at(m, cfg);
        assert_eq!(de, 0, "{name}: eager retries");
        if carrier_forced() && jit::has_flagm() {
            // V8_CODEGEN stands down under the carrier; main's dead-exit FOP is then the base's.
            continue;
        }
        *SEEN_FLAGS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        SEEN_HITS.store(0, SeqCst);
        // SAFETY: `w.data` is RW and owned under `testkit::lock()`.
        unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000) };
        let j = SharedJit::new(cfg);
        j.lock().add_exit(m + code.len() as u64);
        let mut th = JitThread::new(j);
        let mut s = Snap {
            rflags: 0x202,
            mxcsr: 0x1f80,
            ..Snap::default()
        };
        s.gpr[0] = 8;
        s.gpr[3] = w.data;
        s.gpr[4] = w.data + 0x8000;
        s.gpr[6] = 3;
        s.gpr[7] = 5;
        s.gpr[10] = bad_page();
        let mut cpu: Box<CpuState> = Box::new(s.to_cpu(m));
        cpu.gpr[11] = (&raw mut cpu.pending) as u64;
        // SAFETY: code lies in `m`, data/stack in `w`, `R11` points at `cpu.pending`.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Boundary(m + code.len() as u64), "{name}: exit");
        assert!(
            SEEN_HITS.load(SeqCst) > 0,
            "{name}: safe point did not fire"
        );
        let saved = SEEN_FLAGS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expect("captured flags");
        // Must not panic in `FlagState::rflags()` (`SAR`/`sign_bit(0)` on garbage FOP = 8).
        if std::panic::catch_unwind(|| saved.rflags()).is_err() {
            errs.push(format!(
                "{name}: FlagState::rflags() panicked on FOP={:#x}",
                saved.op
            ));
            continue;
        }
        if saved.op != 0 {
            errs.push(format!(
                "{name}: expected MATERIALIZED (0) in FOP at dead exit, got {:#x}",
                saved.op
            ));
        }
    }
    assert!(errs.is_empty(), "FOP failures:\n{}", errs.join("\n"));
    // Taken faulting edge (`eax = 9`, `9 & 1 == 1`) must match oracle EFLAGS exactly.
    let src_nof = "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; test $1, %al; jnz 1f; \
                   xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop";
    check_diff(
        "s3_2_case_b_rmw_fop_taken_fault",
        src_nof,
        |s| {
            s.gpr[0] = 9;
            s.gpr[6] = 3;
            s.gpr[7] = 5;
        },
        cfg,
    );
}

/// 4c coverage: S3.3 Mem operand (normal & faulting after pending add), S3.3 `!at_end` superblock
/// (`Config::fallsb`), and S3.1 `IMUL + SETO` / `IMUL + CMOVO`.
#[test]
fn s3_additional_mem_fallsb_and_imul_consumers() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    // S3.3 Mem operand (normal): `testb $1, (%rbx); jz 1f` -> TBZ emitted & matches oracle.
    let mem_ok = "mov %al, (%rbx); testb $1, (%rbx); jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop";
    let obj = assemble(mem_ok);
    let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
    let (w_on, de) = translate_words(bytes, base_cfg(true, false, false));
    assert_eq!(de, 0, "s3_3_mem_ok: eager retries");
    if !carrier_forced() {
        assert!(has_tbz(&w_on), "s3_3_mem_ok: expected TBZ in {w_on:08x?}");
    }
    for v in [0u64, 1, 2, 3, 0xff] {
        check_diff(
            "s3_3_mem_ok",
            mem_ok,
            |s| s.gpr[0] = v,
            base_cfg(true, false, false),
        );
    }

    // S3.3 Mem operand faulting after pending `add`: exact fault-time EFLAGS of `add`.
    let mem_fault = "add %esi, %edi; testb $1, (%r10); jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop";
    for (rdi, rsi) in [(0u64, 0u64), (0xffff_ffff, 1), (0x7fff_ffff, 1), (3, 5)] {
        check_diff(
            "s3_3_mem_fault_after_add",
            mem_fault,
            |s| {
                s.gpr[6] = rsi;
                s.gpr[7] = rdi;
            },
            base_cfg(true, false, false),
        );
    }

    // S3.3 `!at_end` superblock (`Config::fallsb` with `fallsb_churn: false`): TBZ inside superblock.
    let sb_src = "test $1, %al; jz 1f; add $1, %edx; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %ecx, %ecx; 9: nop";
    let mut sb_cfg = base_cfg(true, false, false);
    sb_cfg.fallsb = true;
    sb_cfg.fallsb_churn = false;
    let obj = assemble(sb_src);
    let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
    let (w_sb, de) = translate_words(bytes, sb_cfg);
    assert_eq!(de, 0, "s3_3_fallsb: eager retries");
    if !carrier_forced() {
        assert!(
            has_tbz(&w_sb),
            "s3_3_fallsb: expected TBZ in superblock {w_sb:08x?}"
        );
    }
    for v in [0u64, 1, 2, 0xff] {
        check_diff("s3_3_fallsb", sb_src, |s| s.gpr[0] = v, sb_cfg);
    }

    // S3.1 `IMUL` + `SETO`/`CMOVO` (32-bit and 64-bit, dead flags after).
    for (name, src) in [
        (
            "imul32_seto",
            "imul %ecx, %eax; seto %bl; xor %edx, %edx; jmp 9f; 9: nop",
        ),
        (
            "imul64_setno",
            "imul %rcx, %rax; setno %bl; xor %edx, %edx; jmp 9f; 9: nop",
        ),
        (
            "imul32_cmovo",
            "imul %ecx, %eax; cmovo %esi, %edx; xor %r8d, %r8d; jmp 9f; 9: nop",
        ),
        (
            "imul64_cmovno",
            "imul %rcx, %rax; cmovno %rsi, %rdx; xor %r8d, %r8d; jmp 9f; 9: nop",
        ),
    ] {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, base_cfg(false, false, false));
        let (w_on, de) = translate_words(bytes, base_cfg(true, false, false));
        assert_eq!(de, 0, "{name}: eager retries");
        if !carrier_forced() && !v8_forced() {
            assert!(
                w_on.len() + 10 <= w_off.len(),
                "{name}: expected >=10 fewer words (on {} vs off {})",
                w_on.len(),
                w_off.len(),
            );
        }
        for (a, c) in [
            (100u64, 200u64),
            (0x7fff_ffff, 2),
            (i64::MAX as u64, 2),
            (0, 5),
        ] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[0] = a;
                    s.gpr[1] = c;
                    s.gpr[2] = 0x1111;
                    s.gpr[6] = 0x2222;
                },
                base_cfg(true, false, false),
            );
        }
    }
}

/// Finding 3 regression: under `VMMATE_X86_HELPER_OPS=Setcc` + `interp_only: true`, `Op::Imul`
/// must not elide `mul_flags` because the helper `Setcc` reads `CpuState.flags.of()`.
#[test]
fn s3_1_imul_seto_under_helper_ops() {
    if std::env::var_os("VMMATE_S3_HELPER_CHILD").is_some() {
        let _g = testkit::lock();
        let src = "xor %eax, %eax; mov $0x7fffffff, %eax; mov $2, %ecx; \
                   imul %ecx, %eax; seto %bl; xor %edx, %edx; jmp 9f; 9: nop";
        let mut cfg = base_cfg(true, false, false);
        cfg.interp_only = true;
        let (ei, si, ripi) = run_one(src, |_| {}, oracle_cfg());
        let (ej, sj, ripj) = run_one(src, |_| {}, cfg);
        assert_eq!(ej, ei, "helper_ops exit");
        assert_eq!(ripj, ripi, "helper_ops rip");
        assert_eq!(sj.gpr[3] & 0xff, 1, "expected seto %bl == 1 on overflow");
        assert_eq!(sj.gpr, si.gpr, "helper_ops gpr");
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let st = std::process::Command::new(exe)
        .arg("--exact")
        .arg("s3_1_imul_seto_under_helper_ops")
        .env("VMMATE_S3_HELPER_CHILD", "1")
        .env("VMMATE_X86_HELPER_OPS", "Setcc")
        .status()
        .expect("spawn child");
    assert!(st.success(), "helper_ops child failed");
}

/// Correction 3: verify AArch64 CBZ/CBNZ/TBZ/TBNZ encodings against clang and range checks.
#[test]
fn a64_cbz_tbz_encodings_and_reach() {
    type EmitCase = (&'static str, fn(&mut a64::Asm));
    let cases: [EmitCase; 8] = [
        ("cbz w1, #16", |a| {
            let p = a.cbz_fwd(false, false, 1);
            a.fix_cbz(p, p + 16);
        }),
        ("cbnz x2, #16", |a| {
            let p = a.cbz_fwd(true, true, 2);
            a.fix_cbz(p, p + 16);
        }),
        ("cbnz x2, #-16", |a| a.cbz(true, true, 2, 16, 0)),
        ("tbz w1, #0, #16", |a| {
            let p = a.tbz_fwd(false, 1, 0);
            a.fix_tbz(p, p + 16);
        }),
        ("tbnz w3, #7, #16", |a| {
            let p = a.tbz_fwd(true, 3, 7);
            a.fix_tbz(p, p + 16);
        }),
        ("tbz x4, #32, #16", |a| {
            let p = a.tbz_fwd(false, 4, 32);
            a.fix_tbz(p, p + 16);
        }),
        ("tbnz x5, #63, #16", |a| {
            let p = a.tbz_fwd(true, 5, 63);
            a.fix_tbz(p, p + 16);
        }),
        ("tbz w6, #3, #-16", |a| a.tbz(false, 6, 3, 16, 0)),
    ];
    let src: String = cases.iter().map(|(t, _)| format!("{t}\n")).collect();
    let obj = testkit::assemble_arch(&src, "arm64").expect("clang arm64");
    for (k, (text, emit)) in cases.iter().enumerate() {
        let mut a = a64::Asm::new();
        emit(&mut a);
        assert_eq!(a.code.len(), 1, "{text}");
        let want = u32::from_le_bytes(obj.text[k * 4..k * 4 + 4].try_into().unwrap());
        assert_eq!(
            a.code[0], want,
            "{text}: ours {:#010x} clang {want:#010x}",
            a.code[0]
        );
    }
    assert!(a64::tbz_reaches(0, (1 << 15) - 4));
    assert!(!a64::tbz_reaches(0, 1 << 15));
    assert!(a64::cbz_reaches(0, (1 << 20) - 4));
    assert!(!a64::cbz_reaches(0, 1 << 20));
    // Out-of-reach TBZ and CBZ set `lost_reach` under `soft_reach`.
    let mut a = a64::Asm::new();
    a.soft_reach = Some(1 << 18);
    let p = a.tbz_fwd(false, 1, 0);
    a.fix_tbz(p, p + (1 << 15));
    assert!(a.lost_reach, "TBZ at +32 KiB must flag lost_reach");
    let mut b = a64::Asm::new();
    b.soft_reach = Some(1 << 18);
    let q = b.cbz_fwd(true, false, 1);
    b.fix_cbz(q, q + (1 << 20));
    assert!(b.lost_reach, "CBZ at +1 MiB must flag lost_reach");
}

/// Correction 4: `v8_codegen` stands down word-for-word under `Config::nzcv_carrier` (when
/// the host has FEAT_FlagM so the carrier is active).
#[test]
fn v8_codegen_stands_down_under_carrier() {
    if !jit::has_flagm() {
        return;
    }
    let _g = testkit::lock();
    let samples = [
        "imul %ecx, %eax; jo 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
        "test $1, %al; setz %bl; xor %ecx, %ecx; jmp 9f; 9: nop",
        "test $1, %al; jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        "cmp $0, %rax; je 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
    ];
    for src in samples {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let m = map_code(bytes);
        let (w_off, _) = translate_at(m, base_cfg(false, false, true));
        let (w_on, _) = translate_at(m, base_cfg(true, false, true));
        assert_eq!(
            w_on, w_off,
            "v8_codegen changed words under nzcv_carrier for: {src}"
        );
    }
}

/// Correction 4: `VMMATE_X86_LEVERS_FORCE=nzcv_carrier` makes `v8_codegen: true` stand down
/// word-for-word to `v8_codegen: false` (on FlagM hosts where the carrier is active).
#[test]
fn v8_codegen_stands_down_under_env_forced_carrier() {
    if !jit::has_flagm() {
        return;
    }
    if std::env::var_os("VMMATE_S3_CARRIER_CHILD").is_some() {
        let _g = testkit::lock();
        let src =
            "test $1, %al; jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop";
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let m = map_code(bytes);
        let (w_off, _) = translate_at(m, base_cfg(false, false, false));
        let (w_on, _) = translate_at(m, base_cfg(true, false, false));
        assert_eq!(
            w_on, w_off,
            "v8_codegen changed words under VMMATE_X86_LEVERS_FORCE=nzcv_carrier"
        );
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let st = std::process::Command::new(exe)
        .arg("--exact")
        .arg("v8_codegen_stands_down_under_env_forced_carrier")
        .env("VMMATE_S3_CARRIER_CHILD", "1")
        .env("VMMATE_X86_LEVERS_FORCE", "nzcv_carrier")
        .status()
        .expect("spawn child");
    assert!(st.success(), "env-forced carrier child failed");
}

/// Regression: same `rmw_pend` `FOP = 8` multi-step dead-exit
/// coverage with `v8_codegen = false, jcc_sink = false`, under both `carrier = false` and `true`.
#[test]
fn s3_2_case_b_rmw_pend_fop_reset_c1_default() {
    static SEEN_FLAGS: Mutex<Option<FlagState>> = Mutex::new(None);
    static SEEN_HITS: AtomicU64 = AtomicU64::new(0);
    extern "C" fn capture_flags(cpu: *mut CpuState) -> u64 {
        // SAFETY: `cpu` is the running thread's `CpuState` at the block-entry safe point.
        unsafe {
            *SEEN_FLAGS.lock().unwrap_or_else(|e| e.into_inner()) = Some((*cpu).flags);
            SEEN_HITS.fetch_add(1, SeqCst);
            (*cpu).set_pending_byte(0, 0);
        }
        0
    }
    struct SafePointGuard;
    impl Drop for SafePointGuard {
        fn drop(&mut self) {
            jit::SAFE_POINT.store(0, SeqCst);
        }
    }

    fault::install_guest_faults();
    smc::enable();
    let _g = testkit::lock();
    let _sp = SafePointGuard;
    jit::SAFE_POINT.store(capture_flags as *const () as usize, SeqCst);

    let w = testkit::window();
    let cases = [
        (
            "s3_2_case_b_gpr",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; test $1, %al; \
             movb $1, (%r11); jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; \
             1: mov (%r10), %edx; 9: nop",
        ),
        (
            "s3_2_case_b_mem",
            "add %esi, %edi; add %eax, (%rbx); testb $1, (%rbx); \
             movb $1, (%r11); jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; \
             1: mov (%r10), %edx; 9: nop",
        ),
        (
            "s3_2_case_a_setz",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; movb $1, (%r11); \
             test $1, %al; setz %dl; jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; \
             1: xor %edx, %edx; 9: nop",
        ),
        (
            "s3_3_fused_tbz",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; movb $1, (%r11); \
             test $1, %al; jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
        ),
    ];
    for carrier in [false, true] {
        let cfg = base_cfg(false, false, carrier);
        for (name, src) in cases {
            let obj = assemble(src);
            let code = &obj.text[obj.sym("p")..obj.sym("e")];
            let m = map_code(code);
            let (_, de) = translate_at(m, cfg);
            assert_eq!(de, 0, "{name} [carrier={carrier}]: eager retries");
            *SEEN_FLAGS.lock().unwrap_or_else(|e| e.into_inner()) = None;
            SEEN_HITS.store(0, SeqCst);
            // SAFETY: `w.data` is RW and owned under `testkit::lock()`.
            unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000) };
            let j = SharedJit::new(cfg);
            j.lock().add_exit(m + code.len() as u64);
            let mut th = JitThread::new(j);
            let mut s = Snap {
                rflags: 0x202,
                mxcsr: 0x1f80,
                ..Snap::default()
            };
            s.gpr[0] = 8;
            s.gpr[3] = w.data;
            s.gpr[4] = w.data + 0x8000;
            s.gpr[6] = 3;
            s.gpr[7] = 5;
            s.gpr[10] = bad_page();
            let mut cpu: Box<CpuState> = Box::new(s.to_cpu(m));
            cpu.gpr[11] = (&raw mut cpu.pending) as u64;
            // SAFETY: code lies in `m`, data/stack in `w`, `R11` points at `cpu.pending`.
            let e = unsafe { th.run(&mut cpu) };
            assert_eq!(
                e,
                Exit::Boundary(m + code.len() as u64),
                "{name} [carrier={carrier}]: exit"
            );
            assert!(
                SEEN_HITS.load(SeqCst) > 0,
                "{name} [carrier={carrier}]: safe point did not fire"
            );
            let saved = SEEN_FLAGS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .expect("captured flags");
            let _ = saved.rflags();
            assert_eq!(
                saved.op, 0,
                "{name} [carrier={carrier}]: expected MATERIALIZED (0) in FOP at dead exit, got {:#x}",
                saved.op
            );
        }
        let src_nof = "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; test $1, %al; jnz 1f; \
                       xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop";
        check_diff(
            &format!("s3_2_case_b_rmw_fop_taken_fault_c1[carrier={carrier}]"),
            src_nof,
            |s| {
                s.gpr[0] = 9;
                s.gpr[6] = 3;
                s.gpr[7] = 5;
            },
            cfg,
        );
    }
}
