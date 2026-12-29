//! OPT-OCTANE-FLAGS S1 (`Config::jcc_sink`): block-ending Jcc sinks a pending FLAGS2
//! record to the edge that reads flags when at most one edge does, passing `statemap::check` on
//! the first pass (`STATEMAP_EAGER == 0`), matching the interpreter on every normal and faulting
//! edge, and standing down word-for-word under `Config::nzcv_carrier`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use vmmate_x86::flags::FlagState;
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Snap};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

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
        // SAFETY: fresh anonymous mapping with PROT_NONE so every access faults.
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
    // SAFETY: anonymous RW mapping for one test snippet; leaked so SMC memos stay valid.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    // SAFETY: `p` is 16 KiB writable and `bytes` fits within one page.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len()) };
    p as u64
}

fn base_cfg(jcc_sink: bool, carrier: bool) -> Config {
    let mut c = Config::default()
        .with_levers("every,ic,fault_flags,statemap,flags2,flagx,rmw_pend")
        .expect("levers");
    c.jcc_sink = jcc_sink;
    c.nzcv_carrier = carrier;
    c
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

fn oracle_cfg() -> Config {
    Config {
        interp_only: true,
        ..Config::default()
    }
}

fn first_bcond(w: &[u32]) -> usize {
    w.iter()
        .position(|&x| x & 0xff00_0010 == 0x5400_0000)
        .expect("expected a B.cond instruction")
}

fn carrier_forced() -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"))
}

fn jcc_sink_forced() -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "jcc_sink"))
}

fn lazy_forced() -> bool {
    std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "lazy_fault_flags"))
}

/// Layout (a): fall-through overwrites flags before any fault; taken edge reads flags or faults.
/// Under `jcc_sink`, the pending FLAGS2 record moves past the B.cond onto the taken edge alone,
/// with zero eager statemap retranslations.
#[test]
fn layout_a_sinks_record_past_bcond_with_zero_eager() {
    let _g = testkit::lock();
    let cases = [
        (
            "add + jz -> taken faults",
            "add %esi, %edi; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: mov (%r10), %eax; 9: nop",
        ),
        (
            "cmp + jb -> taken reads CF",
            "cmp %esi, %edi; jb 1f; add $1, %eax; jmp 9f; .skip 64; 1: adc $0, %eax; 9: nop",
        ),
        (
            "test8 + jz -> taken faults",
            "test $1, %al; jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop",
        ),
    ];
    for (name, src) in cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, de_off) = translate_words(bytes, base_cfg(false, false));
        let (w_on, de_on) = translate_words(bytes, base_cfg(true, false));
        assert_eq!(de_off, 0, "{name}: off had eager retries");
        assert_eq!(de_on, 0, "{name}: on had eager retries");
        if !carrier_forced() && !jcc_sink_forced() {
            assert!(
                first_bcond(&w_on) < first_bcond(&w_off),
                "{name}: expected B.cond earlier with jcc_sink (on {} vs off {}); words on={w_on:08x?} off={w_off:08x?}",
                first_bcond(&w_on),
                first_bcond(&w_off),
            );
        }
    }
}

/// Layout (b): fall-through reads flags or faults; taken edge overwrites flags before any fault.
/// Under `jcc_sink`, the branch is inverted so taken falls into `slot(target)` without paying the
/// pending record and without an extra unconditional branch, with zero eager retries.
#[test]
fn layout_b_sinks_record_to_fallthrough_with_zero_eager() {
    let _g = testkit::lock();
    let cases = [
        (
            "add + jnz -> fall faults",
            "add %esi, %edi; jnz 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: xor %eax, %eax; 9: nop",
        ),
        (
            "cmp + mov + je -> fall faults",
            "cmp %esi, %edi; mov %ecx, %edx; je 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: xor %eax, %eax; 9: nop",
        ),
        (
            "add + jnz -> fall reads CF",
            "add %esi, %edi; jnz 1f; adc $0, %eax; jmp 9f; .skip 64; 1: xor %eax, %eax; 9: nop",
        ),
    ];
    for (name, src) in cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (w_off, de_off) = translate_words(bytes, base_cfg(false, false));
        let (w_on, de_on) = translate_words(bytes, base_cfg(true, false));
        assert_eq!(de_off, 0, "{name}: off had eager retries");
        assert_eq!(de_on, 0, "{name}: on had eager retries");
        if !carrier_forced() && !jcc_sink_forced() {
            assert!(
                first_bcond(&w_on) < first_bcond(&w_off),
                "{name}: expected B.cond earlier with jcc_sink (on {} vs off {})",
                first_bcond(&w_on),
                first_bcond(&w_off),
            );
            // (inverted layout (b) omits the extra `B.al` jump before the taken slot)
            assert!(
                !w_on.iter().any(|&x| x & 0xff00_001f == 0x5400_000e),
                "{name}: unexpected B.al in inverted Layout (b): {w_on:08x?}",
            );
        }
    }
}

/// Both edges dead (`live_in == 0` on both, intervening `mov` defeats `elide`): neither edge pays
/// `f2_emit`, zero eager retries, and exact state on both edges.
#[test]
fn both_dead_drops_pending_record_with_zero_eager() {
    let _g = testkit::lock();
    let src = "add %esi, %edi; mov %ecx, %edx; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; \
               1: xor %ebx, %ebx; 9: nop";
    let obj = assemble(src);
    let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
    let (w_off, _) = translate_words(bytes, base_cfg(false, false));
    let (w_on, de_on) = translate_words(bytes, base_cfg(true, false));
    assert_eq!(de_on, 0, "both-dead had eager retries");
    if !carrier_forced() && !jcc_sink_forced() {
        assert!(
            w_on.len() < w_off.len(),
            "expected fewer words when both edges are flag-dead (on {} vs off {})",
            w_on.len(),
            w_off.len(),
        );
    }
}

/// Differential execution against the interpreter on both taken and fall-through edges, covering
/// Layout (a), Layout (b), both-dead, both-live, RMWPEND (`FOP` marker), and conditions that
/// force `f2_canon()` (`jp` parity, `ja` after `add`), including exact fault-time EFLAGS.
#[test]
fn jcc_sink_matches_interpreter_on_all_edges_and_faults() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    type DiffCase<'a> = (&'a str, &'a str, &'a [(u64, u64, u64)], Option<Fault>);
    let cases: &[DiffCase<'_>] = &[
        (
            "layout_a_fault_taken",
            "add %esi, %edi; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: mov (%r10), %eax; 9: nop",
            &[(0, 0, 0), (5, 7, 0), (0xffff_ffff, 1, 0)],
            None,
        ),
        (
            "layout_a_cf_taken",
            "cmp %esi, %edi; jb 1f; add $1, %eax; jmp 9f; .skip 64; 1: adc $0, %eax; 9: nop",
            &[(1, 3, 10), (5, 3, 10), (3, 3, 10)],
            None,
        ),
        (
            "layout_b_fault_fall",
            "cmp %esi, %edi; je 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: xor %eax, %eax; 9: nop",
            &[(7, 7, 0), (7, 9, 0), (0x8000_0000, 1, 0)],
            None,
        ),
        (
            "layout_b_cf_fall",
            "add %esi, %edi; jnz 1f; adc $0, %eax; jmp 9f; .skip 64; 1: xor %eax, %eax; 9: nop",
            &[(0, 0, 1), (0xffff_ffff, 1, 1), (3, 4, 1)],
            None,
        ),
        (
            "both_dead_mov",
            "add %esi, %edi; mov %ecx, %edx; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
            &[(0, 0, 42), (3, 4, 42)],
            None,
        ),
        (
            "both_live_fault",
            "cmp %esi, %edi; je 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: mov (%r10), %ebx; 9: nop",
            &[(5, 5, 0), (5, 9, 0)],
            Some(Fault::PageFault),
        ),
        (
            "rmw_pend_layout_a",
            "add %eax, (%rbx); jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop",
            &[(0, 0, 0), (7, 0, 0)],
            None,
        ),
        (
            "rmw_pend_layout_b",
            "add %eax, (%rbx); jnz 1f; mov (%r10), %ecx; jmp 9f; .skip 64; 1: xor %ecx, %ecx; 9: nop",
            &[(0, 0, 0), (7, 0, 0)],
            None,
        ),
        (
            "f2_canon_parity_jp",
            "add %esi, %edi; jp 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: mov (%r10), %eax; 9: nop",
            &[(0, 3, 0), (0, 1, 0)],
            None,
        ),
        (
            "f2_canon_add_ja",
            "add %esi, %edi; ja 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: mov (%r10), %eax; 9: nop",
            &[(0xffff_ffff, 1, 0), (0xffff_ffff, 2, 0), (1, 2, 0)],
            None,
        ),
    ];

    for &(name, src, inputs, expected_fault) in cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let (_, de) = translate_words(bytes, base_cfg(true, false));
        assert_eq!(de, 0, "{name}: eager retries != 0");
        for &(rdi, rsi, rax) in inputs {
            let init = |s: &mut Snap| {
                s.gpr[0] = rax;
                s.gpr[1] = 0x1234;
                s.gpr[6] = rsi;
                s.gpr[7] = rdi;
            };
            let (ei, si, ripi) = run_one(src, init, oracle_cfg());
            if let Some(f) = expected_fault {
                assert_eq!(ei, Exit::Fault(f), "{name}: oracle expected {f:?}");
            }
            for (tag, cfg) in [
                ("sink_on", base_cfg(true, false)),
                ("sink_on_carrier", base_cfg(true, true)),
            ] {
                let (ej, sj, ripj) = run_one(src, init, cfg);
                assert_eq!(ej, ei, "{name} [{tag}] ({rdi:#x},{rsi:#x}): exit");
                assert_eq!(ripj, ripi, "{name} [{tag}] ({rdi:#x},{rsi:#x}): rip");
                assert_eq!(sj.gpr, si.gpr, "{name} [{tag}] ({rdi:#x},{rsi:#x}): gpr");
                let mask = if matches!(ei, Exit::Fault(_)) {
                    fl::ARITH
                } else {
                    fl::ARITH & !fl::AF
                };
                assert_eq!(
                    sj.rflags & mask,
                    si.rflags & mask,
                    "{name} [{tag}] ({rdi:#x},{rsi:#x}): rflags {:#x} vs oracle {:#x}",
                    sj.rflags,
                    si.rflags,
                );
            }
        }
    }
}

/// Corrections 4 & 5: `Config::default()` leaves both switches off, `jcc_sink` stands down
/// word-for-word under `Config::nzcv_carrier` (when the host has FEAT_FlagM), and main's
/// `xlate_jcc: false` Layout (b) path remains untouched.
#[test]
fn jcc_sink_stands_down_under_carrier() {
    let _g = testkit::lock();
    let def = Config::default();
    assert!(
        !def.jcc_sink && !def.v8_codegen,
        "Config::default() must leave jcc_sink and v8_codegen off"
    );
    let samples = [
        "add %esi, %edi; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: mov (%r10), %eax; 9: nop",
        "add %esi, %edi; jnz 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: xor %eax, %eax; 9: nop",
        "add %esi, %edi; mov %ecx, %edx; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
    ];
    if jit::has_flagm() {
        for src in samples {
            let obj = assemble(src);
            let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
            let m = map_code(bytes);
            let (w_off, _) = translate_at(m, base_cfg(false, true));
            let (w_on, _) = translate_at(m, base_cfg(true, true));
            assert_eq!(
                w_on, w_off,
                "jcc_sink changed words under nzcv_carrier for: {src}"
            );
        }
    }
    if !carrier_forced() && !jcc_sink_forced() {
        let obj = assemble(samples[1]);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let m = map_code(bytes);
        let mut off_no_xj = base_cfg(false, false);
        off_no_xj.xlate_jcc = false;
        let e0 = jit::STATEMAP_EAGER.load(Relaxed);
        let j = SharedJit::new(off_no_xj);
        let mut g = j.lock();
        jit::test_translate_code(&mut g, m).expect("translation");
        if !lazy_forced() {
            assert!(
                jit::STATEMAP_EAGER.load(Relaxed) > e0,
                "expected main's xlate_jcc=false Layout (b) to remain untouched (eager retry)"
            );
        } else {
            // Under `lazy_fault_flags`, Finding 2 adds the pending bound on non-`jcc_sink`
            // Layout (b) so `xlate_jcc=false` passes `statemap::check` with 0 eager retries.
            assert_eq!(
                jit::STATEMAP_EAGER.load(Relaxed),
                e0,
                "expected lazy_fault_flags Layout (b) bound to eliminate eager retry"
            );
        }
    }
}

/// Correction 4: `VMMATE_X86_LEVERS_FORCE=nzcv_carrier` makes `jcc_sink: true` stand down
/// word-for-word to `jcc_sink: false` (on FlagM hosts where the carrier is active).
#[test]
fn jcc_sink_stands_down_under_env_forced_carrier() {
    if !jit::has_flagm() {
        return;
    }
    if std::env::var_os("VMMATE_S1_CARRIER_CHILD").is_some() {
        let _g = testkit::lock();
        let src =
            "add %esi, %edi; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: mov (%r10), %eax; 9: nop";
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let m = map_code(bytes);
        let (w_off, _) = translate_at(m, base_cfg(false, false));
        let (w_on, _) = translate_at(m, base_cfg(true, false));
        assert_eq!(
            w_on, w_off,
            "jcc_sink changed words under VMMATE_X86_LEVERS_FORCE=nzcv_carrier"
        );
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let st = std::process::Command::new(exe)
        .arg("--exact")
        .arg("jcc_sink_stands_down_under_env_forced_carrier")
        .env("VMMATE_S1_CARRIER_CHILD", "1")
        .env("VMMATE_X86_LEVERS_FORCE", "nzcv_carrier")
        .status()
        .expect("spawn child");
    assert!(st.success(), "env-forced carrier child failed");
}

/// Real `p.names(FOP)` (`rmw_res() == FOP`) across JCC_SINK Layout (a), Layout (b), and both-dead:
/// a prior pending `add %esi, %edi` (`q.names(FS1)`) forces `add %eax, (%rbx)` to store its sum
/// (`8`, decoding as `SAR size 0`) in `FOP`. A safe point on the dead exit verifies `FOP` is reset
/// to `MATERIALIZED` (`FlagState::rflags()` does not panic), and the live edge matches the oracle.
#[test]
fn rmw_pend_fop_named_all_jcc_sink_layouts() {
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

    let cases = [
        (
            "fop_layout_a_dead_fall",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; movb $1, (%r11); jz 1f; \
             xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop",
            8u64,
            0u64,
        ),
        (
            "fop_layout_b_dead_taken",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; movb $1, (%r11); jnz 1f; \
             mov (%r10), %edx; jmp 9f; .skip 64; 1: xor %ecx, %ecx; 9: nop",
            8u64,
            0u64,
        ),
        (
            "fop_two_step_dead_fall",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; add %eax, %edx; movb $1, (%r11); \
             jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %edx; 9: nop",
            8u64,
            0u64,
        ),
        (
            "fop_two_step_layout_b_dead_taken",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; add %eax, %edx; movb $1, (%r11); \
             jnz 1f; mov (%r10), %edx; jmp 9f; .skip 64; 1: xor %ecx, %ecx; 9: nop",
            8u64,
            0u64,
        ),
        (
            "fop_two_step_both_dead",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; add %eax, %edx; movb $1, (%r11); \
             jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
            8u64,
            0u64,
        ),
        (
            "fop_both_dead",
            "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; movb $1, (%r11); jz 1f; \
             xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
            8u64,
            0u64,
        ),
    ];
    let w = testkit::window();
    let mut errs = Vec::new();
    for (name, src, dead_eax, live_eax) in cases {
        let obj = assemble(src);
        let code = &obj.text[obj.sym("p")..obj.sym("e")];
        let m = map_code(code);
        let (_, de) = translate_at(m, base_cfg(true, false));
        assert_eq!(de, 0, "{name}: eager retries");

        *SEEN_FLAGS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        SEEN_HITS.store(0, SeqCst);
        // SAFETY: `w.data` is RW and owned under `testkit::lock()`.
        unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000) };
        let j = SharedJit::new(base_cfg(true, false));
        j.lock().add_exit(m + code.len() as u64);
        let mut th = JitThread::new(j);
        let mut s = Snap {
            rflags: 0x202,
            mxcsr: 0x1f80,
            ..Snap::default()
        };
        s.gpr[0] = dead_eax;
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
            "{name}: dead exit"
        );
        assert!(
            SEEN_HITS.load(SeqCst) > 0,
            "{name}: safe point did not fire"
        );
        let saved = SEEN_FLAGS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expect("captured flags");
        if std::panic::catch_unwind(|| saved.rflags()).is_err() {
            errs.push(format!(
                "{name}: FlagState::rflags() panicked on FOP={:#x}",
                saved.op
            ));
            continue;
        }
        if carrier_forced() && jit::has_flagm() {
            let (kind, size) = (saved.op & 0xff, saved.op >> 8);
            assert!(
                saved.op == 0 || (kind <= vmmate_x86::flags::SBB && matches!(size, 1 | 2 | 4 | 8)),
                "{name}: stood down under the carrier: expected a well-formed record in FOP at dead exit, got {:#x}",
                saved.op
            );
        } else if saved.op != 0 {
            errs.push(format!(
                "{name}: expected MATERIALIZED (0) in FOP at dead exit, got {:#x}",
                saved.op
            ));
            continue;
        }

        let src_plain = src.replace("movb $1, (%r11); ", "");
        let init = |s: &mut Snap| {
            s.gpr[0] = live_eax;
            s.gpr[6] = 3;
            s.gpr[7] = 5;
        };
        let (ei, si, ripi) = run_one(&src_plain, init, oracle_cfg());
        let (ej, sj, ripj) = run_one(&src_plain, init, base_cfg(true, false));
        assert_eq!(ej, ei, "{name} live: exit");
        assert_eq!(ripj, ripi, "{name} live: rip");
        assert_eq!(sj.gpr, si.gpr, "{name} live: gpr");
        let mask = if matches!(ei, Exit::Fault(_)) {
            fl::ARITH
        } else {
            fl::ARITH & !fl::AF
        };
        assert_eq!(sj.rflags & mask, si.rflags & mask, "{name} live: rflags");
    }
    assert!(errs.is_empty(), "FOP failures:\n{}", errs.join("\n"));
}

/// OPT-OCTANE S-1b: translating V8-shaped block-ending Jcc patterns with
/// `jcc_sink` + `v8_codegen` on must not inflate `ahead`, `dry_reads` or `dry_bytes`
/// beyond the switch-off translation (both cold and warm memos, with and without `track_reads`).
#[test]
fn s1b_jcc_sink_lookahead_and_dry_reads_match_switch_off() {
    let _g = testkit::lock();
    let cases = [
        (
            "layout_a_taken_faults",
            "add %esi, %edi; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: mov (%r10), %eax; 9: nop",
            true,
        ),
        (
            "layout_a_taken_reads_cf",
            "cmp %esi, %edi; jb 1f; add $1, %eax; jmp 9f; .skip 64; 1: adc $0, %eax; 9: nop",
            true,
        ),
        (
            "layout_b_fall_faults",
            "add %esi, %edi; jnz 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: xor %eax, %eax; 9: nop",
            true,
        ),
        (
            "layout_b_fall_reads_cf",
            "add %esi, %edi; jnz 1f; adc $0, %eax; jmp 9f; .skip 64; 1: xor %eax, %eax; 9: nop",
            true,
        ),
        (
            "both_dead",
            "add %esi, %edi; mov %ecx, %edx; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
            true,
        ),
        (
            "both_live",
            "add %esi, %edi; jz 1f; adc $0, %eax; jmp 9f; .skip 64; 1: adc $0, %ebx; 9: nop",
            true,
        ),
        (
            "both_live_xlate_jcc_off",
            "add %esi, %edi; jz 1f; adc $0, %eax; jmp 9f; .skip 64; 1: adc $0, %ebx; 9: nop",
            false,
        ),
        (
            "test8_layout_a",
            "test $1, %al; jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop",
            true,
        ),
    ];

    let measure = |m: u64, on: bool, xlate_jcc: bool, track_reads: bool, warm: bool| {
        let mut cfg = base_cfg(on, false);
        cfg.v8_codegen = on;
        cfg.xlate_jcc = xlate_jcc;
        let j = SharedJit::new(cfg);
        let mut g = j.lock();
        if warm {
            let _ = jit::test_translate_lookahead(&mut g, m, track_reads).expect("warmup");
        }
        let (_w, ahead, reads, bytes) =
            jit::test_translate_lookahead(&mut g, m, track_reads).expect("translate");
        (ahead, reads, bytes)
    };

    for (name, src, xlate_jcc) in cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let m = map_code(bytes);
        for track_reads in [false, true] {
            for warm in [false, true] {
                let off = measure(m, false, xlate_jcc, track_reads, warm);
                let on = measure(m, true, xlate_jcc, track_reads, warm);
                if xlate_jcc {
                    assert_eq!(
                        on, off,
                        "{name} (xlate_jcc={xlate_jcc}, track_reads={track_reads}, warm={warm}): S-1 on (ahead, dry_reads, dry_bytes) = {on:?} vs off = {off:?}"
                    );
                } else {
                    // With `xlate_jcc = false`, switch-off calls `f2_split` (`live_in` again)
                    // while S-1b reuses the block-end liveness booleans, so `on <= off`.
                    assert!(
                        on.0 <= off.0 && on.1 <= off.1 && on.2 <= off.2,
                        "{name} (xlate_jcc={xlate_jcc}, track_reads={track_reads}, warm={warm}): S-1 on (ahead, dry_reads, dry_bytes) = {on:?} inflated over off = {off:?}"
                    );
                }
                if track_reads {
                    assert!(
                        on.1 > 0,
                        "{name} (xlate_jcc={xlate_jcc}, warm={warm}): expected dry_reads > 0 when track_reads=true, got {on:?}"
                    );
                }
            }
        }
    }
}

/// OPT-OCTANE S-1b: compile-time fix must leave emitted A64 words byte-identical
/// to `139be19ffe` across S-1 (`jcc_sink` + `v8_codegen`) block shapes (masking only the 16-bit
/// guest-RIP immediates in `MOVZ/MOVK X16` inside link/safe-point stubs, which depend on `mmap`
/// address).
#[test]
fn s1b_emitted_words_byte_identical() {
    let _g = testkit::lock();
    if carrier_forced() {
        return;
    }
    let mask_x16_imm = |w: &[u32]| -> Vec<u32> {
        w.iter()
            .map(|&x| {
                if x & 0xdf80_001f == 0xd280_0010 {
                    x & !(0xffff << 5)
                } else {
                    x
                }
            })
            .collect()
    };
    let cases: &[(&str, &str, &[u32])] = &[
        (
            // +1 movz FOP on jcc_sink dead edge and cold dead-exit X17 tags
            "layout_a_taken_faults",
            "add %esi, %edi; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: mov (%r10), %eax; 9: nop",
            &[
                0x39432390, 0x350002d0, 0x2a1a03e6, 0x2b19035a, 0x54000060, 0xd280000d, 0x14000005,
                0xd280802d, 0x2a1a03ee, 0x2a1903e7, 0x14000007, 0xd2800010, 0xf2a00010, 0xf2c00010,
                0x10ffff11, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0x10fffed1,
                0xb2400231, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0xd2900011, 0x00000000,
            ],
        ),
        (
            // +1 movz FOP on jcc_sink dead edge and cold dead-exit X17 tags
            "layout_b_fall_faults",
            "add %esi, %edi; jnz 1f; mov (%r10), %eax; jmp 9f; .skip 64; 1: xor %eax, %eax; 9: nop",
            &[
                0x39432390, 0x350002d0, 0x2a1a03e6, 0x2b19035a, 0x54000060, 0xd280000d, 0x14000005,
                0xd280802d, 0x2a1a03ee, 0x2a1903e7, 0x14000007, 0xd2800010, 0xf2a00010, 0xf2c00010,
                0x10ffff11, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0x10fffed1,
                0xb2400231, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0xd2900011, 0x00000000,
            ],
        ),
        (
            // Cold dead-exit X17 tags
            "both_dead",
            "add %esi, %edi; mov %ecx, %edx; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
            &[
                0x39432390, 0x35000270, 0x2a1a03e6, 0x2b19035a, 0x2a0003e1, 0x54000040, 0x14000002,
                0x14000007, 0xd2800010, 0xf2a00010, 0xf2c00010, 0x10ffff71, 0xb2410631, 0x00000000,
                0xd2800010, 0xf2a00010, 0xf2c00010, 0x10fffed1, 0xb2410631, 0x00000000, 0xd2800010,
                0xf2a00010, 0xf2c00010, 0xd2900011, 0x00000000,
            ],
        ),
        (
            // Cold dead-exit X17 tag
            "both_live",
            "add %esi, %edi; jz 1f; adc $0, %eax; jmp 9f; .skip 64; 1: adc $0, %ebx; 9: nop",
            &[
                0x39432390, 0x350002b0, 0x2a1a03e6, 0x2b19035a, 0xd280802d, 0x2a1a03ee, 0x2a1903e7,
                0x54000040, 0x14000002, 0x14000007, 0xd2800010, 0xf2a00010, 0xf2c00010, 0x10ffff71,
                0xb2400231, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0x10fffed1, 0xb2400231,
                0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0xd2900011, 0x00000000,
            ],
        ),
        (
            // +1 movz FOP on jcc_sink dead edge and cold dead-exit X17 tag
            "rmw_pend_layout_a",
            "addl $1, (%rbx); mov %ecx, %edx; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: mov (%r10), %eax; 9: nop",
            &[
                0x39432390, 0x35000330, 0xb8400369, 0x3100052b, 0xb800036b, 0x2a0903e6, 0x2a0b03ee,
                0x2a0003e1, 0x54000060, 0xd280000d, 0x14000004, 0xd280802d, 0xd2800027, 0x14000007,
                0xd2800010, 0xf2a00010, 0xf2c00010, 0x10ffff31, 0xb2410631, 0x00000000, 0xd2800010,
                0xf2a00010, 0xf2c00010, 0x10fffed1, 0xb2400231, 0x00000000, 0xd2800010, 0xf2a00010,
                0xf2c00010, 0xd2800011, 0x00000000,
            ],
        ),
        (
            // Cold dead-exit X17 tags
            "v8_s3_1_imul_jo",
            "imul %ecx, %eax; jo 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
            &[
                0x39432390, 0x35000290, 0x9b207d0b, 0x93407d71, 0xeb0b023f, 0x2a0b03e8, 0x54000041,
                0x14000002, 0x14000007, 0xd2800010, 0xf2a00010, 0xf2c00010, 0x10ffff71, 0xb2410631,
                0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0x10fffed1, 0xb2410631, 0x00000000,
                0xd2800010, 0xf2a00010, 0xf2c00010, 0xd2900011, 0x00000000,
            ],
        ),
        (
            // +1 movz FOP on jcc_sink dead edge and cold dead-exit X17 tags
            "v8_s3_2_test8_layout_a",
            "test $1, %al; jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: mov (%r10), %ecx; 9: nop",
            &[
                0x39432390, 0x35000270, 0x7200010e, 0x54000060, 0xd280000d, 0x14000003, 0xd280206d,
                0x14000007, 0xd2800010, 0xf2a00010, 0xf2c00010, 0x10ffff51, 0xb2410631, 0x00000000,
                0xd2800010, 0xf2a00010, 0xf2c00010, 0x10fffed1, 0xb2400231, 0x00000000, 0xd2800010,
                0xf2a00010, 0xf2c00010, 0xd2900011, 0x00000000,
            ],
        ),
        (
            // Cold dead-exit X17 tags
            "v8_s3_3_tbz",
            "test $1, %eax; jnz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
            &[
                0x39432390, 0x35000210, 0x37000048, 0x14000002, 0x14000007, 0xd2800010, 0xf2a00010,
                0xf2c00010, 0x10ffff71, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010,
                0x10fffed1, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0xd2900011,
                0x00000000,
            ],
        ),
        (
            // Cold dead-exit X17 tags
            "and_jcc_elided",
            "and %esi, %edi; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
            &[
                0x39432390, 0x35000230, 0x6a19035a, 0x54000040, 0x14000002, 0x14000007, 0xd2800010,
                0xf2a00010, 0xf2c00010, 0x10ffff71, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010,
                0xf2c00010, 0x10fffed1, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010,
                0xd2900011, 0x00000000,
            ],
        ),
        (
            // Cold dead-exit X17 tags
            "sub_jcc_elided",
            "sub %esi, %edi; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
            &[
                0x39432390, 0x35000230, 0x6b19035a, 0x54000040, 0x14000002, 0x14000007, 0xd2800010,
                0xf2a00010, 0xf2c00010, 0x10ffff71, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010,
                0xf2c00010, 0x10fffed1, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010,
                0xd2900011, 0x00000000,
            ],
        ),
        (
            // Cold dead-exit X17 tags
            "add_jcc_elided",
            "add %esi, %edi; jz 1f; xor %eax, %eax; jmp 9f; .skip 64; 1: xor %ebx, %ebx; 9: nop",
            &[
                0x39432390, 0x35000230, 0x2b19035a, 0x54000040, 0x14000002, 0x14000007, 0xd2800010,
                0xf2a00010, 0xf2c00010, 0x10ffff71, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010,
                0xf2c00010, 0x10fffed1, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010,
                0xd2900011, 0x00000000,
            ],
        ),
    ];
    for &(name, src, want) in cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let mut cfg = base_cfg(true, false);
        cfg.v8_codegen = true;
        let (w, de) = translate_words(bytes, cfg);
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        if !lazy_forced() {
            assert_eq!(
                mask_x16_imm(&w),
                want,
                "{name}: emitted words changed from 139be19ffe"
            );
        } else {
            assert!(
                !w.is_empty(),
                "{name}: expected non-empty translation under lazy_fault_flags"
            );
        }
    }

    let fallsb_cases: &[(&str, &str, &[u32])] = &[
        (
            // Cold dead-exit X17 tags
            "fallsb_superblock_s3_3",
            "test $1, %al; jz 1f; add $1, %edx; xor %ecx, %ecx; ret; .skip 64; 1: xor %ecx, %ecx; ret",
            &[
                0x39432390, 0x350002f0, 0x37000048, 0x1400000f, 0x11000421, 0x4a000000, 0x6a00001f,
                0xd280806d, 0x2a0003ee, 0xf84001f0, 0x910021ef, 0xa9402b09, 0x91004311, 0xb3403e38,
                0xeb10013f, 0x54000041, 0xd65f0140, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010,
                0x10fffdd1, 0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0xd2900011,
                0x00000000,
            ],
        ),
        (
            // Cold dead-exit X17 tags
            "fallsb_superblock_jcc_sink",
            "test $1, %al; jz 1f; add %esi, %edi; jnz 2f; xor %ecx, %ecx; ret; .skip 64; 1: xor %edx, %edx; ret; 2: mov (%r10), %eax; ret",
            &[
                0x39432390, 0x35000470, 0x37000048, 0x14000015, 0x2a1a03e6, 0x2b19035a, 0x540000a0,
                0xd280802d, 0x2a1a03ee, 0x2a1903e7, 0x14000014, 0x4a000000, 0x6a00001f, 0xd280806d,
                0x2a0003ee, 0xf84001f0, 0x910021ef, 0xa9402b09, 0x91004311, 0xb3403e38, 0xeb10013f,
                0x54000041, 0xd65f0140, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0x10fffd11,
                0xb2410631, 0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0x10fffd31, 0xb2400231,
                0x00000000, 0xd2800010, 0xf2a00010, 0xf2c00010, 0xd2900011, 0x00000000,
            ],
        ),
    ];
    for &(name, src, want) in fallsb_cases {
        let obj = assemble(src);
        let bytes = &obj.text[obj.sym("p")..obj.sym("e")];
        let mut cfg = base_cfg(true, false);
        cfg.v8_codegen = true;
        cfg.fallsb = true;
        cfg.fallsb_back = true;
        cfg.fallsb_f2 = true;
        cfg.fallsb_churn = false;
        let (w, de) = translate_words(bytes, cfg);
        assert_eq!(de, 0, "{name}: STATEMAP_EAGER != 0");
        if !lazy_forced() {
            assert_eq!(
                mask_x16_imm(&w),
                want,
                "{name}: emitted words changed from 139be19ffe"
            );
        } else {
            assert!(
                !w.is_empty(),
                "{name}: expected non-empty translation under lazy_fault_flags"
            );
        }
    }
}
