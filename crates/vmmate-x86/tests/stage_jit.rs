//! STAGE-JIT (OCTANE-JIT row 4.1, jit/stage.rs, docs/designs/x86-stage-jit.md): a miss outside
//! any image is translated outside the translation lock with the live Config and published
//! under it after its pages are write-protected and every byte it read is compared. A write
//! between the translation and the protection, or a drop anywhere meanwhile, refuses it (the
//! current bytes run); a write after the publish faults and drops it; faults in a staged block
//! report RIP and EFLAGS as a block compiled under the lock does; two threads staging one miss
//! publish it once. Its own test binary: the hooks, smc and the counters are process-wide.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc, stage};
use vmmate_x86::{CpuState, Exit, Fault};

static SERIAL: Mutex<()> = Mutex::new(());
/// CF PF AF ZF SF OF.
const ARITH: u64 = 0x8d5;

fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    stage::test_reset();
    stage::JIT_HOOK.store(0, SeqCst);
    g
}

/// A fresh anonymous mapping of LEN bytes with PROT.
fn map(len: usize, prot: i32) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            prot,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn put(at: u64, code: &[u8]) {
    // SAFETY: inside a mapping of ours that no translation has read yet.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len()) };
}

/// The switches the engine turns on by default (crates/vmmate-xtajit config_from_env, every
/// one that is on unless =0 and shapes generated code), STAGE-JIT's among them.
fn engine() -> Config {
    Config {
        x87_carry: true,
        x87_pe_sticky: true,
        x87_vcache: true,
        x87_screen_run: true,
        x87_f64: true,
        x87_range: true,
        x87_short: true,
        flags_through_calls: true,
        fault_flags: true,
        split_lock_exact: true,
        call_cont: true,
        call_next: true,
        cf_into_incdec: true,
        ycache_loop: true,
        given_up_checks: true,
        nzcv_into_jcc: true,
        x87_zone_links: true,
        native_forms: true,
        jitapp: true,
        dispatch2: true,
        mmx_lazy: true,
        fence_lite: true,
        lock_inline: true,
        flag_inline: true,
        t2_poll: true,
        t2_ret_fwd: true,
        call_lit: true,
        ring_fault: true,
        addr32_fold: true,
        statemap: true,
        flags2: true,
        ywb: true,
        call_inline_unit: true,
        call_inline_x87: true,
        simd_lower: true,
        shuf_single: true,
        maddubs_keep: true,
        rep_chunk: true,
        shuf_two: true,
        blend_mask: true,
        int_fast: true,
        flagx: true,
        nzcv_carrier: true,
        ..Config::default()
    }
}

/// The Configs every exactness test runs under: the crate's default and the engine's.
fn configs() -> [Config; 2] {
    [
        Config {
            fault_flags: true,
            ..Config::default()
        },
        engine(),
    ]
}

/// A translator with BASE (STAGE-JIT as ON says) that stages every miss, with EXITS.
fn jit_with(base: Config, on: bool, exits: &[u64]) -> Arc<SharedJit> {
    let s = SharedJit::new(Config {
        stage_jit: on,
        ..base
    });
    {
        let mut j = s.lock();
        for &e in exits {
            j.add_exit(e);
        }
        j.set_stage_always(true);
    }
    s
}

fn jit(on: bool, exits: &[u64]) -> Arc<SharedJit> {
    jit_with(configs()[0], on, exits)
}

/// Run from RIP on TH with SET applied to a fresh state: the exit and the state.
fn go(th: &mut JitThread, rip: u64, set: &dyn Fn(&mut CpuState)) -> (Exit, Box<CpuState>) {
    let mut stack = vec![0u64; 1024];
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = rip;
    cpu.gpr[4] = &mut stack[1000] as *mut u64 as u64;
    set(&mut cpu);
    // SAFETY: code and stack are ours; guest faults are caught.
    let e = unsafe { th.run(&mut cpu) };
    fault::forget_cpu(&mut *cpu);
    (e, cpu)
}

const MOV_EAX_7: [u8; 5] = [0xb8, 7, 0, 0, 0];

#[test]
fn staged_misses_outside_images_are_published() {
    let _g = serial();
    for cfg in configs() {
        stage::test_reset();
        let m = map(0x8000, libc::PROT_READ | libc::PROT_WRITE);
        // mov eax, 7; jmp +0; add eax, 3 (the second block), then the exit
        let code = [0xb8, 7, 0, 0, 0, 0xeb, 0x00, 0x83, 0xc0, 0x03];
        put(m, &code);
        let s = jit_with(cfg, true, &[m + code.len() as u64]);
        let mut th = JitThread::new(s.clone());
        let (e, cpu) = go(&mut th, m, &|_| {});
        assert_eq!(e, Exit::Boundary(m + code.len() as u64));
        assert_eq!(cpu.gpr[0] & 0xffff_ffff, 10);
        let j = stage::test_jit_counts();
        assert!(j[stage::J_PUBLISHED] >= 1, "{}", stage::summary());
        let c = stage::test_counts();
        assert_eq!(
            s.lock().stats().compiled,
            c[stage::NOREC] + c[stage::REFUSED],
            "a block compiled under the lock that was staged: {}",
            stage::summary()
        );
    }
}

#[test]
fn off_stages_nothing() {
    let _g = serial();
    let m = map(0x4000, libc::PROT_READ | libc::PROT_WRITE);
    put(m, &MOV_EAX_7);
    let s = jit(false, &[m + 5]);
    let mut th = JitThread::new(s);
    let (e, cpu) = go(&mut th, m, &|_| {});
    assert_eq!(e, Exit::Boundary(m + 5));
    assert_eq!(cpu.gpr[0], 7);
    // (VMMATE_X86_LEVERS_FORCE's stage_jit turns the off arm on: nothing to compare)
    if std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "stage_jit"))
    {
        return;
    }
    assert_eq!(stage::test_jit_counts(), [0; 10]);
    assert_eq!(stage::test_counts()[stage::PUBLISHED], 0);
}

static AT: AtomicU64 = AtomicU64::new(0);

/// After the translation of AT, before its publish: its immediate becomes 9 (another thread's
/// store, before the pages are write-protected).
extern "C" fn rewrite(rip: u64) {
    let a = AT.load(SeqCst);
    if rip == a && AT.compare_exchange(a, 0, SeqCst, SeqCst).is_ok() {
        // SAFETY: our own page, not protected yet (nothing has been published from it).
        unsafe { *((a + 1) as *mut u8) = 9 };
    }
}

#[test]
fn a_write_between_the_translation_and_the_protection_refuses_it() {
    let _g = serial();
    let m = map(0x4000, libc::PROT_READ | libc::PROT_WRITE);
    put(m, &MOV_EAX_7);
    let s = jit(true, &[m + 5]);
    AT.store(m, SeqCst);
    stage::JIT_HOOK.store(rewrite as extern "C" fn(u64) as usize, SeqCst);
    let mut th = JitThread::new(s);
    let (e, cpu) = go(&mut th, m, &|_| {});
    stage::JIT_HOOK.store(0, SeqCst);
    assert_eq!(AT.load(SeqCst), 0, "the hook never ran");
    assert_eq!(e, Exit::Boundary(m + 5));
    assert_eq!(cpu.gpr[0], 9, "the staged block ran its old bytes");
    assert_eq!(
        stage::test_jit_counts()[stage::JR_BYTES],
        1,
        "{}",
        stage::summary()
    );
    // and the code stays current
    let (_, cpu) = go(&mut th, m, &|_| {});
    assert_eq!(cpu.gpr[0], 9);
}

static SHARED: Mutex<Option<Arc<SharedJit>>> = Mutex::new(None);
static DROP_AT: AtomicU64 = AtomicU64::new(0);

/// While AT is staged: another block (DROP_AT) is dropped, which moves the epoch.
extern "C" fn drop_other(rip: u64) {
    let a = AT.load(SeqCst);
    if rip == a && AT.compare_exchange(a, 0, SeqCst, SeqCst).is_ok() {
        let s = SHARED.lock().unwrap().clone().unwrap();
        assert!(s.lock().invalidate(DROP_AT.load(SeqCst), 1));
    }
}

#[test]
fn a_drop_while_staged_refuses_it() {
    let _g = serial();
    let m = map(0x8000, libc::PROT_READ | libc::PROT_WRITE);
    let other = m + 0x4000;
    put(m, &MOV_EAX_7);
    put(other, &[0xb8, 1, 0, 0, 0]);
    let s = jit(true, &[m + 5, other + 5]);
    *SHARED.lock().unwrap() = Some(s.clone());
    let mut th = JitThread::new(s.clone());
    let (_, cpu) = go(&mut th, other, &|_| {});
    assert_eq!(cpu.gpr[0], 1);
    DROP_AT.store(other, SeqCst);
    AT.store(m, SeqCst);
    stage::JIT_HOOK.store(drop_other as extern "C" fn(u64) as usize, SeqCst);
    let (e, cpu) = go(&mut th, m, &|_| {});
    stage::JIT_HOOK.store(0, SeqCst);
    *SHARED.lock().unwrap() = None;
    assert_eq!(AT.load(SeqCst), 0, "the hook never ran");
    assert_eq!(e, Exit::Boundary(m + 5));
    assert_eq!(cpu.gpr[0], 7);
    assert_eq!(
        stage::test_jit_counts()[stage::JR_EPOCH],
        1,
        "{}",
        stage::summary()
    );
    // the dropped block comes back
    let (_, cpu) = go(&mut th, other, &|_| {});
    assert_eq!(cpu.gpr[0], 1);
}

#[test]
fn a_write_after_the_publish_drops_it() {
    let _g = serial();
    let m = map(0x4000, libc::PROT_READ | libc::PROT_WRITE);
    put(m, &MOV_EAX_7);
    let s = jit(true, &[m + 5]);
    let mut th = JitThread::new(s);
    let (_, cpu) = go(&mut th, m, &|_| {});
    assert_eq!(cpu.gpr[0], 7);
    assert_eq!(
        stage::test_jit_counts()[stage::J_PUBLISHED],
        1,
        "{}",
        stage::summary()
    );
    // (the page is write-protected: this store faults, and the handler drops the block)
    // SAFETY: our own page; the smc handler makes it writable again.
    unsafe { std::ptr::write_volatile((m + 1) as *mut u8, 9) };
    let (e, cpu) = go(&mut th, m, &|_| {});
    assert_eq!(e, Exit::Boundary(m + 5));
    assert_eq!(
        cpu.gpr[0], 9,
        "the staged block outlived a write to its bytes"
    );
}

/// add eax, ebx; mov ecx, [rdx] (rdx: an inaccessible page), then the exit: the fault's exit,
/// rip, fault address and arithmetic flags, and the STAGE-JIT counts.
fn fault_case(cfg: Config, on: bool) -> (Exit, u64, u64, u64, [u64; 10]) {
    stage::test_reset();
    let m = map(0x4000, libc::PROT_READ | libc::PROT_WRITE);
    let bad = map(0x4000, libc::PROT_NONE);
    put(m, &[0x01, 0xd8, 0x8b, 0x0a]);
    let s = jit_with(cfg, on, &[m + 4]);
    let mut th = JitThread::new(s);
    let (e, cpu) = go(&mut th, m, &|c| {
        c.gpr[0] = 0xffff_ffff;
        c.gpr[3] = 1;
        c.gpr[2] = bad + 0x10;
    });
    (
        e,
        cpu.rip.wrapping_sub(m),
        cpu.fault_addr.wrapping_sub(bad),
        cpu.rflags() & ARITH,
        stage::test_jit_counts(),
    )
}

#[test]
fn a_fault_in_a_staged_block_reports_rip_and_flags_exactly() {
    let _g = serial();
    for cfg in configs() {
        let (e, rip, addr, flags, j) = fault_case(cfg, true);
        assert!(j[stage::J_PUBLISHED] >= 1, "not staged: {j:?}");
        assert_eq!(e, Exit::Fault(Fault::PageFault));
        assert_eq!(rip, 2, "fault RIP");
        assert_eq!(addr, 0x10, "fault address");
        // 0xffffffff + 1: CF PF AF ZF
        assert_eq!(flags, 0x55, "EFLAGS at the fault");
        let (e0, rip0, addr0, flags0, _) = fault_case(cfg, false);
        assert_eq!((e, rip, addr, flags), (e0, rip0, addr0, flags0));
    }
}

/// mov byte [rip + 1], 9 (the immediate of the next instruction); mov eax, 7; then the exit:
/// eax, and the STAGE-JIT counts.
fn self_write(cfg: Config, on: bool) -> (u64, [u64; 10]) {
    stage::test_reset();
    let m = map(0x4000, libc::PROT_READ | libc::PROT_WRITE);
    let code = [0xc6, 0x05, 1, 0, 0, 0, 9, 0xb8, 7, 0, 0, 0];
    put(m, &code);
    let s = jit_with(cfg, on, &[m + code.len() as u64]);
    let mut th = JitThread::new(s);
    let (e, cpu) = go(&mut th, m, &|_| {});
    assert_eq!(e, Exit::Boundary(m + code.len() as u64));
    (cpu.gpr[0], stage::test_jit_counts())
}

#[test]
fn a_staged_block_that_writes_its_own_code_runs_the_new_bytes() {
    let _g = serial();
    for cfg in configs() {
        let (eax, j) = self_write(cfg, true);
        assert!(j[stage::J_PUBLISHED] >= 1, "not staged: {j:?}");
        let (eax0, _) = self_write(cfg, false);
        assert_eq!(eax0, 9, "compiled under the lock");
        assert_eq!(eax, eax0, "staged");
    }
}

static ARRIVED: AtomicUsize = AtomicUsize::new(0);

/// Both threads' translations of AT are made before either publishes (bounded wait).
extern "C" fn meet(rip: u64) {
    if rip != AT.load(SeqCst) {
        return;
    }
    ARRIVED.fetch_add(1, SeqCst);
    let t0 = std::time::Instant::now();
    while ARRIVED.load(SeqCst) < 2 && t0.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::yield_now();
    }
}

#[test]
fn two_threads_staging_one_miss_publish_it_once() {
    let _g = serial();
    let m = map(0x4000, libc::PROT_READ | libc::PROT_WRITE);
    put(m, &MOV_EAX_7);
    let s = jit(true, &[m + 5]);
    AT.store(m, SeqCst);
    ARRIVED.store(0, SeqCst);
    stage::JIT_HOOK.store(meet as extern "C" fn(u64) as usize, SeqCst);
    std::thread::scope(|sc| {
        for _ in 0..2 {
            let s = s.clone();
            sc.spawn(move || {
                let mut th = JitThread::new(s);
                let (e, cpu) = go(&mut th, m, &|_| {});
                assert_eq!(e, Exit::Boundary(m + 5));
                assert_eq!(cpu.gpr[0], 7);
            });
        }
    });
    stage::JIT_HOOK.store(0, SeqCst);
    assert_eq!(ARRIVED.load(SeqCst), 2, "both threads staged it");
    let j = stage::test_jit_counts();
    assert_eq!(j[stage::J_STAGED], 2, "{}", stage::summary());
    assert_eq!(j[stage::J_PUBLISHED], 1, "{}", stage::summary());
    assert_eq!(
        stage::test_counts()[stage::WASTED],
        1,
        "{}",
        stage::summary()
    );
    assert_eq!(s.lock().stats().compiled, 0, "compiled under the lock too");
}
