//! XPERF-RECLAIM (`Config::cache_reclaim`): a retired code cache (a
//! replaced one, or an evicted unit) is unmapped once every thread has left it: its return ring
//! was reset after the retirement, or it is outside generated code. A thread still in it (or in
//! a native call made from it) keeps it mapped.

use std::sync::atomic::{AtomicBool, Ordering};
use vmmate_x86::jit::{
    Config, JitThread, SharedJit, ec_call_now, force_veneers, quiet_hold, reclaim_soon,
    replace_cache_now, table_get_now, table_put_now, units_now,
};
use vmmate_x86::{CpuState, Exit};

/// One test at a time in this binary: a cache one test unmaps may be mapped again by another's.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const SIZE: usize = 0x10000;
const EXIT: u64 = 0x300;
/// `mov ecx, N; L: call F; dec ecx; jnz L; jmp EXIT; F: add eax, 1; ret` (eax = N at EXIT).
const LOOP: u64 = 0x400;

fn anon() -> u64 {
    // SAFETY: a fresh private mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn build(p: u64, n: u32) {
    let at = p + LOOP;
    let l = at + 5;
    let f = l + 14;
    let mut c = vec![0xb9];
    c.extend_from_slice(&n.to_le_bytes());
    c.push(0xe8);
    c.extend_from_slice(&(f.wrapping_sub(l + 5) as u32).to_le_bytes());
    c.extend_from_slice(&[0xff, 0xc9, 0x75, 0xf7, 0xe9]);
    c.extend_from_slice(&((p + EXIT).wrapping_sub(l + 14) as u32).to_le_bytes());
    c.extend_from_slice(&[0x83, 0xc0, 0x01, 0xc3]);
    for (i, &b) in c.iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, b) };
    }
}

fn run(th: &mut JitThread, p: u64) -> u64 {
    let mut stack = [0u64; 64];
    let mut cpu = CpuState::new();
    cpu.rip = p + LOOP;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 52;
    // SAFETY: the code lies in our mapping, the stack is ours.
    assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(p + EXIT));
    cpu.gpr[0] & 0xffff_ffff
}

fn translator(units: u8, n: u32) -> (u64, std::sync::Arc<SharedJit>) {
    let p = anon();
    build(p, n);
    let j = SharedJit::new(Config {
        cache_units: units,
        cache_reclaim: true,
        call_cont: true,
        ..Config::default()
    });
    j.lock().add_exit(p + EXIT);
    (p, j)
}

fn retired(j: &SharedJit) -> usize {
    units_now(&j.lock()).1
}

/// A lock and unlock that looks for retired caches to unmap.
fn look(j: &SharedJit) {
    reclaim_soon(&mut j.lock());
    drop(j.lock());
}

#[test]
fn a_retired_cache_goes_once_no_thread_is_in_it() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (p, j) = translator(0, 10);
    let mut th = JitThread::new(j.clone());
    assert_eq!(run(&mut th, p), 10);
    replace_cache_now(&mut j.lock());
    assert_eq!(
        retired(&j),
        0,
        "no thread in generated code: unmapped at the unlock"
    );
    for _ in 0..3 {
        assert_eq!(run(&mut th, p), 10);
    }
}

#[test]
fn a_reclaimed_cache_is_unmapped() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (p, j) = translator(2, 10);
    let mut th = JitThread::new(j.clone());
    assert_eq!(run(&mut th, p), 10);
    let (live, _) = units_now(&j.lock());
    let first = live[0].0;
    let hold = quiet_hold(&mut j.lock(), 0);
    replace_cache_now(&mut j.lock());
    replace_cache_now(&mut j.lock());
    assert_eq!(retired(&j), 1, "evicted, held");
    assert!(
        vmmate_x86::jit::cache::contains(first as u64),
        "still mapped while held"
    );
    drop(hold);
    look(&j);
    assert_eq!(retired(&j), 0);
    assert!(
        !vmmate_x86::jit::cache::contains(first as u64),
        "no longer generated code"
    );
    // SAFETY: msync only queries the range (ENOMEM when no page of it is mapped).
    let r = unsafe { libc::msync(first as *mut libc::c_void, 16384, libc::MS_ASYNC) };
    assert_eq!(
        (r, std::io::Error::last_os_error().raw_os_error()),
        (-1, Some(libc::ENOMEM)),
        "the pages are unmapped"
    );
    assert_eq!(run(&mut th, p), 10);
}

#[test]
fn a_thread_still_in_generated_code_keeps_it() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (p, j) = translator(0, 10);
    let mut th = JitThread::new(j.clone());
    assert_eq!(run(&mut th, p), 10);
    let hold = quiet_hold(&mut j.lock(), 0);
    replace_cache_now(&mut j.lock());
    replace_cache_now(&mut j.lock());
    assert_eq!(run(&mut th, p), 10);
    look(&j);
    assert_eq!(
        retired(&j),
        2,
        "kept while a thread entered before them runs"
    );
    drop(hold);
    look(&j);
    assert_eq!(retired(&j), 0, "unmapped once it left");
    assert_eq!(run(&mut th, p), 10);
}

#[test]
fn evicted_units_go_too() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (p, j) = translator(2, 10);
    let mut th = JitThread::new(j.clone());
    for k in 0..10 {
        assert_eq!(run(&mut th, p), 10, "after rotation {k}");
        replace_cache_now(&mut j.lock());
        let (live, retired) = units_now(&j.lock());
        assert!(live.len() <= 2, "{} live after {k}", live.len());
        assert_eq!(retired, 0, "the evicted unit unmapped after rotation {k}");
    }
}

#[test]
fn arm64ec_entries_into_an_unmapped_cache_go_with_it() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (p, j) = translator(2, 10);
    let mut th = JitThread::new(j.clone());
    assert_eq!(run(&mut th, p), 10);
    // (target, ec_call) as the indirect stub stores it for an ARM64EC target
    let ec = ec_call_now(&j.lock());
    table_put_now(&mut j.lock(), 0x7000_1000, ec);
    replace_cache_now(&mut j.lock());
    assert_eq!(
        table_get_now(&j.lock(), 0x7000_1000),
        Some(ec),
        "a rotation keeps the table"
    );
    replace_cache_now(&mut j.lock());
    assert_eq!(
        retired(&j),
        0,
        "the unit holding that ec_call evicted and unmapped"
    );
    assert_eq!(
        table_get_now(&j.lock(), 0x7000_1000),
        None,
        "its ARM64EC entry went with it"
    );
    assert_eq!(run(&mut th, p), 10);
}

/// Threads loop through calls (predicted returns) while caches are replaced or units evicted
/// and unmapped under them.
fn runners_keep_right_results(units: u8) {
    let (p, j) = translator(units, 3000);
    if units != 0 {
        force_veneers(&mut j.lock(), true);
    }
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        for _ in 0..3 {
            let (j, stop) = (j.clone(), &stop);
            sc.spawn(move || {
                let mut th = JitThread::new(j);
                while !stop.load(Ordering::Relaxed) {
                    assert_eq!(run(&mut th, p), 3000);
                }
            });
        }
        for _ in 0..40 {
            replace_cache_now(&mut j.lock());
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        stop.store(true, Ordering::Relaxed);
    });
    look(&j);
    assert_eq!(
        retired(&j),
        0,
        "every retired cache unmapped once the runners stopped"
    );
}

#[test]
fn runners_keep_right_results_while_replaced_caches_go() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    runners_keep_right_results(0);
}

#[test]
fn runners_keep_right_results_while_evicted_units_go() {
    let _s = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    runners_keep_right_results(3);
}
