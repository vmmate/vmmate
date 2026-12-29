//! `lost_write_access` (jit/smc.rs, compat-triage1): a write fault on a page the host has
//! read-only, the table does not track, and Wine wants writable is restored to Wine's protection.
//! Wine's protection state is mocked (`smc::set_wine_prot_for_tests`). Covered: the plain restore;
//! a translation that tracks the page READ_ONLY between the fault's first look and WRITER (it must
//! not be bypassed: later writes would be unseen and stale code would run); Wine arming a write
//! watch (read-only) right after our read of its protection (our `mprotect` must not undo it).
//! Its own test binary: smc, the mock and the fault handler are process-wide; the tests take
//! `SERIAL`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::{CpuState, Exit};

static SERIAL: Mutex<()> = Mutex::new(());

/// The page the mock answers for (others: -1, "cannot say").
static MOCK_PAGE: AtomicU64 = AtomicU64::new(0);
/// What the mock answers for it, per call: `ANSWERS[min(call, 3)]`.
static ANSWERS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
static CALLS: AtomicU32 = AtomicU32::new(0);
/// Run once at the mock's first call (between the fault's first look and WRITER).
static FIRST: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);
/// Run once at the mock's second call (under WRITER, the read of `want`).
static SECOND: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

const RW: i32 = libc::PROT_READ | libc::PROT_WRITE;
const RO: i32 = libc::PROT_READ;

unsafe extern "C" fn mock(page: usize) -> libc::c_int {
    if page as u64 != MOCK_PAGE.load(Ordering::Acquire) {
        return -1;
    }
    let n = CALLS.fetch_add(1, Ordering::AcqRel);
    let hook = match n {
        0 => FIRST.lock().unwrap().take(),
        1 => SECOND.lock().unwrap().take(),
        _ => None,
    };
    if let Some(h) = hook {
        h();
    }
    ANSWERS[n.min(3) as usize].load(Ordering::Acquire) as i32
}

fn answers(a: [i32; 4]) {
    for (s, v) in ANSWERS.iter().zip(a) {
        s.store(v as u32, Ordering::Release);
    }
    CALLS.store(0, Ordering::Release);
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    smc::set_wine_prot_for_tests(Some(mock));
    g
}

/// Fresh anonymous memory (two pages), read-write.
fn anon() -> u64 {
    let ps = smc::page_size() as usize;
    // SAFETY: fresh anonymous memory of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            2 * ps,
            RW,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn emit(at: u64, v: u32) {
    let b = v.to_le_bytes();
    let code = [0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90];
    for (i, &c) in code.iter().enumerate() {
        // SAFETY: inside our memory (a tracked page faults and is resolved).
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, c) };
    }
}

fn run(th: &mut JitThread, rip: u64) -> u64 {
    let mut stack = vec![0u64; 512];
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 12);
    // SAFETY: the code lies in our memory, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(rip + 7));
    cpu.gpr[0]
}

/// Whether `a` is writable on the host, probed without a fault (read(2) into it).
fn writable(a: u64) -> bool {
    let mut fds = [0i32; 2];
    // SAFETY: a pipe of our own.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: as above
    unsafe { libc::write(fds[1], b"x".as_ptr() as *const libc::c_void, 1) };
    // SAFETY: the kernel writes one byte into `a` or fails with EFAULT
    let n = unsafe { libc::read(fds[0], a as *mut libc::c_void, 1) };
    // SAFETY: closing our pipe
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    n == 1
}

/// Some translation, so the table is in use (`on_fault_access` looks at nothing before).
fn warm(shared: &std::sync::Arc<SharedJit>) {
    let m = anon();
    emit(m + 0x40, 1);
    shared.lock().add_exit(m + 0x47);
    let mut th = JitThread::new(shared.clone());
    assert_eq!(run(&mut th, m + 0x40), 1);
}

fn mprotect(page: u64, prot: i32) {
    assert_eq!(
        // SAFETY: our own anonymous memory.
        unsafe { libc::mprotect(page as *mut libc::c_void, smc::page_size() as usize, prot) },
        0
    );
}

#[test]
fn lost_write_access_restores_wines_protection() {
    let _g = setup();
    let shared = SharedJit::new(Config::default());
    warm(&shared);
    let page = anon();
    mprotect(page, RO); // the lost state: Wine wants it writable, the host page is not
    MOCK_PAGE.store(page, Ordering::Release);
    answers([RW; 4]);
    let before = smc::LOST_WRITES.load(Ordering::Relaxed);
    // SAFETY: a call as the handler makes it.
    assert!(unsafe { smc::on_fault_access(page + 8, true) });
    assert!(writable(page));
    assert_eq!(smc::LOST_WRITES.load(Ordering::Relaxed), before + 1);
    MOCK_PAGE.store(0, Ordering::Release);
}

#[test]
fn translation_between_fault_and_writer_is_not_bypassed() {
    let _g = setup();
    let shared = SharedJit::new(Config::default());
    warm(&shared);
    let page = anon();
    let code = page + 0x100;
    emit(code, 7);
    shared.lock().add_exit(code + 7);
    mprotect(page, RO);
    MOCK_PAGE.store(page, Ordering::Release);
    answers([RW; 4]);
    // another thread translates the code (the page is read-only on the host: a READ_ONLY slot)
    // after the fault's first look at the table and before it takes WRITER
    let s2 = shared.clone();
    *FIRST.lock().unwrap() = Some(Box::new(move || {
        std::thread::spawn(move || {
            let mut th = JitThread::new(s2);
            assert_eq!(run(&mut th, code), 7);
        })
        .join()
        .unwrap();
    }));
    let before = smc::LOST_WRITES.load(Ordering::Relaxed);
    // SAFETY: a call as the handler makes it.
    assert!(unsafe { smc::on_fault_access(code, true) });
    assert_eq!(CALLS.load(Ordering::Acquire), 2, "the race was injected");
    assert_eq!(
        smc::LOST_WRITES.load(Ordering::Relaxed),
        before,
        "the newly tracked page was restored behind its slot"
    );
    assert!(
        !writable(page),
        "write access given back past the host filter: later writes go unseen"
    );
    // the write itself (retried by the handler): faults on the now PROTECTED slot, which gives
    // Wine's protection back and drops the code
    emit(code, 9);
    assert!(writable(page));
    let mut th = JitThread::new(shared.clone());
    assert_eq!(run(&mut th, code), 9, "a stale translation ran");
    MOCK_PAGE.store(0, Ordering::Release);
}

#[test]
fn write_watch_armed_after_our_read_stays_armed() {
    let _g = setup();
    let shared = SharedJit::new(Config::default());
    warm(&shared);
    let page = anon();
    mprotect(page, RO);
    MOCK_PAGE.store(page, Ordering::Release);
    // Wine wants it writable at both of our reads, then arms a write watch (read-only), its
    // mprotect landing before ours (an untracked range: no WRITER on Wine's side)
    answers([RW, RW, RO, RO]);
    *SECOND.lock().unwrap() = Some(Box::new(move || mprotect(page, RO)));
    let before = smc::LOST_WRITES.load(Ordering::Relaxed);
    // SAFETY: a call as the handler makes it.
    let r = unsafe { smc::on_fault_access(page + 8, true) };
    assert!(
        CALLS.load(Ordering::Acquire) >= 3,
        "Wine's state was read again"
    );
    assert!(!writable(page), "our mprotect undid Wine's write watch");
    assert!(!r, "the write is Wine's fault now (its write watch)");
    assert_eq!(smc::LOST_WRITES.load(Ordering::Relaxed), before);
    MOCK_PAGE.store(0, Ordering::Release);
}

#[test]
fn code_translated_before_the_write_fault_in_a_lost_page() {
    let _g = setup();
    let shared = SharedJit::new(Config::default());
    warm(&shared);
    let page = anon();
    let code = page + 0x200;
    emit(code, 5);
    shared.lock().add_exit(code + 7);
    mprotect(page, RO);
    // translated while the host page is read-only (a READ_ONLY slot), then Wine wants it
    // writable and the change never reached the host
    let mut th = JitThread::new(shared.clone());
    assert_eq!(run(&mut th, code), 5);
    MOCK_PAGE.store(page, Ordering::Release);
    answers([RW; 4]);
    assert!(
        // SAFETY: a call as the handler makes it.
        unsafe { smc::on_fault_access(code, true) },
        "the write fault reached Wine with the page still read-only"
    );
    assert!(writable(page));
    emit(code, 6);
    assert_eq!(run(&mut th, code), 6, "a stale translation ran");
    MOCK_PAGE.store(0, Ordering::Release);
}
