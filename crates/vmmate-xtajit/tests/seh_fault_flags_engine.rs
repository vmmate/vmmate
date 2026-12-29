//! SEH / fault-time AMD64 `CONTEXT.EFlags` exactness under the engine's `x64_config()` with
//! Block S-1 (`jcc_sink` + `v8_codegen`) default ON, `=0` kill switches, Block S-2
//! (`lazy_fault_flags`, default OFF) opt-in `=1`, and under `nzcv_carrier`. Modeled on
//! `rmw_fault_engine.rs`: `RDI = 0x10` so every access through `(%rdi)` faults; converts each
//! faulting `CpuState` to an AMD64 `CONTEXT` with `btcpu::context_to_amd64` and checks
//! `CONTEXT.EFlags` (offset `0x44`, mask `0xcd5`) against the interpreter oracle.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use vmmate_x86::btcpu::{AMD64_CONTEXT_SIZE, context_to_amd64};
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const EFLAGS_OFF: usize = 0x44;
const EFLAGS_MASK: u32 = 0xcd5;

/// Faulting snippets covering IMUL, ADD, AND, SHL, narrow TEST/AND, JCC_SINK Layout (a)/(b),
/// and two-step `rmw_pend` -> ALU -> Jcc.
const BODIES: &[(&str, &str)] = &[
    ("imul32_fault", "imul %ecx, %eax; mov (%rdi), %edx"),
    ("imul64_fault", "imul %rcx, %rax; mov (%rdi), %edx"),
    (
        "imul32_jo_taken_fault",
        "imul %r10d, %r8d; jo 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%rdi), %edx; 9: nop",
    ),
    (
        "imul64_jo_fall_fault",
        "imul %r9, %rax; jo 1f; mov (%rdi), %edx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
    ),
    ("add_fault", "add %ecx, %eax; mov (%rdi), %edx"),
    (
        "add_jcc_layout_a_fault",
        "add %esi, %eax; jnz 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%rdi), %edx; 9: nop",
    ),
    (
        "add_jcc_layout_b_fault",
        "add %esi, %eax; jz 1f; mov (%rdi), %edx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
    ),
    (
        "rmw_pend_two_step_layout_a_fault",
        "add %esi, %eax; add %ecx, (%rbx); mov (%rbx), %r9d; add %ecx, %edx; jnz 1f; \
         xor %r8d, %r8d; jmp 9f; .skip 64; 1: mov (%rdi), %edx; 9: nop",
    ),
    (
        "rmw_pend_two_step_layout_b_fault",
        "add %esi, %eax; add %ecx, (%rbx); mov (%rbx), %r9d; add %ecx, %edx; jz 1f; \
         mov (%rdi), %edx; jmp 9f; .skip 64; 1: xor %r8d, %r8d; 9: nop",
    ),
    ("and8_enc_fault", "and $0x03, %al; mov (%rdi), %edx"),
    ("and8_nonenc_fault", "and $0x05, %al; mov (%rdi), %edx"),
    ("and64_fault", "and %r11, %rax; mov (%rdi), %edx"),
    ("shl64_fault", "shl $3, %rax; mov (%rdi), %edx"),
    (
        "test8_bit0_jcc_taken_fault",
        "test $1, %al; jz 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%rdi), %edx; 9: nop",
    ),
    (
        "test8_bit7_jcc_fall_fault",
        "test $0x80, %al; jnz 1f; mov (%rdi), %edx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
    ),
    (
        "test8_bit7_sf1_jcc_taken_fault",
        "test $0x80, %al; js 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%rdi), %edx; 9: nop",
    ),
    (
        "test8_high8_jcc_taken_fault",
        "test $1, %ah; jz 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%rdi), %edx; 9: nop",
    ),
    (
        "test8_nonenc_jcc_taken_fault",
        "test $0x05, %al; jz 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%rdi), %edx; 9: nop",
    ),
    // Block S-2 shapes: IMUL aliased/unaliased/3op/mem/cmov/inc, immediate shifts,
    // TestImm (mem/non-fused/self), and CMP-with-0 (mem/reg).
    (
        "imul32_aliased_fault",
        "mov %eax, %r15d; imul %ecx, %r15d; mov (%rdi), %edx",
    ),
    (
        "imul64_aliased_fault",
        "mov %rax, %r15; imul %rcx, %r15; mov (%rdi), %edx",
    ),
    (
        "imul32_unaliased_fault",
        "imul %r9d, %eax; mov (%rdi), %edx",
    ),
    (
        "imul64_3op_imm_fault",
        "imul $0x12345, %rcx, %r15; mov (%rdi), %edx",
    ),
    (
        "imul32_mem_src_fault",
        "mov %ecx, (%rbx); imul (%rbx), %eax; mov (%rdi), %edx",
    ),
    (
        "imul32_cmov_mem_fault",
        "imul %ecx, %eax; cmovz (%rdi), %edx",
    ),
    (
        "imul32_inc_mem_fault",
        "imul %ecx, %eax; incl (%rdi); mov $1, %edx",
    ),
    (
        "imul32_inc_mem_dead_fault",
        "imul %ecx, %eax; incl (%rdi); xor %edx, %edx",
    ),
    ("shl32_imm_fault", "shl $4, %eax; mov (%rdi), %edx"),
    ("shr64_imm_fault", "shr $7, %rax; mov (%rdi), %edx"),
    ("sar64_imm_fault", "sar $5, %rax; mov (%rdi), %edx"),
    (
        "shl32_aliased_fault",
        "mov %eax, %r15d; shl $4, %r15d; mov (%rdi), %edx",
    ),
    (
        "test8_mem_jcc_taken_fault",
        "movb %al, (%rbx); testb $1, (%rbx); jz 1f; xor %edx, %edx; jmp 9f; .skip 64; 1: mov (%rdi), %edx; 9: nop",
    ),
    (
        "test8_nonfused_fault",
        "test $0x05, %al; mov (%rdi), %edx; jz 1f; xor %ecx, %ecx; 1: nop",
    ),
    (
        "test8_self_nonfused_fault",
        "test %al, %al; mov (%rdi), %edx; jz 1f; xor %ecx, %ecx; 1: nop",
    ),
    (
        "cmp8_mem_zero_jcc_fall_fault",
        "movb %al, (%rbx); cmpb $0, (%rbx); jnz 1f; mov (%rdi), %edx; jmp 9f; .skip 64; 1: xor %edx, %edx; 9: nop",
    ),
    (
        "cmp8_mem_zero_load_fault",
        "add %ecx, %eax; cmpb $0, (%rdi); je 1f; xor %edx, %edx; 1: nop",
    ),
    (
        "cmp8_reg_zero_fault",
        "cmp $0, %al; mov (%rdi), %edx; je 1f; xor %ecx, %ecx; 1: nop",
    ),
];

fn amd64_eflags(cpu: &CpuState) -> u32 {
    let mut ctx = [0u8; AMD64_CONTEXT_SIZE];
    context_to_amd64(cpu, &mut ctx);
    u32::from_le_bytes(ctx[EFLAGS_OFF..EFLAGS_OFF + 4].try_into().unwrap())
}

fn exec(code: &[u8], cfg: Config, rax: u64, rcx: u64) -> (Exit, CpuState) {
    let w = testkit::window();
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: the window is mapped read/write for the life of the process, and the testkit lock
    // makes this test its only user.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::write_bytes((w.data + 0x1000) as *mut u8, 0, 64);
    }
    let mut c = CpuState::new();
    c.gpr[0] = rax;
    c.gpr[1] = rcx;
    c.gpr[3] = w.data + 0x1000;
    c.gpr[4] = w.data + 0x8000;
    c.gpr[5] = w.data + 0x4000;
    c.gpr[6] = 0x13;
    c.gpr[7] = 0x10;
    c.gpr[8..16].copy_from_slice(&[
        0x7fff_ffff_ffff_ffff,
        3,
        0x8000_0000,
        0xffff_ffff,
        u64::MAX,
        0x0123_4567_89ab_cdef,
        0xfedc_ba98_7654_3210,
        0x8000_0000_0000_0000,
    ]);
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    let mut emu = Emulator::with_config(Mode::Jit, cfg);
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = Box::new(c);
    cpu.rip = w.code;
    // SAFETY: the snippet's code, data and stack live in the window; RDI = 0x10 faults cleanly.
    let exit = unsafe { emu.run(&mut cpu) };
    (exit, *cpu)
}

fn map_code(bytes: &[u8]) -> u64 {
    let len = bytes.len().max(0x4000).next_multiple_of(0x4000);
    // SAFETY: fresh RW anonymous mapping for SMC-tracked look-ahead translation.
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

/// Exercise the two-step `rmw_pend` -> ALU -> one-dead-edge Jcc sequence with SMC look-ahead
/// enabled (matching engine execution) under `cfg`: dead exit converts its `CpuState` to an
/// AMD64 `CONTEXT` at the successor block's safe point without panicking on a torn `FOP`, and
/// live taken edge faults with exact `CONTEXT.EFlags`.
fn check_rmw_two_step_with_smc(tag: &str, cfg: Config, oracle: Config) {
    static SEEN_CPU: Mutex<Option<CpuState>> = Mutex::new(None);
    static SEEN_HITS: AtomicU64 = AtomicU64::new(0);
    extern "C" fn capture_context(cpu: *mut CpuState) -> u64 {
        // SAFETY: `cpu` is the running thread's `CpuState` at the block-entry safe point.
        unsafe {
            *SEEN_CPU.lock().unwrap_or_else(|e| e.into_inner()) = Some((*cpu).clone());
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

    smc::enable();
    let _sp = SafePointGuard;
    jit::SAFE_POINT.store(capture_context as *const () as usize, SeqCst);

    let body = "add %esi, %edi; add %eax, (%rbx); mov (%rbx), %r9d; add %eax, %edx; \
                movb $1, (%r11); jz 1f; xor %ecx, %ecx; jmp 9f; .skip 64; \
                1: mov (%r10), %edx; 9: nop";
    let src = format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    let obj = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}\n{src}"));
    let code = obj.func("p");
    let m = map_code(code);
    let w = testkit::window();

    // Dead fall-through (`eax = 8`, `edx = 0`, `*rbx = 0` -> `FOP = 8` on `add %eax, (%rbx)`,
    // then `add %eax, %edx` = 8 != 0 -> `jz 1f` not taken -> safe point before `xor %ecx, %ecx`).
    *SEEN_CPU.lock().unwrap_or_else(|e| e.into_inner()) = None;
    SEEN_HITS.store(0, SeqCst);
    // SAFETY: `w.data` is RW and owned under `testkit::lock()`.
    unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000) };
    let j = SharedJit::new(cfg);
    j.lock().add_exit(m + code.len() as u64);
    let mut th = JitThread::new(j);
    let mut c = CpuState::new();
    c.gpr[0] = 8;
    c.gpr[3] = w.data;
    c.gpr[4] = w.data + 0x8000;
    c.gpr[6] = 3;
    c.gpr[7] = 5;
    c.gpr[10] = 0x10;
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    c.rip = m;
    let mut cpu = Box::new(c);
    cpu.gpr[11] = (&raw mut cpu.pending) as u64;
    // SAFETY: code lies in `m`, data/stack in `w`, `R11` points at `cpu.pending`.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(
        e,
        Exit::Boundary(m + code.len() as u64),
        "rmw_two_step [{tag}] dead exit"
    );
    assert!(
        SEEN_HITS.load(SeqCst) > 0,
        "rmw_two_step [{tag}]: safe point did not fire"
    );
    let saved = SEEN_CPU
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .expect("captured safe-point cpu");
    let _ = amd64_eflags(&saved);
    let op = saved.flags.op;
    let (kind, size) = (op & 0xff, op >> 8);
    assert!(
        op == 0 || (kind <= vmmate_x86::flags::SBB && matches!(size, 1 | 2 | 4 | 8)),
        "rmw_two_step [{tag}]: torn FOP {op:#x} at dead exit"
    );

    // Live taken faulting edge (`eax = 0`, `edx = 0` -> `jz 1f` taken -> `mov (%r10), %edx` faults).
    let body_live = body.replace("movb $1, (%r11); ", "");
    let src_live = format!("_p:\n{}\n_e:\n", body_live.replace("; ", "\n"));
    let obj_live =
        testkit::assemble(&src_live).unwrap_or_else(|e| panic!("assemble: {e}\n{src_live}"));
    let code_live = obj_live.func("p");
    let m_live = map_code(code_live);
    let run_live = |run_cfg: Config| {
        // SAFETY: `w.data` is RW and owned under `testkit::lock()`.
        unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000) };
        let j = SharedJit::new(run_cfg);
        j.lock().add_exit(m_live + code_live.len() as u64);
        let mut th = JitThread::new(j);
        let mut c = CpuState::new();
        c.gpr[0] = 0;
        c.gpr[3] = w.data;
        c.gpr[4] = w.data + 0x8000;
        c.gpr[6] = 3;
        c.gpr[7] = 5;
        c.gpr[10] = 0x10;
        c.set_rflags(0x202);
        c.mxcsr = 0x1f80;
        c.rip = m_live;
        let mut cpu = Box::new(c);
        // SAFETY: code lies in `m_live`, data/stack in `w`, `R10 = 0x10` faults cleanly.
        let exit = unsafe { th.run(&mut cpu) };
        (exit, *cpu)
    };
    let (ie, ic) = run_live(oracle);
    let (je, jc) = run_live(cfg);
    assert!(
        matches!(ie, Exit::Fault(_)),
        "rmw_two_step [{tag}]: oracle fault"
    );
    assert_eq!(je, ie, "rmw_two_step [{tag}] live: exit");
    assert_eq!(jc.rip, ic.rip, "rmw_two_step [{tag}] live: rip");
    assert_eq!(jc.gpr, ic.gpr, "rmw_two_step [{tag}] live: gpr");
    assert_eq!(
        amd64_eflags(&jc) & EFLAGS_MASK,
        amd64_eflags(&ic) & EFLAGS_MASK,
        "rmw_two_step [{tag}] live: CONTEXT.EFlags"
    );

    // S3.1 IMUL+JO two-step rmw_pend: `add %eax, (%rbx)` dirties FOP = 8, `xor %r8d, %r8d`
    // drops self.f2 without resetting FOP, and elided `imul %ecx, %eax; jo 1f` skips mul_flags().
    // Dead fall-through must still present a valid FOP to `context_to_amd64` at the safe point.
    let imul_body = "add %esi, %edi; add %eax, (%rbx); movb $1, (%r11); xor %r8d, %r8d; \
                     imul %ecx, %eax; jo 1f; xor %edx, %edx; jmp 9f; .skip 64; \
                     1: xor %r9d, %r9d; 9: nop";
    let imul_src = format!("_p:\n{}\n_e:\n", imul_body.replace("; ", "\n"));
    let imul_obj =
        testkit::assemble(&imul_src).unwrap_or_else(|e| panic!("assemble: {e}\n{imul_src}"));
    let imul_code = imul_obj.func("p");
    let m_imul = map_code(imul_code);
    *SEEN_CPU.lock().unwrap_or_else(|e| e.into_inner()) = None;
    SEEN_HITS.store(0, SeqCst);
    // SAFETY: `w.data` is RW and owned under `testkit::lock()`.
    unsafe { std::ptr::write_bytes(w.data as *mut u8, 0, 0x1000) };
    let j = SharedJit::new(cfg);
    j.lock().add_exit(m_imul + imul_code.len() as u64);
    let mut th = JitThread::new(j);
    let mut c = CpuState::new();
    c.gpr[0] = 8;
    c.gpr[1] = 0;
    c.gpr[3] = w.data;
    c.gpr[4] = w.data + 0x8000;
    c.gpr[6] = 3;
    c.gpr[7] = 5;
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    c.rip = m_imul;
    let mut cpu = Box::new(c);
    cpu.gpr[11] = (&raw mut cpu.pending) as u64;
    // SAFETY: code lies in `m_imul`, data/stack in `w`, `R11` points at `cpu.pending`.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(
        e,
        Exit::Boundary(m_imul + imul_code.len() as u64),
        "rmw_two_step_imul [{tag}] dead exit"
    );
    assert!(
        SEEN_HITS.load(SeqCst) > 0,
        "rmw_two_step_imul [{tag}]: safe point did not fire"
    );
    let saved = SEEN_CPU
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .expect("captured imul safe-point cpu");
    let _ = amd64_eflags(&saved);
    let op = saved.flags.op;
    let (kind, size) = (op & 0xff, op >> 8);
    assert!(
        op == 0 || (kind <= vmmate_x86::flags::SBB && matches!(size, 1 | 2 | 4 | 8)),
        "rmw_two_step_imul [{tag}]: torn FOP {op:#x} at dead exit"
    );
}

#[test]
fn seh_context_eflags_exact_under_x64_config_and_s1() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let base = vmmate_xtajit::x64_config();
    assert!(
        base.fault_flags && base.flags2 && base.statemap,
        "engine config missing fault_flags/flags2/statemap"
    );
    if std::env::var_os("VMMATE_X86_JCC_SINK").is_none()
        && std::env::var_os("VMMATE_X86_V8_CODEGEN").is_none()
        && std::env::var_os("VMMATE_X86_NZCV_CARRIER").is_none()
        && std::env::var_os("VMMATE_X86_LAZY_FAULT_FLAGS").is_none()
    {
        assert!(
            base.jcc_sink && base.v8_codegen && !base.nzcv_carrier && !base.lazy_fault_flags,
            "x64_config() must default to jcc_sink=true, v8_codegen=true, nzcv_carrier=false, \
             lazy_fault_flags=false (got jcc_sink={} v8_codegen={} nzcv_carrier={} lazy_fault_flags={})",
            base.jcc_sink,
            base.v8_codegen,
            base.nzcv_carrier,
            base.lazy_fault_flags
        );
    }
    let oracle = Config {
        interp_only: true,
        ..Config::default()
    };
    let kill_0 = Config {
        jcc_sink: false,
        v8_codegen: false,
        ..base
    };
    let s2_on = Config {
        jcc_sink: true,
        v8_codegen: true,
        lazy_fault_flags: true,
        ..base
    };
    let s2_on_carrier = Config {
        jcc_sink: true,
        v8_codegen: true,
        lazy_fault_flags: true,
        nzcv_carrier: true,
        ..base
    };
    let arms = [
        ("engine_default", base),
        ("kill_0", kill_0),
        (
            "s1_on_carrier",
            Config {
                jcc_sink: true,
                v8_codegen: true,
                nzcv_carrier: true,
                lazy_fault_flags: false,
                ..base
            },
        ),
        ("s2_on", s2_on),
        ("s2_on_carrier", s2_on_carrier),
    ];
    let mut bad = Vec::new();
    for &(name, body) in BODIES {
        let src = format!("_p:\n{}\n_e:\n", body.replace("; ", "\n"));
        let obj = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}\n{src}"));
        let code = obj.func("p");
        let mut saw_fault = false;
        let mut saw_sf1_fault = false;
        for (rax, rcx) in [(0x1234_5600u64, 7u64), (0x7fff_ffff, 2), (0x1234_5602, 5)] {
            let (ie, i) = exec(code, oracle, rax, rcx);
            let is_fault = matches!(ie, Exit::Fault(_));
            if is_fault {
                saw_fault = true;
            }
            let mask = if is_fault {
                EFLAGS_MASK
            } else {
                EFLAGS_MASK & !0x10
            };
            let want_ef = amd64_eflags(&i) & mask;
            if is_fault && want_ef & 0x80 != 0 {
                saw_sf1_fault = true;
            }
            for (tag, cfg) in arms {
                let (je, j) = exec(code, cfg, rax, rcx);
                let got_ef = amd64_eflags(&j) & mask;
                if ie != je || i.rip != j.rip || i.gpr != j.gpr || want_ef != got_ef {
                    bad.push(format!(
                        "{name} [{tag}] ({rax:#x},{rcx:#x}): exit {ie:x?}/{je:x?} rip {:#x}/{:#x} \
                         CONTEXT.EFlags {got_ef:#x} vs oracle {want_ef:#x}",
                        i.rip, j.rip
                    ));
                }
            }
        }
        assert!(saw_fault, "{name}: none of the inputs raised a guest fault");
        if name == "test8_bit7_sf1_jcc_taken_fault" {
            assert!(saw_sf1_fault, "{name}: expected a guest fault with SF == 1");
        }
    }
    assert!(bad.is_empty(), "{} failed:\n{}", bad.len(), bad.join("\n"));

    check_rmw_two_step_with_smc("engine_default", base, oracle);
    check_rmw_two_step_with_smc("kill_0", kill_0, oracle);
    check_rmw_two_step_with_smc("s2_on", s2_on, oracle);
    check_rmw_two_step_with_smc("s2_on_carrier", s2_on_carrier, oracle);
}

/// Verify `x64_config()` defaults to `jcc_sink = true`, `v8_codegen = true`, `nzcv_carrier = false`,
/// `lazy_fault_flags = false` when env is unset, `VMMATE_X86_JCC_SINK=0` / `VMMATE_X86_V8_CODEGEN=0`
/// turn each off independently for x64, `VMMATE_X86_LAZY_FAULT_FLAGS=1` opts in on both x64 and
/// i386, and `i386_config()` keeps all three off unless explicitly `=1`.
#[test]
fn env_switches_reach_x64_config() {
    if std::env::var_os("VMMATE_S1_ENV_CHILD").is_some() {
        let x64 = vmmate_xtajit::x64_config();
        let want_j64 = std::env::var("VMMATE_X86_JCC_SINK").as_deref() != Ok("0");
        let want_v64 = std::env::var("VMMATE_X86_V8_CODEGEN").as_deref() != Ok("0");
        let want_l = std::env::var("VMMATE_X86_LAZY_FAULT_FLAGS").as_deref() == Ok("1");
        assert_eq!(x64.jcc_sink, want_j64, "x64 jcc_sink mismatch");
        assert_eq!(x64.v8_codegen, want_v64, "x64 v8_codegen mismatch");
        assert_eq!(
            x64.lazy_fault_flags, want_l,
            "x64 lazy_fault_flags mismatch"
        );
        assert!(
            !x64.nzcv_carrier,
            "x64_config() must leave nzcv_carrier false when VMMATE_X86_NZCV_CARRIER is unset"
        );
        let i386 = vmmate_xtajit::i386_config();
        let want_j32 = std::env::var("VMMATE_X86_JCC_SINK").as_deref() == Ok("1");
        let want_v32 = std::env::var("VMMATE_X86_V8_CODEGEN").as_deref() == Ok("1");
        assert_eq!(i386.jcc_sink, want_j32, "i386 jcc_sink mismatch");
        assert_eq!(i386.v8_codegen, want_v32, "i386 v8_codegen mismatch");
        assert_eq!(
            i386.lazy_fault_flags, want_l,
            "i386 lazy_fault_flags mismatch"
        );
        assert!(
            i386.nzcv_carrier,
            "i386_config() must leave nzcv_carrier true when VMMATE_X86_NZCV_CARRIER is unset"
        );
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    for (j, v, l) in [
        (None, None, None),
        (Some("0"), None, None),
        (None, Some("0"), None),
        (Some("0"), Some("0"), None),
        (Some("1"), Some("1"), None),
        (None, None, Some("1")),
        (Some("1"), Some("1"), Some("1")),
        (Some("0"), Some("0"), Some("0")),
    ] {
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--exact")
            .arg("env_switches_reach_x64_config")
            .env("VMMATE_S1_ENV_CHILD", "1")
            .env_remove("VMMATE_X86_JCC_SINK")
            .env_remove("VMMATE_X86_V8_CODEGEN")
            .env_remove("VMMATE_X86_NZCV_CARRIER")
            .env_remove("VMMATE_X86_LAZY_FAULT_FLAGS");
        if let Some(val) = j {
            cmd.env("VMMATE_X86_JCC_SINK", val);
        }
        if let Some(val) = v {
            cmd.env("VMMATE_X86_V8_CODEGEN", val);
        }
        if let Some(val) = l {
            cmd.env("VMMATE_X86_LAZY_FAULT_FLAGS", val);
        }
        let st = cmd.status().expect("spawn child");
        assert!(
            st.success(),
            "child failed for jcc_sink={j:?} v8_codegen={v:?} lazy_fault_flags={l:?}"
        );
    }
}
