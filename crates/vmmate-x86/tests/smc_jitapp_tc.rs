//! XPERF-JITAPP with the persistent cache on (x64's engine default): a data write next
//! to hot code parks its blocks, and the next run revives them instead of translating them again,
//! as with the cache off (tests/smc_jitapp.rs). Before the fix the cache's read tracking kept
//! revival off while parking went on. Its own test binary: the cache mode is process-wide
//! (`VMMATE_X86_TC`), and smc and the fault handler too.

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, Config, JitThread, SharedJit, coverage, fault, smc};
use vmmate_x86::{CpuState, Exit};

const MAIN: u64 = 0x000;
/// Eight leaf functions, 16 bytes apart: `add eax, i + 1; ret`.
const F: u64 = 0x100;
const NF: u64 = 8;
/// A data word next to the code.
const DATA: u64 = 0xf00;
const EXIT: u64 = 0xff0;

fn put(at: u64, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, b) };
    }
}

/// `e8/e9 rel32` at `at` to `to`.
fn branch(op: u8, at: u64, to: u64) -> [u8; 5] {
    let r = (to.wrapping_sub(at + 5) as u32).to_le_bytes();
    [op, r[0], r[1], r[2], r[3]]
}

/// MAIN calls the eight functions `iters` times, then leaves at EXIT (eax = iters * 36).
fn build(p: u64, iters: u32) {
    let mut m = vec![0xb9];
    m.extend_from_slice(&iters.to_le_bytes());
    let l = p + MAIN + 5;
    for i in 0..NF {
        let at = p + MAIN + m.len() as u64;
        m.extend_from_slice(&branch(0xe8, at, p + F + 16 * i));
    }
    m.extend_from_slice(&[0xff, 0xc9]);
    let at = p + MAIN + m.len() as u64;
    m.extend_from_slice(&[0x75, (l.wrapping_sub(at + 2)) as u8]);
    let at = p + MAIN + m.len() as u64;
    m.extend_from_slice(&branch(0xe9, at, p + EXIT));
    put(p + MAIN, &m);
    for i in 0..NF {
        let mut f = vec![0x05];
        f.extend_from_slice(&(i as u32 + 1).to_le_bytes());
        f.push(0xc3);
        put(p + F + 16 * i, &f);
    }
}

fn run(th: &mut JitThread, p: u64) -> u64 {
    let mut stack = [0u64; 64];
    stack[56] = p + EXIT;
    let mut cpu = CpuState::new();
    cpu.rip = p + MAIN;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * 56;
    // SAFETY: the code lies in our mapping, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(p + EXIT));
    cpu.gpr[0]
}

fn counts() -> [u64; 3] {
    [
        coverage::TRANSLATED_BLOCKS.load(Ordering::Relaxed),
        jit::JITAPP_PARKED.load(Ordering::Relaxed),
        jit::JITAPP_REVIVED.load(Ordering::Relaxed),
    ]
}

#[test]
fn a_data_write_next_to_code_revives_its_blocks_with_the_cache_on() {
    let root = std::env::temp_dir().join(format!("vmm-jitapp-tc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "1");
        std::env::set_var("VMMATE_X86_TC_KEY", "7a9c".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
    }
    smc::enable();
    fault::install_guest_faults();
    let ps = smc::page_size();
    // SAFETY: a fresh anonymous mapping of our own.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            ps as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    assert_ne!(p, libc::MAP_FAILED as u64);
    build(p, 3);
    let j = SharedJit::new(Config {
        jitapp: true,
        ..Config::default()
    });
    j.lock().add_exit(p + EXIT);
    assert!(
        vmmate_x86::jit::tc_test_on(&j.lock()),
        "the persistent cache is on"
    );
    let mut th = JitThread::new(j.clone());
    // first run: translated; a write makes the page WRITTEN; the second run's translations are
    // the ones kept
    assert_eq!(run(&mut th, p), 3 * 36);
    put(p + DATA, &[1]);
    assert_eq!(run(&mut th, p), 3 * 36);
    let c0 = counts();
    put(p + DATA, &[2]);
    assert_eq!(run(&mut th, p), 3 * 36);
    let c = counts();
    let d: [u64; 3] = std::array::from_fn(|k| c[k] - c0[k]);
    assert!(d[1] >= 3 && d[2] >= 3, "blocks parked and revived: {d:?}");
    assert_eq!(d[0], 0, "nothing translated again: {d:?}");
    drop((th, j));
    // SAFETY: our own mapping.
    unsafe { libc::munmap(p as *mut _, ps as usize) };
    let _ = std::fs::remove_dir_all(&root);
}
