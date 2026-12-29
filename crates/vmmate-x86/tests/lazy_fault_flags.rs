//! Block S-2 (`Config::lazy_fault_flags`):
//! - Lazy `IMUL` (`FlagsAt::Imul`), immediate shifts (`SHL`/`SHR`/`SAR`), intra-block `mov`
//!   copy-alias (`gpr_alias`), and `TEST`/`CMP`-with-immediate (`FlagsAt::TestImm`, `cmp x, 0`,
//!   `test r, r`) under `fault_flags` + `statemap` + `flags2`.
//! - Exact fault-time `RFLAGS`, zero `STATEMAP_EAGER` / `STATEMAP_RETRIES`, untorn
//!   suspend contract (`f2_drop` / `f2_replace_drop` across all N-1 ALU & `Inc`/`Dec` site classes
//!   and N-2 dead self-loops with `xlate_jcc` off and on), carrier stand-down, and switch-off /
//!   canonical word-for-word identity.

use std::collections::BTreeSet;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use vmmate_x86::flags;
use vmmate_x86::jit::{self, Config, SAFE_POINT, SharedJit, fault, smc};
use vmmate_x86::state::{fl, off};
use vmmate_x86::testkit::{self, Snap, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Mode, interp};

struct StatemapCheckGuard;

impl StatemapCheckGuard {
    fn enable() -> Self {
        jit::set_statemap_check(Some(true));
        Self
    }

    fn set(on: bool) -> Self {
        jit::set_statemap_check(Some(on));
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

fn s2_cfg(lazy: bool, jcc_sink: bool, v8: bool, carrier: bool) -> Config {
    let mut c = Config::default()
        .with_levers("every,ic,fault_flags,statemap,flags2,flagx,rmw_pend,narrow")
        .expect("levers");
    c.jcc_sink = jcc_sink;
    c.v8_codegen = v8;
    c.lazy_fault_flags = lazy;
    c.nzcv_carrier = carrier;
    c
}

fn oracle_cfg() -> Config {
    Config {
        interp_only: true,
        ..Config::default()
    }
}

fn forced_lever(name: &str) -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE").is_ok_and(|v| v.split(',').any(|l| l.trim() == name))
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
        fl::ARITH | fl::DF
    } else {
        (fl::ARITH & !fl::AF) | fl::DF
    };
    assert_eq!(
        sj.rflags & mask,
        si.rflags & mask,
        "{name}: rflags {:#x} vs oracle {:#x} (mask {mask:#x})",
        sj.rflags,
        si.rflags,
    );
}

/// Does `w` contain a 64-bit unsigned-offset `LDR`/`STR` referencing `[X28, #off::RFLAGS]`?
fn is_rflags_mem(x: u32) -> bool {
    let is_ldst64 = x & 0xff80_0000 == 0xf900_0000;
    let rn = (x >> 5) & 31;
    let imm12 = (x >> 10) & 0xfff;
    is_ldst64 && rn == 28 && imm12 * 8 == off::RFLAGS
}

fn has_rflags_mem(w: &[u32]) -> bool {
    w.iter().copied().any(is_rflags_mem)
}

fn has_tbz(w: &[u32]) -> bool {
    w.iter().any(|&x| x & 0x7e00_0000 == 0x3600_0000)
}

fn has_cbz(w: &[u32]) -> bool {
    // Skip block-entry safe-point CBNZ at word 1.
    w.iter().skip(2).any(|&x| x & 0x7e00_0000 == 0x3400_0000)
}

fn is_bcond(x: u32) -> bool {
    x & 0xff00_0010 == 0x5400_0000 && (x & 0xf) != 0xf
}

// ---------------------------------------------------------------------------
// Suspend safe-point oracle (modeled on f2_exit_suspend.rs)
// ---------------------------------------------------------------------------

const ARITH: u64 = fl::CF | fl::PF | fl::AF | fl::ZF | fl::SF | fl::OF;

static SUSPEND_HITS: AtomicU64 = AtomicU64::new(0);
static SUSPEND_RIP: AtomicU64 = AtomicU64::new(0);
static SUSPEND_RFLAGS: AtomicU64 = AtomicU64::new(0);
static SUSPEND_FOP: AtomicU64 = AtomicU64::new(u64::MAX);

extern "C" fn s2_safe_point(cpu: *mut CpuState) -> u64 {
    // SAFETY: called by the run loop with the running thread's state.
    unsafe {
        (*cpu).set_pending_byte(0, 0);
        SUSPEND_RIP.store((*cpu).rip, SeqCst);
        SUSPEND_FOP.store((*cpu).flags.op, SeqCst);
        SUSPEND_RFLAGS.store((*cpu).rflags(), SeqCst);
    }
    SUSPEND_HITS.fetch_add(1, SeqCst);
    0
}

fn setup_suspend_window(code: &[u8]) -> Window {
    let w = testkit::window();
    // SAFETY: caller holds `testkit::lock()`.
    unsafe {
        libc::mprotect(
            w.code as *mut libc::c_void,
            testkit::CODE_REGION,
            libc::PROT_READ | libc::PROT_WRITE,
        );
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000);
        ((w.data + 0x100) as *mut u64).write(0x0102_0304_0506_0701);
        ((w.data + 0x200) as *mut u64).write(0x1111_2222_3333_4444);
    }
    w
}

fn init_suspend_cpu(w: &Window, cpu: &mut CpuState) {
    cpu.rip = w.code;
    cpu.gpr[0] = 0x8000_0001;
    cpu.gpr[1] = 0x0000_0007;
    cpu.gpr[2] = 0x7fff_fff3;
    cpu.gpr[3] = w.data + 0x200;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.gpr[6] = w.data + 0x100;
    cpu.gpr[7] = 0x1234_5678;
    cpu.gpr[9] = 4;
    cpu.gpr[11] = 0x0000_0005;
    cpu.gpr[12] = 0x1234_5678;
    cpu.gpr[13] = &raw mut cpu.pending as u64;
    cpu.gpr[14] = 0x0000_0003;
    cpu.gpr[15] = 0x8000_0003;
    cpu.set_rflags(0x202);
}

fn collect_producers(code: &[u8]) -> BTreeSet<u64> {
    let w = setup_suspend_window(code);
    let mut cpu = Box::new(CpuState::new());
    init_suspend_cpu(&w, &mut cpu);
    let end = w.code + code.len() as u64;
    let mut seen = BTreeSet::from([cpu.rflags() & ARITH]);
    while cpu.rip != end {
        // SAFETY: window memory and cpu.pending are valid.
        unsafe { interp::step(&mut cpu) }.expect("interpreter step");
        seen.insert(cpu.rflags() & ARITH);
    }
    seen
}

/// Runs `src` (which sets `(%r13)` = `cpu.pending[0]` on its last iteration) and verifies:
/// 1. `STATEMAP_EAGER == 0` & `STATEMAP_RETRIES == 0`
/// 2. At the suspend safe point, `cpu.flags.op == flags::MATERIALIZED` (never torn!)
///    when `require_materialized` is true, and `cpu.rflags() & ARITH` is a valid producer's.
fn check_suspend_untorn(tag: &str, src: &str, cfg: Config, require_materialized: bool) {
    let obj = assemble(src);
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    let valid = collect_producers(code);
    let prev = SAFE_POINT.swap(s2_safe_point as *const () as usize, SeqCst);
    // `statemap::check` runs unconditionally on every translated block; `StatemapCheckGuard`
    // additionally runs the `statemap_shadow` (flags2=false) pass which expects `xlate_jcc=true`.
    let _sm = StatemapCheckGuard::set(cfg.xlate_jcc);
    let e0 = jit::STATEMAP_EAGER.load(Relaxed);
    let r0 = jit::STATEMAP_RETRIES.load(Relaxed);

    let w = setup_suspend_window(code);
    let mut cpu = Box::new(CpuState::new());
    init_suspend_cpu(&w, &mut cpu);
    SUSPEND_HITS.store(0, SeqCst);
    SUSPEND_FOP.store(u64::MAX, SeqCst);
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    // SAFETY: window memory and cpu.pending are valid.
    let ex = unsafe { emu.run(&mut cpu) };
    SAFE_POINT.store(prev, SeqCst);

    let de = jit::STATEMAP_EAGER.load(Relaxed) - e0;
    let dr = jit::STATEMAP_RETRIES.load(Relaxed) - r0;
    assert_eq!(ex, Exit::Boundary(end), "{tag}: exit");
    assert_eq!(de, 0, "{tag}: STATEMAP_EAGER != 0");
    assert_eq!(dr, 0, "{tag}: STATEMAP_RETRIES != 0");
    assert_eq!(SUSPEND_HITS.load(SeqCst), 1, "{tag}: expected 1 suspend");
    let fop = SUSPEND_FOP.load(SeqCst);
    if require_materialized && !cfg.nzcv_carrier && !forced_lever("nzcv_carrier") {
        assert_eq!(
            fop,
            flags::MATERIALIZED,
            "{tag}: expected MATERIALIZED FOP at suspend, got {fop:#x}"
        );
    }
    let got = SUSPEND_RFLAGS.load(SeqCst) & ARITH;
    assert!(
        valid.contains(&got),
        "{tag}: suspend RFLAGS {got:#x} at +{:#x} is not any producer's {valid:x?}",
        SUSPEND_RIP.load(SeqCst) - w.code
    );
}

// ---------------------------------------------------------------------------
// §5.1 Test #1: Aliased IMUL emits single `mul` (0 rflags mem ops) & exact fault flags
// ---------------------------------------------------------------------------

#[test]
fn imul_aliased_emits_single_mul_and_exact_fault_flags() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    for (name, src) in [
        (
            "imul32_aliased",
            "mov %edi, %r15d; imul %esi, %r15d; cmp (%r10), %edx",
        ),
        (
            "imul64_aliased",
            "mov %rdi, %r15; imul %rsi, %r15; cmp (%r10), %rdx",
        ),
    ] {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, s2_cfg(false, true, true, false));
        let (w_on, de) = translate_words(bytes, s2_cfg(true, true, true, false));
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        if !forced_lever("nzcv_carrier") {
            assert!(
                !has_rflags_mem(&w_on),
                "{name}: expected 0 CpuState::rflags memory ops with lazy_fault_flags"
            );
            if !forced_lever("lazy_fault_flags") {
                assert!(
                    w_on.len() + 18 <= w_off.len(),
                    "{name}: expected >=18 fewer words with lazy IMUL (on {} vs off {})",
                    w_on.len(),
                    w_off.len(),
                );
            }
        }
        for (a, b, df) in [
            (0u64, 5u64, false),
            (7, 6, false),
            (0x7fff_ffff, 2, false),
            (0x8000_0000, 0xffff_ffff, true),
            ((-5i64) as u64, 3, true),
            (i64::MAX as u64, 2, false),
            (i64::MIN as u64, u64::MAX, true),
            (0x0001_0000_0003, 0x0002_0000_0005, false),
        ] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[7] = a;
                    s.gpr[6] = b;
                    if df {
                        s.rflags |= fl::DF;
                    }
                },
                s2_cfg(true, true, true, false),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// §5.1 Test #2: Unaliased, self-multiply, 3-op imm, and mem-src IMUL
// ---------------------------------------------------------------------------

#[test]
fn imul_unaliased_and_3op_imm_and_mem_src_exact_fault_flags() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let cases = [
        ("imul32_unaliased", "imul %esi, %r15d; mov (%r10), %eax"),
        ("imul64_unaliased", "imul %rsi, %r15; mov (%r10), %rax"),
        ("imul32_self", "imul %r15d, %r15d; mov (%r10), %eax"),
        (
            "imul32_3op_diff",
            "imul $12345, %esi, %r15d; mov (%r10), %eax",
        ),
        (
            "imul64_3op_same",
            "imul $-777, %r15, %r15; mov (%r10), %rax",
        ),
        (
            "imul32_mem_ok_then_fault",
            "mov %esi, (%rbx); imul (%rbx), %r15d; mov (%r10), %eax",
        ),
        (
            "imul32_3op_mem_ok_then_fault",
            "mov %esi, (%rbx); imul $99999, (%rbx), %r15d; mov (%r10), %eax",
        ),
        (
            "imul32_mem_load_faults",
            "add %ecx, %edx; imul (%r10), %r15d; mov (%rbx), %eax",
        ),
    ];

    for (name, src) in cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, s2_cfg(false, true, true, false));
        let (w_on, de) = translate_words(bytes, s2_cfg(true, true, true, false));
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        if !forced_lever("nzcv_carrier") {
            assert!(
                !has_rflags_mem(&w_on),
                "{name}: expected 0 rflags mem ops with lazy_fault_flags"
            );
            if !forced_lever("lazy_fault_flags") {
                assert!(
                    w_on.len() + 15 <= w_off.len(),
                    "{name}: expected >=15 fewer words (on {} vs off {})",
                    w_on.len(),
                    w_off.len(),
                );
            }
        }
        for (a, b) in [
            (0u64, 0u64),
            (13, 17),
            (0x7fff_ffff, 2),
            (0x8000_0000, 0xffff_ffff),
            (i64::MAX as u64, 2),
            ((-11i64) as u64, 19),
        ] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[15] = a;
                    s.gpr[6] = b;
                    s.gpr[1] = 0x7fff_ffff;
                    s.gpr[2] = 0x10;
                },
                s2_cfg(true, true, true, false),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// §5.1 Test #3: IMUL+JO with live taken edge + BOTH edges live
// ---------------------------------------------------------------------------

#[test]
fn imul_jo_live_taken_edge_sinks_mul_flags_and_no_rflags_stall() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let hot_src =
        "imul %edx, %r15d; jo 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: mov (%r10), %eax; 9: nop";
    let obj = assemble(hot_src);
    let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
    let (w_on, de) = translate_words(bytes, s2_cfg(true, true, true, false));
    assert_eq!(de, 0, "imul_jo_live_taken: STATEMAP_EAGER != 0");
    if !forced_lever("nzcv_carrier") {
        let br_idx = w_on
            .iter()
            .position(|&x| is_bcond(x))
            .expect("expected B.cond for JO");
        assert!(
            !has_rflags_mem(&w_on[..br_idx]),
            "imul_jo_live_taken: hot path before B.cond must have 0 rflags mem ops (br_idx={br_idx})"
        );
        // Safe-point header is ~2-3 words, plus mov FS1 + smull + sxtw + cmp + mov rd <= 6 words.
        assert!(
            br_idx <= 10,
            "imul_jo_live_taken: expected hot path <=10 words before B.cond, got {br_idx}"
        );
    }

    for (a, b) in [
        (0u64, 5u64),
        (100, 200),
        (0x7fff_ffff, 2),
        (0x8000_0000, 0xffff_ffff),
        ((-9i64) as u64, 7),
    ] {
        check_diff(
            "imul_jo_live_taken",
            hot_src,
            |s| {
                s.gpr[15] = a;
                s.gpr[2] = b;
            },
            s2_cfg(true, true, true, false),
        );
    }

    // BOTH edges live: pre-cond Imul guard must canon before cond(i.cc) with xlate_jcc false & true.
    let both_live =
        "imul %edx, %r15d; jo 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop";
    for xlate_jcc in [false, true] {
        let mut cfg = s2_cfg(true, true, true, false);
        cfg.xlate_jcc = xlate_jcc;
        let o2 = assemble(both_live);
        let b2 = &o2.text[o2.sym("p")..o2.sym("e")];
        let (_, de2) = translate_words(b2, cfg);
        assert_eq!(
            de2, 0,
            "imul_jo_both_live(xlate_jcc={xlate_jcc}): eager != 0"
        );
        for (a, b) in [(100u64, 200u64), (0x7fff_ffff, 2), (0, 1)] {
            check_diff(
                "imul_jo_both_live",
                both_live,
                |s| {
                    s.gpr[15] = a;
                    s.gpr[2] = b;
                },
                cfg,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// §5.1 Test #4: IMUL followed by CMOVcc mem and INC mem fault
// ---------------------------------------------------------------------------

#[test]
fn imul_followed_by_cmov_mem_and_inc_mem_fault_exact() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    for (name, src) in [
        ("imul_cmovz_mem", "imul %esi, %r15d; cmovz (%r10), %eax"),
        ("imul_cmovo_mem", "imul %esi, %r15d; cmovo (%r10), %eax"),
        (
            "imul_inc_mem_live",
            "imul %esi, %r15d; incl (%r10); mov $1, %eax",
        ),
        (
            "imul_inc_mem_dead",
            "imul %esi, %r15d; incl (%r10); xor %eax, %eax",
        ),
    ] {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (_, de) = translate_words(bytes, s2_cfg(true, true, true, false));
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        for (a, b) in [
            (0u64, 5u64),
            (7, 9),
            (0x7fff_ffff, 2),
            (0x8000_0000, 0xffff_ffff),
        ] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[15] = a;
                    s.gpr[6] = b;
                },
                s2_cfg(true, true, true, false),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// §5.1 Test #5: Immediate shifts SHL/SHR/SAR lazy & exact fault flags
// ---------------------------------------------------------------------------

#[test]
fn immediate_shifts_shl_shr_sar_lazy_and_exact_fault_flags() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let shift_cases = [
        (
            "shl32_aliased_c4",
            "mov %edi, %r15d; shl $4, %r15d; mov (%r10), %eax",
            3usize,
        ),
        ("shl32_unaliased_c1", "shl $1, %r15d; mov (%r10), %eax", 2),
        ("shl32_unaliased_c31", "shl $31, %r15d; mov (%r10), %eax", 2),
        ("shr32_unaliased_c1", "shr $1, %r15d; mov (%r10), %eax", 2),
        ("shr32_unaliased_c4", "shr $4, %r15d; mov (%r10), %eax", 2),
        ("sar32_unaliased_c1", "sar $1, %r15d; mov (%r10), %eax", 2),
        ("sar32_unaliased_c31", "sar $31, %r15d; mov (%r10), %eax", 2),
        (
            "shl64_aliased_c32",
            "mov %rdi, %r15; shl $32, %r15; mov (%r10), %rax",
            3,
        ),
        ("shr64_unaliased_c63", "shr $63, %r15; mov (%r10), %rax", 2),
        ("sar64_unaliased_c63", "sar $63, %r15; mov (%r10), %rax", 2),
    ];

    for (name, src, min_saved) in shift_cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, s2_cfg(false, true, true, false));
        let (w_on, de) = translate_words(bytes, s2_cfg(true, true, true, false));
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        if !forced_lever("lazy_fault_flags") {
            assert!(
                w_on.len() + min_saved <= w_off.len(),
                "{name}: expected >={min_saved} fewer words with lazy shift (on {} vs off {})",
                w_on.len(),
                w_off.len(),
            );
        }
        for v in [
            0u64,
            1,
            0x8000_0000,
            0x4000_0001,
            0xffff_ffff,
            0x8000_0000_0000_0001,
            0x4000_0000_0000_0000,
            0xdead_beef_cafe_babe,
        ] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[7] = v;
                    s.gpr[15] = v;
                },
                s2_cfg(true, true, true, false),
            );
        }
    }

    // Consumer after lazy immediate shift (`jc` reads CF, `jo` reads OF, `jz` reads ZF).
    for (name, src) in [
        (
            "shl32_jc",
            "shl $4, %eax; jc 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov $1, %edx; 9: nop",
        ),
        (
            "shr64_jc",
            "shr $1, %rax; jc 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov $1, %edx; 9: nop",
        ),
        (
            "sar32_jo_fault",
            "sar $1, %eax; jo 1f; mov (%r10), %edx; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop",
        ),
    ] {
        for v in [0u64, 1, 0x8000_0000, 0x1000_0000, 0x7fff_ffff] {
            check_diff(name, src, |s| s.gpr[0] = v, s2_cfg(true, true, true, false));
        }
    }
}

// ---------------------------------------------------------------------------
// §5.1 Test #6: GPR alias invalidation matrix
// ---------------------------------------------------------------------------

#[test]
fn gpr_alias_invalidation_matrix() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let cases: &[(&str, &str)] = &[
        // 32-bit mov zeroes upper 32 bits of dst, so 64-bit imul MUST NOT use RDI as alias!
        (
            "width_mismatch_32_to_64",
            "mov %edi, %r15d; imul %rsi, %r15; mov (%r10), %eax",
        ),
        // Partial writes to alias or dst invalidate alias:
        (
            "partial_write_al",
            "mov %eax, %r15d; add $1, %al; imul %esi, %r15d; mov (%r10), %edx",
        ),
        (
            "partial_write_ah",
            "mov %eax, %r15d; add $1, %ah; imul %esi, %r15d; mov (%r10), %edx",
        ),
        (
            "partial_write_ax",
            "mov %eax, %r15d; add $1, %ax; imul %esi, %r15d; mov (%r10), %edx",
        ),
        (
            "self_mov32_zero_ext_kills_64_alias",
            "mov %rdi, %r15; mov %edi, %edi; imul %rsi, %r15; mov (%r10), %eax",
        ),
        (
            "partial_write_dil",
            "mov %edi, %r15d; inc %dil; imul %esi, %r15d; mov (%r10), %eax",
        ),
        (
            "partial_write_di",
            "mov %edi, %r15d; inc %di; imul %esi, %r15d; mov (%r10), %eax",
        ),
        // Non-whitelisted / implicit-write instructions clear alias:
        (
            "xchg_clears_alias",
            "mov %edi, %r15d; xchg %edi, %ecx; imul %esi, %r15d; mov (%r10), %eax",
        ),
        (
            "cmpxchg_clears_alias",
            "mov %eax, %r15d; cmpxchg %ecx, %eax; imul %esi, %r15d; mov (%r10), %edx",
        ),
        (
            "mul_implicit_rdx_rax",
            "mov %edx, %r15d; mul %ecx; imul %esi, %r15d; mov (%r10), %eax",
        ),
        (
            "div_implicit_rdx_rax",
            "mov %edx, %r15d; xor %edx, %edx; div %ecx; imul %esi, %r15d; mov (%r10), %eax",
        ),
        (
            "cwd_implicit_rdx",
            "mov %edx, %r15d; cwd; imul %esi, %r15d; mov (%r10), %eax",
        ),
        (
            "cbw_implicit_rax",
            "mov %eax, %r15d; cbw; imul %esi, %r15d; mov (%r10), %edx",
        ),
        (
            "lahf_implicit_rax",
            "mov %eax, %r15d; lahf; imul %esi, %r15d; mov (%r10), %edx",
        ),
        (
            "pop_writes_dst",
            "push %rcx; mov %edi, %r15d; pop %rdi; imul %esi, %r15d; mov (%r10), %eax",
        ),
        (
            "rep_movsb_clears",
            "mov %rdi, %r14; mov %rsi, %r15; mov %rbx, %rdi; mov %rbx, %rsi; mov $1, %rcx; rep movsb; imul %r8, %r15; mov (%r10), %eax",
        ),
        (
            "call_clears_alias",
            "mov %edi, %r15d; call 1f; imul %esi, %r15d; mov (%r10), %eax; jmp 2f; 1: mov $99, %edi; ret; 2: nop",
        ),
        // Intra-block join clears alias:
        (
            "intra_block_join",
            "mov %edi, %r15d; test %ecx, %ecx; jz 1f; mov $77, %edi; 1: imul %esi, %r15d; mov (%r10), %eax",
        ),
    ];

    for &(name, src) in cases {
        for &(cfg_tag, fallsb) in &[("base", false), ("fallsb", true)] {
            let mut cfg = s2_cfg(true, true, true, false);
            cfg.fallsb = fallsb;
            cfg.fallsb_f2 = fallsb;
            check_diff(
                &format!("{name}[{cfg_tag}]"),
                src,
                |s| {
                    s.gpr[0] = 0x1234_5678;
                    s.gpr[1] = 3;
                    s.gpr[2] = 0x7fff_0001;
                    s.gpr[6] = 0x2000_0003;
                    s.gpr[7] = 0x0000_0001_0000_0005; // upper 32 bits non-zero!
                    s.gpr[8] = 0x4000_0002;
                },
                cfg,
            );
        }
    }

    // LOOPSTEADY reset check (Finding 4 #2): true Jcc self-loop whose entry reads flags
    // (`adc $0, %eax` -> `live_in(start, 2) != 0`), verified to emit a steady copy
    // (`sub $1, %ecx; jnz Lloop` with flag-dead fall-through `xor %eax, %eax`), with `imul` at
    // the start of the loop BEFORE `mov %edi, %r15d` and faulting on iter 2 in the steady copy!
    let loop_src = "\
        Lloop: \
        adc $0, %eax; \
        imul %esi, %r15d; \
        mov (%r9), %r8d; \
        cmp $2, %ecx; \
        cmove %r10, %r9; \
        mov %edi, %r15d; \
        sub $1, %ecx; \
        jnz Lloop; \
        xor %eax, %eax";
    let mut cfg = s2_cfg(true, true, true, false);
    cfg.loop_steady = true;
    let obj = assemble(loop_src);
    let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
    let mut cfg_no_steady = cfg;
    cfg_no_steady.loop_steady = false;
    let (w_no_steady, _) = translate_words(bytes, cfg_no_steady);
    let (w_steady, de) = translate_words(bytes, cfg);
    assert_eq!(de, 0, "loop_steady_alias: STATEMAP_EAGER != 0");
    if !forced_lever("nzcv_carrier") {
        assert!(
            w_steady.len() > w_no_steady.len(),
            "loop_steady_alias: expected LOOPSTEADY to emit a steady copy ({} vs {})",
            w_steady.len(),
            w_no_steady.len()
        );
        // Both pass 1 and the steady copy must emit `mov w6 (FS1), w<r15>` for `imul` (plus
        // `mov w6 (FS1), w<ecx>` for `sub $1, %ecx`), proving `gpr_alias` from pass 1's trailing
        // `mov %edi, %r15d` did NOT leak into the steady copy's `imul`.
        let fs1_movs = w_steady
            .iter()
            .filter(|&&w| (w & 0xffe0_ffff) == 0x2a00_03e6)
            .count();
        assert!(
            fs1_movs >= 4,
            "loop_steady_alias: expected >=4 `mov w6(FS1), w<rn>` words across pass 1 + steady copy, got {fs1_movs}"
        );
    }
    check_diff(
        "loop_steady_alias",
        loop_src,
        |s| {
            s.gpr[1] = 2; // ECX = 2 (iter 1 sets r9 = bad_page, iter 2 faults in steady copy)
            s.gpr[6] = 2; // ESI = 2
            s.gpr[7] = 0x7fff_ffff; // EDI -> copied to R15D at end of iter 1
            s.gpr[9] = s.gpr[3]; // valid on iter 1, cmove -> bad_page for iter 2
            s.gpr[15] = 3;
        },
        cfg,
    );
}

// ---------------------------------------------------------------------------
// §5.1 Test #7: TEST imm & CMP 0 fused + non-fused + carrier stand-down
// ---------------------------------------------------------------------------

#[test]
fn test_imm_and_cmp_zero_fused_with_live_fault_edge() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    // Fused TBZ/TBNZ/CBZ/CBNZ with a LIVE faulting edge:
    let fused_tbz = [
        (
            "test_al_bit0_jne_live",
            "test $1, %al; jne 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop",
        ),
        (
            "test_ah_bit0_jne_live",
            "test $1, %ah; jne 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop",
        ),
        (
            "test_al_bit7_js_live",
            "test $0x80, %al; js 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop",
        ),
        (
            "test_mem8_bit0_jne_live",
            "testb $1, (%rbx); jne 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop",
        ),
    ];
    for (name, src) in fused_tbz {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_on, de) = translate_words(bytes, s2_cfg(true, true, true, false));
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        if !forced_lever("nzcv_carrier") {
            assert!(
                has_tbz(&w_on),
                "{name}: expected TBZ/TBNZ with lazy_fault_flags on live fault edge"
            );
        }
        for v in [0u64, 1, 2, 0x80, 0x81, 0x0100, 0x0381] {
            let full = format!("movq ${v:#x}, (%rbx); {src}");
            check_diff(
                name,
                &full,
                |s| s.gpr[0] = v,
                s2_cfg(true, true, true, false),
            );
        }
    }

    let fused_cbz = [
        (
            "test_eax_eax_jz_live",
            "test %eax, %eax; jz 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop",
        ),
        (
            "cmp_mem8_zero_je_live",
            "cmpb $0, (%rbx); je 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop",
        ),
    ];
    for (name, src) in fused_cbz {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, s2_cfg(false, true, true, false));
        let (w_on, de) = translate_words(bytes, s2_cfg(true, true, true, false));
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        if !forced_lever("nzcv_carrier") {
            assert!(
                has_cbz(&w_on),
                "{name}: expected CBZ/CBNZ with lazy_fault_flags on live fault edge"
            );
            if !forced_lever("lazy_fault_flags") && name == "cmp_mem8_zero_je_live" {
                assert!(
                    w_on.len() < w_off.len(),
                    "{name}: expected fewer words (on {} vs off {})",
                    w_on.len(),
                    w_off.len()
                );
            }
        }
        for v in [0u64, 1, 0x80, 0xff] {
            let full = format!("movb ${v:#x}, (%rbx); {src}");
            check_diff(
                name,
                &full,
                |s| s.gpr[0] = v,
                s2_cfg(true, true, true, false),
            );
        }
    }

    // Non-fused TestImm, non-fused `test al, al`, and non-fused `cmp al, 0` before faulting load:
    // Note: `test $1, %al; mov (%r10), %edx; jz 1f` has S-1 S3.2 Case B's 1w `ands` + 1w sunk `movz`
    // (total equal to S-2's 0w before load + 1w `tst` + 1w sunk `and/movz`), whereas `test $1, %al`
    // with FaultOnly flags (overwritten by `xor`) and `test $0x80, %al` (bit 7 set) strictly shrink.
    for (name, src, strict_less) in [
        (
            "test_al_imm1_nonfused_faultonly",
            "test $1, %al; mov (%r10), %edx; xor %ecx, %ecx; ret",
            true,
        ),
        (
            "test_al_imm1_nonfused_jz",
            "test $1, %al; mov (%r10), %edx; jz 1f; xor %ecx, %ecx; 1: nop",
            false,
        ),
        (
            "test_al_imm80_nonfused",
            "test $0x80, %al; mov (%r10), %edx; jz 1f; xor %ecx, %ecx; 1: nop",
            true,
        ),
        (
            "test_al_al_nonfused",
            "test %al, %al; mov (%r10), %edx; jz 1f; xor %ecx, %ecx; 1: nop",
            true,
        ),
        (
            "test_ax_ax_nonfused",
            "test %ax, %ax; mov (%r10), %edx; jz 1f; xor %ecx, %ecx; 1: nop",
            true,
        ),
        (
            "cmp_al_zero_nonfused",
            "cmp $0, %al; mov (%r10), %edx; je 1f; xor %ecx, %ecx; 1: nop",
            true,
        ),
    ] {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, _) = translate_words(bytes, s2_cfg(false, true, true, false));
        let (w_on, de) = translate_words(bytes, s2_cfg(true, true, true, false));
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        if !forced_lever("nzcv_carrier") && !forced_lever("lazy_fault_flags") {
            let ok = if strict_less {
                w_on.len() < w_off.len()
            } else {
                w_on.len() <= w_off.len()
            };
            assert!(
                ok,
                "{name}: expected {} words with lazy non-fused producer (on {} vs off {})",
                if strict_less { "fewer" } else { "<=" },
                w_on.len(),
                w_off.len()
            );
        }
        for v in [0u64, 1, 0x80, 0x8000, 0x1200] {
            check_diff(name, src, |s| s.gpr[0] = v, s2_cfg(true, true, true, false));
        }
    }

    // `cmp byte [rbx], 0` under `nzcv_carrier: true` must stand down cleanly (never hit
    // `carrier_pending` debug_assert!(res != FS1)).
    let cmp_carrier = "movb %al, (%rbx); cmpb $0, (%rbx); je 1f; mov (%r10), %edx; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop";
    for v in [0u64, 1, 0x80] {
        check_diff(
            "cmp_mem8_zero_carrier",
            cmp_carrier,
            |s| s.gpr[0] = v,
            s2_cfg(true, true, true, true),
        );
    }
}

// ---------------------------------------------------------------------------
// §5.1 Test #8: `f2_drop` — no torn record on dead exits & GPR replacements
// ---------------------------------------------------------------------------

#[test]
fn f2_drop_no_torn_record_on_dead_exits_and_gpr_replacements() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    let cfg = s2_cfg(true, true, true, false);
    let cases = [
        ("dead_jcc_imul", "imul %edx, %r15d; mov (%rbx), %r8d; jz Lt"),
        ("dead_jcc_shl", "shl $4, %r15d; mov (%rbx), %r8d; jz Lt"),
        (
            "dead_jcc_test_mem",
            "testb $1, (%rsi); mov (%rbx), %r8d; jz Lt",
        ),
        (
            "dead_jcc_cmp_mem0",
            "cmpb $0, (%rsi); mov (%rbx), %r8d; je Lt",
        ),
        (
            "torn_chain_test_self",
            "add %edx, %eax; mov (%rbx), %r8d; test %ecx, %ecx; mov (%rbx), %r8d; jz Lt",
        ),
        (
            "torn_chain_aliased_imul",
            "add %edx, %eax; mov (%rbx), %r8d; mov %edi, %r15d; imul %esi, %r15d; mov (%rbx), %r8d; jz Lt",
        ),
    ];
    for (name, body) in cases {
        // `mov (%rbx), %r8d` after `shr` ensures `shr` is live (writes FOP = SHR/4 into the
        // stored record), and `mov (%rbx), %r8d` inside `body` ensures the S-2 producer is live
        // (writes FS1 over FOP = SHR/4) and stays pending into `jz Lt`.
        let src_always_lt = format!(
            "jmp Ls; \
             Lt: cmp %ebx, %ebx; dec %r9d; jz Ld; \
             Ls: cmp $1, %r9d; jne Ln; movb $1, (%r13); \
             Ln: shr $4, %r12d; mov (%rbx), %r8d; {body}; jmp Lt; \
             Ld: cmp %ecx, %ecx; nop"
        );
        check_suspend_untorn(name, &src_always_lt, cfg, true);
    }
}

// ---------------------------------------------------------------------------
// §5.1 Test #9: internal Jcc without fallsb_fork has zero eager retries
// ---------------------------------------------------------------------------

#[test]
fn internal_jcc_without_fallsb_fork_zero_eager() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    let src = "test $1, %al; jne 1f; mov (%rbx), %ecx; 1: mov (%r10), %edx";
    let mut cfg = s2_cfg(true, true, true, false);
    // Under `nzcv_carrier`, `TestImm`/`jcc_sink` stand down and carrier's pre-existing both-live
    // Jcc arm expects `xlate_jcc = true`; keep `xlate_jcc = false` when carrier is off.
    cfg.xlate_jcc = forced_lever("nzcv_carrier");
    cfg.fallsb = false;
    cfg.fallsb_f2 = false;

    let obj = assemble(src);
    let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
    let (_, de) = translate_words(bytes, cfg);
    assert_eq!(de, 0, "internal_jcc_no_fallsb_fork: STATEMAP_EAGER != 0");
    for v in [0u64, 1, 2, 3] {
        check_diff("internal_jcc_no_fallsb_fork", src, |s| s.gpr[0] = v, cfg);
    }
}

// ---------------------------------------------------------------------------
// §5.1 Test #10: switch-off and canonical persisted blocks identical
// ---------------------------------------------------------------------------

#[test]
fn switch_off_and_canonical_word_for_word_identical() {
    let _g = testkit::lock();

    // Default OFF and never in "every", enabled by "lazy_fault_flags".
    assert!(!Config::default().lazy_fault_flags);
    assert!(
        !Config::default()
            .with_levers("every")
            .unwrap()
            .lazy_fault_flags
    );
    assert!(
        Config::default()
            .with_levers("lazy_fault_flags")
            .unwrap()
            .lazy_fault_flags
    );

    // Canonical (flags2 = false, statemap = false) codegen must be word-for-word identical
    // regardless of `lazy_fault_flags` (D6 soundness).
    let shapes = [
        "mov %edi, %r15d; imul %esi, %r15d; cmp (%rcx), %edx",
        "imul %edx, %r15d; jo 1f; xor %eax, %eax; 1: nop",
        "shl $4, %r15d; mov (%rcx), %eax",
        "test $1, %al; jne 1f; xor %edx, %edx; 1: nop",
        "testb $1, (%rbx); jne 1f; xor %edx, %edx; 1: nop",
        "cmpb $0, (%rbx); je 1f; xor %edx, %edx; 1: nop",
        "cmpb $0, (%rbx); js 1f; xor %edx, %edx; 1: nop",
        "test %al, %al; mov (%rcx), %edx; jz 1f; 1: nop",
    ];
    for (idx, src) in shapes.iter().enumerate() {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let mut c0 = Config::default()
            .with_levers("every,ic,fault_flags,narrow")
            .unwrap();
        c0.jcc_sink = true;
        c0.v8_codegen = true;
        c0.flags2 = false;
        c0.statemap = false;
        c0.lazy_fault_flags = false;
        let mut c1 = c0;
        c1.lazy_fault_flags = true;
        let m = map_code(bytes);
        let (w0, _) = translate_at(m, c0);
        let (w1, _) = translate_at(m, c1);
        assert_eq!(
            w0, w1,
            "canonical shape #{idx} ({src}) differed with lazy_fault_flags on"
        );
    }
}

// ---------------------------------------------------------------------------
// §5.1 Test #12 (N-1): All 8 existing ALU & Inc/Dec site classes over torn S-2 prior
// ---------------------------------------------------------------------------

#[test]
fn alu_and_incdec_over_torn_s2_prior_never_leave_torn_fop() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    let cfg = s2_cfg(true, true, true, false);
    let producers = [
        ("imul", "imul %edx, %r15d"),
        ("shl", "shl $4, %r15d"),
        ("test_mem", "testb $1, (%rsi)"),
    ];
    let consumers: &[(&str, &str)] = &[
        ("a_xor32_zero_idiom", "xor %eax, %eax; jmp Lt"),
        ("b_xor8_zero_idiom", "xor %al, %al; jmp Lt"),
        ("c1_narrow_and_imm", "and $0xf, %al; jmp Lt"),
        ("c2_narrow_high8_add_imm", "add $1, %ah; jmp Lt"),
        ("c3_narrow_high8_add_reg", "add %bl, %ah; jmp Lt"),
        ("d_dead_cmp_reg", "cmp %ebx, %eax; jmp Lt"),
        ("e_s1_narrow_test_elide", "test $1, %al; jz Lt; jmp Lt"),
        ("f_cmp8_elide", "cmp %bl, %al; jz Lt; jmp Lt"),
        (
            "g1_gpr_only_xor_f2",
            "xor %edx, %ecx; mov (%rbx), %r8d; jmp Lt",
        ),
        ("g2_mem_add_dead", "addl $1, (%rbx); jmp Lt"),
        ("g3_add_elide_jcc", "add %ebx, %eax; jz Lt; jmp Lt"),
        ("h1_inc32_reg_dead", "inc %eax; jmp Lt"),
        ("h2_inc32_mem_dead", "incl (%rbx); jmp Lt"),
    ];

    for (pname, prod) in producers {
        for (cname, cons) in consumers {
            // `mov (%rbx), %r8d` after `shr` forces `FOP = SHR/4`, and `mov (%rbx), %r8d` after
            // `{prod}` makes `{prod}` live under `fault_flags` while staying in `f2_keeps` so its
            // unaliased S-2 `Pend` (naming `FS1`) arrives directly at `{cons}`!
            let src = format!(
                "jmp Ls; \
                 Lt: cmp %ebx, %ebx; dec %r9d; jz Ld; \
                 Ls: cmp $1, %r9d; jne Ln; movb $1, (%r13); \
                 Ln: shr $4, %r12d; mov (%rbx), %r8d; {prod}; mov (%rbx), %r8d; {cons}; \
                 Ld: cmp %ecx, %ecx; nop"
            );
            check_suspend_untorn(&format!("n1_{pname}_{cname}"), &src, cfg, true);
        }
        // `inc %al` (size 1) is not in `f2_keeps`, so `f2_canon()` writes a valid untorn record
        // (e.g. `SHL/4` or `LOGIC/1` or `MATERIALIZED`) before `inc %al`; verify valid producer
        // RFLAGS at suspend (never torn).
        let src8 = format!(
            "jmp Ls; \
             Lt: cmp %ebx, %ebx; dec %r9d; jz Ld; \
             Ls: cmp $1, %r9d; jne Ln; movb $1, (%r13); \
             Ln: shr $4, %r12d; mov (%rbx), %r8d; {prod}; mov (%rbx), %r8d; inc %al; jmp Lt; \
             Ld: cmp %ecx, %ecx; nop"
        );
        check_suspend_untorn(&format!("n1_{pname}_h0_inc8_reg_dead"), &src8, cfg, false);
    }

    // IMUL fall-through shape (`imul r15d, edx; ...; xor eax, eax; ret`):
    // Under `fault_flags`, `ret` reads `[rsp]` so `xor %eax, %eax` has live flags and leaves a
    // valid untorn `LOGIC/4` record at `ret`'s target safe point (whereas `n1_imul_a_xor32_zero_idiom`
    // above tests the `live == 0` `:11561` drop to `MATERIALIZED`).
    let ret_shape = "\
        Ls: call Lc; cmp %ebx, %ebx; dec %r9d; jnz Ls; jmp Ldone; \
        Lc: cmp $1, %r9d; jne Lc_body; movb $1, (%r13); \
        Lc_body: shr $4, %r12d; mov (%rbx), %r8d; imul %edx, %r15d; mov (%rbx), %r8d; xor %eax, %eax; ret; \
        Ldone: nop";
    let mut ret_cfg = cfg;
    ret_cfg.call_cont = false;
    check_suspend_untorn("n1_imul_xor_ret", ret_shape, ret_cfg, false);

    // Site (h) faulting variant: `imul %edx, %r15d; incl (%r10); xor %eax, %eax` — when `(%r10)`
    // faults, RFLAGS must still reflect the preceding `imul` (not dropped before write_rmw!).
    let inc_fault = "imul %edx, %r15d; incl (%r10); xor %eax, %eax";
    for (a, b) in [(0u64, 5u64), (0x7fff_ffff, 2), (0x8000_0000, 0xffff_ffff)] {
        check_diff(
            "n1_h_imul_inc_mem_dead_fault",
            inc_fault,
            |s| {
                s.gpr[15] = a;
                s.gpr[2] = b;
            },
            cfg,
        );
    }
}

// ---------------------------------------------------------------------------
// §5.1 Test #13 (N-2): Dead self-loop with `rmw_pend` FOP under xlate_jcc off & on
// ---------------------------------------------------------------------------

#[test]
fn dead_self_loop_rmw_pend_fop_xlate_jcc_off_and_on() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    // Block-ending self-loop starting directly at `Lhead` so `translate_words` translates the
    // self-loop itself (`i.target == self.start`, Finding 4 #3) AND `STATEMAP_EAGER` is also
    // verified across `run_with`. `Lhead`'s first insn (`add $1, %r8d`) writes every flag without
    // touching memory (`live_in(start) == 0`), while fall-through `mov (%r10), %eax` faults
    // (`live_in(next) != 0`). Two memory `addl`s force `rmw_pend` to allocate `p.res = FOP`.
    let block_end_loop = "\
        Lhead: \
        add $1, %r8d; \
        vpaddd %ymm1, %ymm0, %ymm0; \
        addl $1, (%rbx); \
        addl $1, 4(%rbx); \
        jnz Lhead; \
        mov (%r10), %eax";

    // Internal self-loop (`!at_end(addr)` via consecutive `Jcc`s under `nzcv_into_jcc`) with
    // `live_in(start) == 0` and fall-through reading flags:
    let internal_loop = "\
        Lhead: \
        add $1, %r8d; \
        vpaddd %ymm1, %ymm0, %ymm0; \
        addl $1, (%rbx); \
        addl $1, 4(%rbx); \
        jnz Lhead; \
        jc Lfall; \
        Lfall: \
        adc $0, %eax; \
        mov (%r10), %ecx";

    for (name, src) in [
        ("n2_block_end_self_loop", block_end_loop),
        ("n2_internal_self_loop", internal_loop),
    ] {
        for xlate_jcc in [false, true] {
            let mut cfg = s2_cfg(true, true, true, false);
            cfg.xlate_jcc = xlate_jcc;

            let obj = assemble(src);
            let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
            let (_, de) = translate_words(bytes, cfg);
            assert_eq!(de, 0, "{name}(xlate_jcc={xlate_jcc}): STATEMAP_EAGER != 0");

            // Execute and compare exact fault-time RFLAGS and YMM upper halves vs interpreter!
            let w = testkit::window();
            let code = &obj.text[obj.sym("p")..obj.sym("e")];
            let run_with = |c: Config| -> (Exit, Snap, u64, [u64; 2], u64) {
                // SAFETY: caller holds `testkit::lock()`.
                unsafe {
                    std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
                    std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
                    std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000);
                    ((w.data + 4) as *mut i32).write(-3);
                }
                let mut s = Snap {
                    rflags: 0x202,
                    mxcsr: 0x1f80,
                    ..Snap::default()
                };
                s.gpr[0] = 0x42;
                s.gpr[3] = w.data;
                s.gpr[4] = w.data + 0x8000;
                s.gpr[10] = bad_page();
                let _sm = (!c.interp_only).then(|| StatemapCheckGuard::set(c.xlate_jcc));
                let e0 = jit::STATEMAP_EAGER.load(Relaxed);
                let mut cpu: Box<CpuState> = Box::new(s.to_cpu(w.code));
                cpu.xmm[0] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
                cpu.ymmh[0] = [0x9999_aaaa_bbbb_cccc, 0xdddd_eeee_ffff_0001];
                cpu.xmm[1] = [1, 2];
                cpu.ymmh[1] = [3, 4];
                let mut emu = Emulator::with_config(Mode::Jit, c);
                emu.add_exit(w.code + code.len() as u64);
                // SAFETY: window memory & bad_page valid.
                let ex = unsafe { emu.run(&mut cpu) };
                let run_de = jit::STATEMAP_EAGER.load(Relaxed) - e0;
                (ex, Snap::from_cpu(&cpu), cpu.rip, cpu.ymmh[0], run_de)
            };
            let (ei, si, ripi, yi, _) = run_with(oracle_cfg());
            let (ej, sj, ripj, yj, run_de) = run_with(cfg);
            assert_eq!(
                run_de, 0,
                "{name}(xlate_jcc={xlate_jcc}): run STATEMAP_EAGER != 0"
            );
            assert_eq!(ej, ei, "{name}(xlate_jcc={xlate_jcc}): exit");
            assert_eq!(ripj, ripi, "{name}(xlate_jcc={xlate_jcc}): rip");
            assert_eq!(sj.gpr, si.gpr, "{name}(xlate_jcc={xlate_jcc}): gpr");
            assert_eq!(sj.xmm[0], si.xmm[0], "{name}(xlate_jcc={xlate_jcc}): xmm0");
            assert_eq!(yj, yi, "{name}(xlate_jcc={xlate_jcc}): ymmh0");
            assert_eq!(
                sj.rflags & fl::ARITH,
                si.rflags & fl::ARITH,
                "{name}(xlate_jcc={xlate_jcc}): rflags {:#x} vs oracle {:#x}",
                sj.rflags,
                si.rflags,
            );
        }
    }

    // Also verify untorn suspend at the dead self-loop back-edge head!
    // `_lhead` is a single block (`i.target == self.start`) because the `PENDING` trigger is
    // branchless (`cmpl $-2, 4(%rbx); sete %cl; movb %cl, (%r13)`): `add $1, %r8d` makes
    // `live_in(_lhead) == 0`, fall-through `adc $0, %eax` makes `live_in(next) != 0`, and `shr`
    // leaves `FS1` pending so `addl $1, 4(%rbx)` allocates `p.res = FOP` (hitting N-2 Case (ii)
    // directly under `xlate_jcc = false`).
    let suspend_loop = "\
        movl $-3, 4(%rbx); \
        jmp _lhead; \
        .globl _lhead; \
        _lhead: \
        add $1, %r8d; \
        cmpl $-2, 4(%rbx); \
        sete %cl; \
        movb %cl, (%r13); \
        shr $4, %r12d; \
        addl $1, 4(%rbx); \
        jnz _lhead; \
        adc $0, %eax; \
        nop";
    if !forced_lever("nzcv_carrier") {
        let obj = assemble(suspend_loop);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let lhead_off = (obj.sym("lhead") - obj.sym("p")) as u64;
        let m = map_code(bytes);
        let mut cfg = s2_cfg(true, true, true, false);
        cfg.xlate_jcc = false;
        let (w, de) = translate_at(m + lhead_off, cfg);
        assert_eq!(de, 0, "n2_dead_self_loop_suspend: STATEMAP_EAGER != 0");
        // N-2 Case (ii) emits `[forward b.cond (skip), movz x13 (FOP), #0, backward b _lhead]`.
        let hit_case_ii = w.windows(3).any(|t| {
            let fwd_bcond = is_bcond(t[0]) && (t[0] & (1 << 23)) == 0;
            let drop_fop = t[1] == 0xd280_000d;
            let back_b = (t[2] >> 26) == 0b000101 && (t[2] & (1 << 25)) != 0;
            fwd_bcond && drop_fop && back_b
        });
        assert!(
            hit_case_ii,
            "n2_dead_self_loop_suspend: expected N-2 Case (ii) [fwd b.cond, movz FOP #0, back b] in _lhead words: {w:#x?}"
        );
    }
    for xlate_jcc in [false, true] {
        let mut cfg = s2_cfg(true, true, true, false);
        cfg.xlate_jcc = xlate_jcc;
        // Under `xlate_jcc = false`, N-2 Case (ii) runs `f2_drop(p)` -> `FOP == MATERIALIZED (0)`;
        // under `xlate_jcc = true`, `state_canon()` emits the valid untorn `ADD/4` record (`0x401`).
        check_suspend_untorn(
            &format!("n2_dead_self_loop_suspend(xlate_jcc={xlate_jcc})"),
            suspend_loop,
            cfg,
            !xlate_jcc,
        );
    }
}

// ---------------------------------------------------------------------------
// Fix Round 1 — Finding 1: `x87_g1` `p53` -> `p24` must not leak `gpr_alias`
// ---------------------------------------------------------------------------

#[test]
fn x87_g1_p53_to_p24_does_not_leak_gpr_alias() {
    smc::enable();
    fault::install_guest_faults();
    let _g = testkit::lock();

    // First block sets 24-bit x87 precision (`cw = 0x007f`) and forces `SW.PE` + `FPSR.IXC`
    // via `1.0f32 / 3.0f32` so the second block (`Lrun`) enters `x87_g1`'s `p24` pass.
    // Inside `Lrun`, `mov %r11d, %r14d` appears AFTER `imul %esi, %r14d; fadds 4(%rbx)`:
    // `x87_g1_prologue(fadds)` calls `f2_canon()` BEFORE `new_post!(fadds)`, so `f2 == None`
    // at every forward label and join (matching `slow`, where `f2_on() == false`).
    // Without `gpr_alias` in `G1State`, `p53`'s `mov %r11d, %r14d` poisons `gpr_alias[14] =
    // (11, 4)` for `p24`, so `p24` skips `mov FS1, r14d` and emits `f2_emit(PEND_IMUL)` from
    // `R11D * ESI` instead of `R14D * ESI`, silently corrupting `cpu.rflags`!
    // Trailing `nop; nop` keep the gap clear of the planner's last-2-insns exclusion.
    let src = "\
        fldcw 32(%rbx); \
        flds 16(%rbx); \
        fdivs 20(%rbx); \
        fstps 24(%rbx); \
        jmp Lrun; \
        Lrun: \
        flds (%rbx); \
        imul %esi, %r14d; \
        fadds 4(%rbx); \
        mov %r11d, %r14d; \
        fstps 8(%rbx); \
        nop; \
        nop";
    let obj = assemble(src);
    let code = &obj.text[obj.sym("p")..obj.sym("e")];

    let mut cfg = s2_cfg(true, true, true, false)
        .with_levers("x87_t1")
        .expect("x87_t1");
    cfg.native_fpcr = true;
    cfg.x87_f64 = true;
    cfg.x87_static = true;
    cfg.x87_static_arith = true;
    cfg.x87_short = true;
    cfg.x87_g1 = true;

    let w = testkit::window();
    let run_with = |mode: Mode, c: Config| -> (Exit, Snap, u64) {
        // SAFETY: caller holds `testkit::lock()`.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
            std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000);
            let d = w.data as *mut u32;
            d.add(0).write(1.5f32.to_bits());
            d.add(1).write(0.25f32.to_bits());
            d.add(4).write(1.0f32.to_bits());
            d.add(5).write(3.0f32.to_bits());
            d.add(8).write(0x007f); // 24-bit precision (PC=00), all x87 exceptions masked
        }
        let mut s = Snap {
            rflags: 0x202,
            mxcsr: 0x1f80,
            ..Snap::default()
        };
        s.gpr[3] = w.data;
        s.gpr[4] = w.data + 0x8000;
        s.gpr[6] = 2; // ESI = 2
        s.gpr[11] = 3; // R11D = 3 -> 3 * 2 = 6 (no overflow, SF=0)
        s.gpr[14] = 0x7fff_ffff; // R14D = 0x7fff_ffff -> * 2 overflows (CF=OF=SF=1)!
        let mut cpu: Box<CpuState> = Box::new(s.to_cpu(w.code));
        let mut emu = Emulator::with_config(mode, c);
        emu.add_exit(w.code + code.len() as u64);
        // SAFETY: window memory valid.
        let ex = unsafe { emu.run(&mut cpu) };
        (ex, Snap::from_cpu(&cpu), cpu.rip)
    };

    let (ei, si, ripi) = run_with(Mode::Interp, Config::default());
    let g1_before = jit::X87_G1_RUNS.load(Relaxed);
    let (ej, sj, ripj) = run_with(Mode::Jit, cfg);
    let g1_after = jit::X87_G1_RUNS.load(Relaxed);
    assert!(
        g1_after > g1_before,
        "expected x87_g1 to translate Lrun ({g1_before} -> {g1_after})"
    );
    assert_eq!(ej, ei, "x87_g1 p24 alias leak: exit");
    assert_eq!(ripj, ripi, "x87_g1 p24 alias leak: rip");
    assert_eq!(sj.gpr, si.gpr, "x87_g1 p24 alias leak: gpr");
    assert_eq!(
        sj.rflags & fl::ARITH,
        si.rflags & fl::ARITH,
        "x87_g1 p24 alias leak: rflags {:#x} vs oracle {:#x}",
        sj.rflags,
        si.rflags,
    );
}

// ---------------------------------------------------------------------------
// Fix Round 1 — Finding 2: non-`jcc_sink` `Op::Jcc` layout (b) taken dead edge
// ---------------------------------------------------------------------------

#[test]
fn non_jcc_sink_layout_b_taken_dead_edge_never_torn() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    // Case (a): `lazy_fault_flags = true, jcc_sink = false, xlate_jcc = false, carrier = false`.
    // Taken target `Lt` is flag-dead (`cmp %ebx, %ebx`), fall-through `mov (%r10), %eax` is live:
    // enters `Op::Jcc`'s non-`jcc_sink` layout (b) (`translate.rs:13507`), which must drop `FOP`
    // before `slot(Lt)` so the suspend at `Lt` never sees torn `FOP = SHR/4` over `FS1`!
    let mut cfg_a = s2_cfg(true, false, true, false);
    cfg_a.xlate_jcc = false;
    for (name, body) in [
        ("non_jcc_sink_imul_jo", "imul %edx, %r15d; jo Lt"),
        (
            "non_jcc_sink_shl_js",
            "shl $1, %r15d; mov (%rbx), %r8d; jnz Lt",
        ),
        (
            "non_jcc_sink_test_mem_jnz",
            "testb $1, (%rsi); mov (%rbx), %r8d; jnz Lt",
        ),
    ] {
        // `r15d = 0x8000_0003, edx = 0x7fff_fff3` -> `imul` overflows (OF=1 -> `jo Lt` taken!),
        // `shl $1, %r15d` is non-zero (`jnz Lt` taken!), `(%rsi) & 1 == 1` (`jnz Lt` taken!).
        // Fall-through after the Jcc reads flags (`adc $0, %eax`) so `live_in(next, 2) != 0`!
        let src = format!(
            "jmp Ls; \
             Lt: cmp %ebx, %ebx; dec %r9d; jz Ld; \
             Ls: cmp $1, %r9d; jne Ln; movb $1, (%r13); \
             Ln: shr $4, %r12d; mov (%rbx), %r8d; {body}; adc $0, %eax; jmp Lt; \
             Ld: cmp %ecx, %ecx; nop"
        );
        check_suspend_untorn(name, &src, cfg_a, true);
    }

    // Case (b): `lazy_fault_flags = true, jcc_sink = false, xlate_jcc = false, nzcv_carrier = true`.
    // `rmw_pend` allocates `res = FOP`, placing an arbitrary 32-bit guest sum (`0x1234_5678`) in
    // `FOP`! On the first execution, unlinked `slot(Lt)` exits to Rust where `to_nzcv()` reads
    // `cpu.flags` (shift overflow panic in debug if `f2_drop` did not reset `FOP = MATERIALIZED`).
    let mut cfg_b = s2_cfg(true, false, true, true);
    cfg_b.xlate_jcc = false;
    let src_b = "\
        jmp Ls; \
        Lt: cmp %ebx, %ebx; dec %r9d; jz Ld; \
        Ls: cmp $1, %r9d; jne Ln; movb $1, (%r13); \
        Ln: add %ecx, %edx; addl %eax, (%rbx); jnz Lt; adc $0, %eax; jmp Lt; \
        Ld: cmp %ecx, %ecx; nop";
    check_suspend_untorn("non_jcc_sink_rmw_pend_fop_carrier", src_b, cfg_b, false);
}

// ---------------------------------------------------------------------------
// Step 5 (zlib target shape): immediate SHL/SHR/SAR ahead of a
// faulting `[r_mem + r_idx + disp]` load — record words gone, exact fault RFLAGS
// ---------------------------------------------------------------------------

#[test]
fn zlib_imm_shift_indexed_disp_load_removes_record_and_exact_fault_flags() {
    fault::install_guest_faults();
    let _g = testkit::lock();

    // `FOP = X13`, `FRES = X14`, `FS2 = X7`, `AD = X16`.
    let writes_fop_fres_fs2 = |w: u32| -> bool {
        let rd = w & 0x1f;
        // MOVZ/ORR(mov) targeting X13 (FOP), X14 (FRES), or X7 (FS2).
        let is_movz = (w & 0x7f80_0000) == 0x5280_0000;
        let is_orr_mov = (w & 0x7fe0_ffe0) == 0x2a00_03e0;
        (is_movz || is_orr_mov) && matches!(rd, 13 | 14 | 7)
    };
    // Shift group ends at the first address-computation instruction writing `AD = X12` (`add x12, ...`)
    // for `mov 0x100(%r10,%rsi,1), %eax`.
    fn shift_slice(words: &[u32], skip_prefix: usize) -> &[u32] {
        // Skip block-entry safe-point `ldrb + cbnz` (2 words) plus optional `mov %edi, %esi` prefix.
        let start = 2 + skip_prefix;
        let end = words[start..]
            .iter()
            .position(|&w| (w & 0x1f) == 12 && (w & 0x7f20_0000) == 0x0b00_0000)
            .map(|p| start + p)
            .expect("expected indexed mem_addr `add x12, ...` after immediate shift");
        &words[start..end]
    }

    // (name, src, prefix_words_before_shift, expected_on_shift_words)
    let shapes = [
        (
            "zlib_shl32_indexed_disp",
            "shl $2, %esi; mov 0x100(%r10,%rsi,1), %eax; xor %edx, %edx; ret",
            0usize,
            2usize, // `mov FS1, esi; lsl esi, esi, #2`
        ),
        (
            "zlib_shl32_aliased_indexed_disp",
            "mov %edi, %esi; shl $2, %esi; mov 0x100(%r10,%rsi,1), %eax; xor %edx, %edx; ret",
            1usize,
            1usize, // `lsl esi, esi, #2` (matches FEX 1w!)
        ),
        (
            "zlib_shl32_cnt1_indexed_disp",
            "shl $1, %esi; mov 0x100(%r10,%rsi,1), %eax; xor %edx, %edx; ret",
            0usize,
            2usize,
        ),
        (
            "zlib_shr32_indexed_disp",
            "shr $7, %esi; mov 0x100(%r10,%rsi,1), %eax; xor %edx, %edx; ret",
            0usize,
            2usize,
        ),
        (
            "zlib_sar32_indexed_disp",
            "sar $3, %esi; mov 0x100(%r10,%rsi,1), %eax; xor %edx, %edx; ret",
            0usize,
            2usize,
        ),
    ];

    let lazy_forced = forced_lever("lazy_fault_flags");
    for carrier in [false, true] {
        let cfg_off = s2_cfg(false, true, true, carrier);
        let cfg_on = s2_cfg(true, true, true, carrier);
        for &(name, src, skip_prefix, want_on_shift) in &shapes {
            let obj = assemble(src);
            let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
            let (w_off, de_off) = translate_words(bytes, cfg_off);
            let (w_on, de_on) = translate_words(bytes, cfg_on);
            assert_eq!(
                de_off, 0,
                "{name} (carrier={carrier}): off STATEMAP_EAGER != 0"
            );
            assert_eq!(
                de_on, 0,
                "{name} (carrier={carrier}): on STATEMAP_EAGER != 0"
            );

            let sh_off = shift_slice(&w_off, skip_prefix);
            let sh_on = shift_slice(&w_on, skip_prefix);
            eprintln!(
                "zlib target {name} (carrier={carrier}): shift words off={} -> on={}, block words off={} -> on={}",
                sh_off.len(),
                sh_on.len(),
                w_off.len(),
                w_on.len()
            );

            // Absolute checks on `lazy_fault_flags = true`: FOP..FS2 record words are gone and
            // shift group is 1-2 words (fails immediately if T3 lazy shift arm is disabled).
            assert!(
                !sh_on.iter().copied().any(writes_fop_fres_fs2),
                "{name} (carrier={carrier}): expected no FOP/FRES/FS2 record words in shift group, got {sh_on:#x?}"
            );
            assert_eq!(
                sh_on.len(),
                want_on_shift,
                "{name} (carrier={carrier}): expected {want_on_shift}w shift group with lazy_fault_flags on, got {}w ({sh_on:#x?})",
                sh_on.len()
            );

            if !lazy_forced {
                assert!(
                    sh_off.len() >= 6,
                    "{name} (carrier={carrier}): expected >=6w switch-off shift group, got {}w ({sh_off:#x?})",
                    sh_off.len()
                );
                assert!(
                    sh_off.iter().copied().any(writes_fop_fres_fs2),
                    "{name} (carrier={carrier}): expected FOP..FS2 record words in switch-off shift group"
                );
                assert!(
                    w_on.len() < w_off.len(),
                    "{name} (carrier={carrier}): expected fewer total block words (on {} vs off {})",
                    w_on.len(),
                    w_off.len()
                );
            }

            // Faulting `[r10 + rsi + 0x100]` at unmapped `bad_page()` (keep shifted index < 0x3000
            // so `bad_page() + rsi + 0x100` stays inside the 16 KiB PROT_NONE guard page, or
            // arbitrary values that fault on unmapped address):
            for (esi, rfl) in [
                (0u64, 0x202u64),
                (1, 0x202 | fl::CF | fl::OF | fl::AF),
                (0x12, 0x202 | fl::CF),
                (0x1f8, 0x202 | fl::AF),
                (0x8000_0000, 0x202),
                (0x4000_0001, 0x202 | fl::OF),
                (0xffff_ff81, 0x202 | fl::CF | fl::AF),
            ] {
                let init = |s: &mut Snap| {
                    s.rflags = rfl;
                    s.gpr[6] = esi; // RSI
                    s.gpr[7] = esi; // RDI (for aliased shape)
                };
                let (ex_i, _, _) = run_one(src, init, oracle_cfg());
                assert!(
                    matches!(ex_i, Exit::Fault(_)),
                    "{name}: expected guest fault for esi={esi:#x}, got {ex_i:?}"
                );
                check_diff(name, src, init, cfg_on);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Review Round 2c — Finding 5(a): i386 + nzcv_carrier + lazy_fault_flags
// ---------------------------------------------------------------------------

#[test]
fn i386_carrier_lazy_fault_flags_across_jcc_call_ret() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();
    if testkit::skip_i386() {
        return;
    }

    let w = testkit::window32();
    let mut cfg = s2_cfg(true, true, true, true);
    cfg.bits32 = true;
    let mut oracle = oracle_cfg();
    oracle.bits32 = true;

    let shapes: &[(&str, &str)] = &[
        (
            "i386_imul_jcc_fault",
            "imul %ecx, %eax; jz 1f; mov (%edi), %edx; jmp 2f; .skip 64; 1: mov (%edi), %esi; 2: nop",
        ),
        (
            "i386_shl_jcc_fault",
            "shl $4, %eax; jz 1f; mov (%edi), %edx; jmp 2f; .skip 64; 1: mov (%edi), %esi; 2: nop",
        ),
        (
            "i386_call_ret_imul_fault",
            "call 1f; mov (%edi), %edx; jmp 2f; 1: imul %ecx, %eax; ret; 2: nop",
        ),
        (
            "i386_call_ret_test_imm_fault",
            "call 1f; mov (%edi), %edx; jmp 2f; 1: test $1, %al; ret; 2: nop",
        ),
        (
            "i386_call_callee_shl_fault",
            "call 1f; jmp 2f; 1: shl $5, %eax; mov (%edi), %edx; ret; 2: nop",
        ),
    ];

    for &(name, body) in shapes {
        let obj = testkit::assemble(&format!(
            ".code32\n.globl _p\n_p:\n{}\n.globl _e\n_e:\n",
            body.replace("; ", "\n")
        ))
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let run32 = |c: Config, eax: u32, ecx: u32| -> (Exit, CpuState, u64) {
            // SAFETY: caller holds `testkit::lock()`, `w` is the 32-bit window.
            unsafe {
                std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
                std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
                std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000);
            }
            let _sm = (!c.interp_only).then(StatemapCheckGuard::enable);
            let e0 = jit::STATEMAP_EAGER.load(Relaxed);
            let mut emu = Emulator::with_config(Mode::Jit, c);
            emu.add_exit(w.code + code.len() as u64);
            let mut cpu = Box::new(CpuState::new());
            cpu.bits32 = 1;
            cpu.rip = w.code;
            cpu.gpr[0] = u64::from(eax);
            cpu.gpr[1] = u64::from(ecx);
            cpu.gpr[3] = w.data + 0x1000;
            cpu.gpr[4] = w.data + 0x8000;
            cpu.gpr[7] = 0x10; // unmapped fault address in 32-bit space
            cpu.set_rflags(0x202);
            cpu.mxcsr = 0x1f80;
            // SAFETY: code and stack live in `w`; `%edi = 0x10` raises a guest fault.
            let ex = unsafe { emu.run(&mut cpu) };
            let de = jit::STATEMAP_EAGER.load(Relaxed) - e0;
            (ex, *cpu, de)
        };
        for (eax, ecx) in [(0u32, 7u32), (1, 3), (0x7fff_ffff, 2), (0x8000_0001, 5)] {
            let (ei, ci, _) = run32(oracle, eax, ecx);
            let (ej, cj, de) = run32(cfg, eax, ecx);
            assert_eq!(de, 0, "{name} ({eax:#x},{ecx:#x}): STATEMAP_EAGER != 0");
            assert_eq!(ej, ei, "{name} ({eax:#x},{ecx:#x}): exit mismatch");
            assert!(
                matches!(ei, Exit::Fault(_)),
                "{name} ({eax:#x},{ecx:#x}): expected guest fault, got {ei:?}"
            );
            assert_eq!(cj.rip, ci.rip, "{name} ({eax:#x},{ecx:#x}): rip mismatch");
            assert_eq!(
                &cj.gpr[..8],
                &ci.gpr[..8],
                "{name} ({eax:#x},{ecx:#x}): gpr mismatch"
            );
            assert_eq!(
                cj.rflags() & fl::ARITH,
                ci.rflags() & fl::ARITH,
                "{name} ({eax:#x},{ecx:#x}): rflags {:#x} vs oracle {:#x}",
                cj.rflags(),
                ci.rflags(),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Review Round 2c — Finding 5(b): masked-zero immediate shifts ahead of fault
// ---------------------------------------------------------------------------

#[test]
fn masked_zero_immediate_shifts_ahead_of_fault() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    // Raw x86-64 encodings for immediate shifts whose masked count is 0 (`imm & 31 == 0` for
    // 32-bit, `imm & 63 == 0` for 64-bit): architectural flags and destination MUST be unchanged.
    let shifts: &[(&str, &str)] = &[
        ("shl32_imm32", ".byte 0xc1, 0xe0, 0x20"),
        ("shr32_imm32", ".byte 0xc1, 0xe8, 0x20"),
        ("sar32_imm32", ".byte 0xc1, 0xf8, 0x20"),
        ("shl64_imm64", ".byte 0x48, 0xc1, 0xe0, 0x40"),
        ("shr64_imm64", ".byte 0x48, 0xc1, 0xe8, 0x40"),
        ("sar64_imm64", ".byte 0x48, 0xc1, 0xf8, 0x40"),
    ];

    for carrier in [false, true] {
        let cfg = s2_cfg(true, true, true, carrier);
        for &(name, insn) in shifts {
            let direct = format!("{insn}; mov (%r10), %edx");
            let after_imul = format!("imul %ecx, %esi; {insn}; mov (%r10), %edx");
            for (eax, rfl) in [
                (0x8000_0001u64, 0x202u64),
                (0x0000_0000, 0x202 | fl::CF | fl::OF),
                (
                    0x1234_5678_9abc_def0,
                    0x202 | fl::ZF | fl::SF | fl::PF | fl::AF,
                ),
            ] {
                let init = |s: &mut Snap| {
                    s.gpr[0] = eax;
                    s.gpr[1] = 0x7fff_fff3;
                    s.gpr[6] = 0x8000_0005;
                    s.rflags = rfl;
                };
                let (ei, si, _) = run_one(&direct, init, oracle_cfg());
                assert!(matches!(ei, Exit::Fault(_)), "{name}: expected fault");
                assert_eq!(
                    si.rflags & fl::ARITH,
                    rfl & fl::ARITH,
                    "{name}: oracle itself must preserve flags on masked-zero shift"
                );
                check_diff(&format!("{name}_direct(c={carrier})"), &direct, init, cfg);
                check_diff(
                    &format!("{name}_after_imul(c={carrier})"),
                    &after_imul,
                    init,
                    cfg,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Review Round 2c — Finding 5(c): non-encodable High8 mask (`test $0x55, %ah`)
// ---------------------------------------------------------------------------

#[test]
fn test_imm_high8_nonencodable_mask_ahead_of_fault() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    // `0x55` and `0xa5` are non-encodable 32-bit ARM64 logical immediates, exercising
    // `flags2.rs:610-611` (`mov_imm(false, FOP, imm); and(false, FRES, FRES, FOP)`).
    let shapes: &[(&str, &str)] = &[
        (
            "hi8_0x55_nonfused_fault",
            "test $0x55, %ah; mov (%r10), %edx; jz 1f; xor %ecx, %ecx; 1: nop",
        ),
        (
            "hi8_0xa5_nonfused_fault",
            "test $0xa5, %ah; mov (%r10), %edx; js 1f; xor %ecx, %ecx; 1: nop",
        ),
        (
            "hi8_0x55_jcc_taken_fault",
            "test $0x55, %ah; jz 1f; xor %edx, %edx; jmp 2f; .skip 64; 1: mov (%r10), %edx; 2: nop",
        ),
        (
            "hi8_0xa5_jcc_fall_fault",
            "test $0xa5, %ah; js 1f; mov (%r10), %edx; jmp 2f; .skip 64; 1: xor %edx, %edx; 2: nop",
        ),
    ];

    for carrier in [false, true] {
        let cfg = s2_cfg(true, true, true, carrier);
        for &(name, src) in shapes {
            let obj = assemble(src);
            let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
            let (_, de) = translate_words(bytes, cfg);
            assert_eq!(de, 0, "{name}(c={carrier}): STATEMAP_EAGER != 0");
            for eax in [0x0000u64, 0x0100, 0x5500, 0x8000, 0xaa00, 0xff00] {
                check_diff(
                    &format!("{name}(c={carrier},eax={eax:#x})"),
                    src,
                    |s| s.gpr[0] = eax,
                    cfg,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Review Round 2c — Finding 5(d) & 4: `fused_br` with `fop_dirty` & both-live `xlate_jcc = false`
// ---------------------------------------------------------------------------

#[test]
fn fused_br_fop_dirty_and_both_live_xlate_jcc_off() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    let cfg = s2_cfg(true, true, true, false);

    // 1. `fused_br` with `fop_dirty = true` (`shr` puts `FS1` pending so `addl $1, (%rbx)` puts
    //    its result in `FOP`, setting `fop_dirty = true`; then `test $1, %al; jnz` enters
    //    `fused_br` with `fop_dirty = true`).
    let fop_dirty_both_dead = "\
        movl $-2, 4(%rbx); \
        jmp _fl; \
        .globl _fl; \
        _fl: \
        cmpl $-1, 4(%rbx); sete %cl; movb %cl, (%r13); \
        shr $4, %r12d; \
        addl $1, (%rbx); \
        test $1, %al; \
        jnz _ft; \
        xor %edx, %edx; jmp _fn; \
        _ft: \
        xor %edx, %edx; \
        _fn: \
        addl $1, 4(%rbx); \
        jnz _fl; \
        nop";
    check_suspend_untorn(
        "fused_br_fop_dirty_both_dead",
        fop_dirty_both_dead,
        cfg,
        false,
    );

    let fop_dirty_shapes: &[(&str, &str)] = &[
        (
            "fused_br_fop_dirty_fall_live",
            "shr $4, %r12d; addl $1, (%rbx); test $1, %al; jnz 1f; mov (%r10), %edx; jmp 2f; .skip 64; 1: xor %edx, %edx; 2: nop",
        ),
        (
            "fused_br_fop_dirty_taken_live",
            "shr $4, %r12d; addl $1, (%rbx); test $1, %al; jnz 1f; xor %edx, %edx; jmp 2f; .skip 64; 1: mov (%r10), %edx; 2: nop",
        ),
    ];
    for &(name, src) in fop_dirty_shapes {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (_, de) = translate_words(bytes, cfg);
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        for al in [0u64, 1, 2, 3] {
            check_diff(name, src, |s| s.gpr[0] = al, cfg);
        }
    }

    // 2. Both-live `fused_br` and one-live non-`jcc_sink` fallback / Layout (a) with
    //    `xlate_jcc = false` (exercises `fused_br` both-live `:13485`, non-`jcc_sink` `:13556`,
    //    and Layout (a) `:13715` pending-state bounds with `STATEMAP_EAGER == 0`).
    let both_live_shapes: &[(&str, &str)] = &[
        (
            "fused_br_both_live_test_imm",
            "test $1, %al; jz 1f; mov (%r10), %edx; jmp 2f; .skip 64; 1: mov (%r10), %ecx; 2: nop",
        ),
        (
            "fused_br_both_live_cmp_mem_zero",
            "movb %al, (%rbx); cmpb $0, (%rbx); je 1f; mov (%r10), %edx; jmp 2f; .skip 64; 1: mov (%r10), %ecx; 2: nop",
        ),
        (
            "fused_br_non_jcc_sink_taken_live",
            "test $1, %al; jz 1f; xor %edx, %edx; jmp 2f; .skip 64; 1: mov (%r10), %ecx; 2: nop",
        ),
        (
            "non_jcc_sink_layout_a_taken_live",
            "add %ecx, %eax; jz 1f; xor %edx, %edx; jmp 2f; .skip 64; 1: mov (%r10), %esi; 2: nop",
        ),
    ];
    for jcc_sink in [true, false] {
        let mut c = s2_cfg(true, jcc_sink, true, false);
        c.xlate_jcc = forced_lever("nzcv_carrier");
        for &(name, src) in both_live_shapes {
            let obj = assemble(src);
            let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
            let (_, de) = translate_words(bytes, c);
            assert_eq!(
                de, 0,
                "{name}(jcc_sink={jcc_sink},xlate_jcc={}): STATEMAP_EAGER != 0",
                c.xlate_jcc
            );
            for (eax, ecx) in [(0u64, 0u64), (1, 0), (0xffff_ffff, 1), (0x80, 0x80)] {
                check_diff(
                    &format!("{name}(jcc_sink={jcc_sink})"),
                    src,
                    |s| {
                        s.gpr[0] = eax;
                        s.gpr[1] = ecx;
                    },
                    c,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Review Round 2c — Finding 5(e) & Finding 3: carrier stand-downs & `imul_next_of` exactness
// ---------------------------------------------------------------------------

#[test]
fn carrier_standdowns_and_imul_next_of_exactness() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    // 1. Direct assertions for `063be57634`'s carrier stand-downs: `test r, r` and `cmp $0, r`
    //    stand down under `nzcv_carrier = true` so `ands FRES` / `subs FRES` keep host NZCV live
    //    with 0 extra `CMP`/`TST` words (`Rd == 31`) and exact fault-time RFLAGS.
    let is_cmp_or_tst = |w: u32| {
        let rd_zr = (w & 0x1f) == 31;
        let subs_reg = (w & 0x7f20_0000) == 0x6b00_0000;
        let subs_imm = (w & 0x7f80_0000) == 0x7100_0000;
        let ands_reg = (w & 0x7f20_0000) == 0x6a00_0000;
        let ands_imm = (w & 0x7f80_0000) == 0x7200_0000;
        rd_zr && (subs_reg || subs_imm || ands_reg || ands_imm)
    };
    let lazy_forced = forced_lever("lazy_fault_flags");
    for (name, src) in [
        (
            "carrier_standdown_test_self",
            "test %eax, %eax; je 1f; xor %edx, %edx; jmp 2f; .skip 64; 1: mov (%r10), %esi; 2: nop",
        ),
        (
            "carrier_standdown_cmp_zero",
            "cmp $0, %eax; je 1f; xor %edx, %edx; jmp 2f; .skip 64; 1: mov (%r10), %esi; 2: nop",
        ),
    ] {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let m = map_code(bytes);
        let cfg_on = s2_cfg(true, true, true, true);
        let cfg_off = s2_cfg(false, true, true, true);
        let (w_on, de_on) = translate_at(m, cfg_on);
        assert_eq!(de_on, 0, "{name}: STATEMAP_EAGER != 0");
        assert_eq!(
            w_on.iter().copied().filter(|&w| is_cmp_or_tst(w)).count(),
            0,
            "{name}: expected 0 CMP/TST compare words under carrier stand-down, got {w_on:#x?}"
        );
        if !lazy_forced {
            let (w_off, _) = translate_at(m, cfg_off);
            assert_eq!(
                w_on, w_off,
                "{name}: expected exact word-for-word carrier stand-down"
            );
        }
        for eax in [0u64, 1, 0x8000_0000, 0xffff_ffff] {
            check_diff(name, src, |s| s.gpr[0] = eax, cfg_on);
        }
    }

    // 2. Direct assertions for `imul_next_of`:
    //    - `jcc_sink = false, xlate_jcc = true`: Jcc runs `state_canon()`, so `imul_next_of` must
    //      NOT fire (`v8_codegen = true` emits exact same words as `v8_codegen = false`).
    //    - Finding 3 excluded cases under `jcc_sink = true, xlate_jcc = true`:
    //      (i) both-live block-end `Jcc`, (ii) non-steady self-loop `Jcc`, (iv) `Setcc`/`Cmov`
    //      clobbering `p.guests` (`%cl`/`%ecx`) must all emit exact same words as `v8_codegen = false`
    //      (saving the 3 wasted `smull+sxt+cmp+mov` vs `mul` words).
    let no_extra_cases: &[(&str, bool, &str)] = &[
        (
            "imul_next_of_jcc_sink_off",
            false,
            "imul %ecx, %eax; jo 1f; xor %edx, %edx; jmp 2f; .skip 64; 1: mov (%r10), %esi; 2: nop",
        ),
        (
            "imul_next_of_both_live_jcc",
            true,
            "imul %ecx, %eax; jo 1f; mov (%r10), %edx; jmp 2f; .skip 64; 1: mov (%r10), %esi; 2: nop",
        ),
        (
            "imul_next_of_non_steady_self_loop",
            true,
            "Lhead: add $1, %r8d; imul %ecx, %eax; jo Lhead; mov (%r10), %edx",
        ),
        (
            "imul_next_of_seto_clobbers_guests",
            true,
            "imul %ecx, %eax; seto %cl; mov (%r10), %edx",
        ),
        (
            "imul_next_of_cmovo_clobbers_guests",
            true,
            "imul %ecx, %eax; cmovo %edx, %ecx; mov (%r10), %esi",
        ),
    ];

    for &(name, jcc_sink, src) in no_extra_cases {
        let mut cfg_v8 = s2_cfg(true, jcc_sink, true, false);
        cfg_v8.xlate_jcc = true;
        let mut cfg_no_v8 = s2_cfg(true, jcc_sink, false, false);
        cfg_no_v8.xlate_jcc = true;
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let m = map_code(bytes);
        let (w_v8, de_v8) = translate_at(m, cfg_v8);
        assert_eq!(de_v8, 0, "{name}: STATEMAP_EAGER != 0");
        if !forced_lever("nzcv_carrier") {
            let (w_no_v8, de_no_v8) = translate_at(m, cfg_no_v8);
            assert_eq!(de_no_v8, 0, "{name} (v8=off): STATEMAP_EAGER != 0");
            assert_eq!(
                w_v8,
                w_no_v8,
                "{name}: imul_next_of emitted extra words when next insn forces f2_canon (v8={}w vs no_v8={}w)",
                w_v8.len(),
                w_no_v8.len()
            );
        }
        // Oracle-exact across overflowing & non-overflowing inputs (keep self-loop terminating).
        for (eax, ecx) in [(3u64, 5u64), (0x7fff_ffff, 1), (0x4000_0000, 1)] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[0] = eax;
                    s.gpr[1] = ecx;
                    s.gpr[2] = 0x1234;
                },
                cfg_v8,
            );
        }
        if name != "imul_next_of_non_steady_self_loop" {
            check_diff(
                &format!("{name}_overflow"),
                src,
                |s| {
                    s.gpr[0] = 0x7fff_ffff;
                    s.gpr[1] = 2;
                    s.gpr[2] = 0x1234;
                },
                cfg_v8,
            );
        }
    }

    // Positive checks: (a) `seto %dl` does NOT clobber `p.guests` (`EAX`/`ECX`) so `imul_next_of`
    // fires and saves `f2_canon()`, and (b) dirty YMM before `imul; jo` STILL keeps `jcc_sink` +
    // `imul_next_of` working cleanly because `ywb_begin(Jcc)`/`yflush()` runs before `jcc_sink_jcc`
    // without touching `f2` or NZCV.
    for (name, src) in [
        (
            "imul_next_of_seto_clean_dst",
            "imul %ecx, %eax; seto %dl; mov (%r10), %esi",
        ),
        (
            "imul_next_of_dirty_ymm_before_jo",
            "vpaddd %ymm1, %ymm0, %ymm0; imul %ecx, %eax; jo 1f; xor %edx, %edx; jmp 2f; .skip 64; 1: mov (%r10), %esi; 2: nop",
        ),
    ] {
        let mut cfg_v8 = s2_cfg(true, true, true, false);
        cfg_v8.xlate_jcc = true;
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (_, de) = translate_words(bytes, cfg_v8);
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        for (eax, ecx) in [(3u64, 5u64), (0x7fff_ffff, 2)] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[0] = eax;
                    s.gpr[1] = ecx;
                },
                cfg_v8,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Review Round 2d: NZCV-free `PEND_IMUL` emit & §3 oracle matrix
// ---------------------------------------------------------------------------

#[test]
fn pend_imul_nzcv_free_both_live_steady_fallsb_setcc_cmov() {
    smc::enable();
    fault::install();
    fault::install_guest_faults();
    let _g = testkit::lock();

    let carrier_forced = forced_lever("nzcv_carrier");

    // 1. Both-live `imul; jo` across `jcc_sink ∈ {false, true}` and `xlate_jcc ∈ {false, true}`
    //    (covers `f2_split` directly when `jcc_sink = false, xlate_jcc = false`), including
    //    `(100, 200)` (`OF = 0, FRES = 20000 != 0`) and `(0x8000_0000, 2)` (`OF = 1, FRES = 0`)
    //    where clobbering NZCV with `cmp_imm FRES, 0` inverts `JO`'s branch direction.
    let both_live_32 =
        "imul %edx, %r15d; jo 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop";
    let both_live_64 =
        "imul %rdx, %r15; jo 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop";
    let both_live_3op_imm = "imul $2, %r15d, %r14d; jo 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop";

    for jcc_sink in [false, true] {
        for xlate_jcc in [false, true] {
            let mut cfg = s2_cfg(true, jcc_sink, true, false);
            cfg.xlate_jcc = xlate_jcc || carrier_forced;
            for (name, src, pairs) in [
                (
                    "r2d_both_live_imul32_jo",
                    both_live_32,
                    &[
                        (100u64, 200u64),
                        (0x8000_0000, 2),
                        (0x7fff_ffff, 2),
                        (0xffff_ffff, 1),
                        (0, 1),
                        (1, 1),
                    ][..],
                ),
                (
                    "r2d_both_live_imul64_jo",
                    both_live_64,
                    &[
                        (100u64, 200u64),
                        (0x8000_0000_0000_0000, 2),
                        (0x7fff_ffff_ffff_ffff, 2),
                        (u64::MAX, 1),
                        (0, 1),
                        (1, 1),
                    ][..],
                ),
                (
                    "r2d_both_live_imul32_3op_imm_jo",
                    both_live_3op_imm,
                    &[
                        (100u64, 0u64),
                        (0x8000_0000, 0),
                        (0x7fff_ffff, 0),
                        (0xffff_ffff, 0),
                        (0, 0),
                    ][..],
                ),
            ] {
                let obj = assemble(src);
                let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
                let (_, de) = translate_words(bytes, cfg);
                assert_eq!(
                    de, 0,
                    "{name}(jcc_sink={jcc_sink},xlate_jcc={}): STATEMAP_EAGER != 0",
                    cfg.xlate_jcc
                );
                for &(a, b) in pairs {
                    check_diff(
                        &format!("{name}(js={jcc_sink},xj={})", cfg.xlate_jcc),
                        src,
                        |s| {
                            s.gpr[15] = a;
                            s.gpr[2] = b;
                        },
                        cfg,
                    );
                }
            }
        }
    }

    // 2. `LOOPSTEADY` (`steady_edge` Pass 1 -> steady Pass 2 -> fall-through `f2_exit(PEND_IMUL)`):
    //    `0x4000_0000 * 2 = 0x8000_0000` (OF=1, enters steady copy), `* 2 = 0` (OF=1, FRES=0,
    //    takes steady back-edge), `* 2 = 0` (OF=0, exits via `f2_exit(PEND_IMUL)` to fault).
    for (name, src, pairs) in [
        (
            "r2d_loopsteady_imul32_jo",
            "Lhead: mov (%rbx), %edx; imul %ecx, %eax; jo Lhead; mov (%r10), %esi",
            &[
                (0x4000_0000u64, 2u64),
                (0x8000_0000, 2),
                (0x8000_0000, 1),
                (3, 5),
                (0, 2),
            ][..],
        ),
        (
            "r2d_loopsteady_imul64_jo",
            "Lhead: mov (%rbx), %rdx; imul %rcx, %rax; jo Lhead; mov (%r10), %rsi",
            &[
                (0x4000_0000_0000_0000u64, 2u64),
                (0x8000_0000_0000_0000, 2),
                (3, 5),
                (0, 2),
            ][..],
        ),
    ] {
        let mut cfg = s2_cfg(true, true, true, false);
        cfg.loop_steady = true;
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (_, de) = translate_words(bytes, cfg);
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        for &(eax, ecx) in pairs {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[0] = eax;
                    s.gpr[1] = ecx;
                },
                cfg,
            );
        }
    }

    // 3. `FALLSB` internal `Jcc`s (`fallsb = true, fallsb_f2 = true`) after `PEND_IMUL`:
    //    back-to-back `jo; jo`, `jo; jz`, and single internal `jo` with live taken + fall edges.
    let fallsb_shapes: &[(&str, &str)] = &[
        (
            "r2d_fallsb_imul32_jo_fall_fault",
            "imul %ecx, %eax; jo 1f; mov (%r10), %edx; jmp 2f; .skip 64; 1: mov (%r10), %esi; 2: nop",
        ),
        (
            "r2d_fallsb_imul32_jo_jo",
            "imul %ecx, %eax; jo 1f; jo 2f; mov (%r10), %edx; jmp 3f; .skip 64; 1: mov (%r10), %esi; jmp 3f; 2: mov (%r10), %edi; 3: nop",
        ),
        (
            "r2d_fallsb_imul32_jo_jz",
            "imul %ecx, %eax; jo 1f; jz 2f; mov (%r10), %edx; jmp 3f; .skip 64; 1: mov (%r10), %esi; jmp 3f; 2: mov (%r10), %edi; 3: nop",
        ),
    ];
    let mut fcfg = s2_cfg(true, true, true, false);
    fcfg.fallsb = true;
    fcfg.fallsb_f2 = true;
    for &(name, src) in fallsb_shapes {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (_, de) = translate_words(bytes, fcfg);
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        for (eax, ecx) in [(100u64, 200u64), (0x8000_0000, 2), (0x7fff_ffff, 2), (0, 1)] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[0] = eax;
                    s.gpr[1] = ecx;
                },
                fcfg,
            );
        }
    }

    // 4. `Setcc` and `Cmov` consumers after pending `IMUL` (aliased, unaliased, 64-bit, mem-src;
    //    both `OF`-only and non-`OF` conditions) ahead of a faulting load.
    let consumers: &[(&str, &str)] = &[
        (
            "r2d_imul32_seto_fault",
            "imul %ecx, %eax; seto %dl; mov (%r10), %esi",
        ),
        (
            "r2d_imul32_setz_fault",
            "imul %ecx, %eax; setz %dl; mov (%r10), %esi",
        ),
        (
            "r2d_imul32_cmovo_fault",
            "imul %ecx, %eax; cmovo %r8d, %edx; mov (%r10), %esi",
        ),
        (
            "r2d_imul64_cmovno_fault",
            "imul %rcx, %rax; cmovno %r8, %rdx; mov (%r10), %rsi",
        ),
        (
            "r2d_imul32_cmovs_fault",
            "imul %ecx, %eax; cmovs %r8d, %edx; mov (%r10), %esi",
        ),
        (
            "r2d_imul32_aliased_cmovo_fault",
            "mov %edi, %eax; imul %ecx, %eax; cmovo %r8d, %edx; mov (%r10), %esi",
        ),
        (
            "r2d_imul32_mem_src_seto_fault",
            "mov %ecx, (%rbx); imul (%rbx), %eax; seto %dl; mov (%r10), %esi",
        ),
    ];
    let ccfg = s2_cfg(true, true, true, false);
    for &(name, src) in consumers {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (_, de) = translate_words(bytes, ccfg);
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        for (a, b) in [
            (100u64, 200u64),
            (0x8000_0000, 2),
            (0x7fff_ffff, 2),
            (0xffff_ffff, 1),
            (0, 1),
        ] {
            check_diff(
                name,
                src,
                |s| {
                    s.gpr[0] = a;
                    s.gpr[7] = a;
                    s.gpr[1] = b;
                    s.gpr[2] = 0x1111_2222;
                    s.gpr[8] = 0x3333_4444;
                },
                ccfg,
            );
        }
    }
}
