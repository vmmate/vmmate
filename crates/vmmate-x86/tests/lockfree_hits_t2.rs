//! LOCKFREE-HITS (`Config::lockfree_hits`) with tier 2 on: link exits deferred while
//! the lock is busy are replayed at the thread's next lock take, and a tier-2 want a replay makes
//! is taken back so the head's next live exit asks with the thread at the head.
//! Its own test binary: it installs the guest fault handlers, which the other
//! lock-free tests' host writes to translated pages must not meet.

use vmmate_x86::jit::{Config, JitThread, SharedJit, lockfree_counts};
use vmmate_x86::{CpuState, Exit};

const SIZE: usize = 0x10000;
const EXIT: u64 = 0x300;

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

fn put(a: u64, bytes: &[u8]) {
    for (i, &b) in bytes.iter().enumerate() {
        // SAFETY: inside our mapping.
        unsafe { std::ptr::write_volatile((a + i as u64) as *mut u8, b) };
    }
}

/// A loop head's back-edge exits are deferred while another thread holds
/// the lock, the loop ends, and the replay happens at a dispatcher lookup (no tier-2 want is
/// taken there) with the heat crossing its threshold. The head must still tier up at its next
/// live exit: the replay took its want back (not tried, heat one short) and left the slot
/// unlinked, where an unanswered want kept it tried and linked it for good.
#[test]
fn a_head_whose_hot_exits_were_deferred_still_tiers_up() {
    vmmate_x86::jit::fault::install_guest_faults();
    let p = anon();
    let (l, x) = (p + 0x1000, p + 0x1100);
    // L: add rax, rcx; dec ecx; jnz L; jmp rdx (to X: an indirect jump, never threaded)
    put(l, &[0x48, 0x01, 0xc8, 0xff, 0xc9, 0x75, 0xf9, 0xff, 0xe2]);
    // X: jmp EXIT
    let mut c = vec![0xe9];
    c.extend_from_slice(&((p + EXIT).wrapping_sub(x + 5) as u32).to_le_bytes());
    put(x, &c);
    let j = SharedJit::new(Config {
        tier2: 4,
        tier2_heat: 4,
        ..Config::default()
    });
    j.lock().add_exit(p + EXIT);
    let go = |th: &mut JitThread, n: u64, to: u64| {
        let mut cpu = CpuState::new();
        cpu.rip = l;
        cpu.gpr[1] = n;
        cpu.gpr[2] = to;
        // SAFETY: the code lies in our mapping; it touches no memory.
        assert_eq!(unsafe { th.run(&mut cpu) }, Exit::Boundary(p + EXIT));
        cpu.gpr[0]
    };
    let mut th = JitThread::new(j.clone());
    // L translated, its back edge never taken
    assert_eq!(go(&mut th, 1, p + EXIT), 1);
    let regions = vmmate_x86::jit::tier2_stats().regions;
    let held = j.lock();
    let ready = std::sync::atomic::AtomicBool::new(false);
    let (sum, counts) = std::thread::scope(|sc| {
        let r = sc.spawn(|| {
            ready.store(true, std::sync::atomic::Ordering::Release);
            let s = go(&mut th, 6, x);
            (s, lockfree_counts(&th))
        });
        // (the runner's 5 deferrals take microseconds once it runs; the lock is held until
        // well after it started)
        while !ready.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(held);
        r.join().unwrap()
    });
    assert_eq!(sum, 21);
    assert_eq!(counts[6], 5, "5 back-edge exits deferred: {counts:?}");
    assert_eq!(vmmate_x86::jit::tier2_stats().regions, regions);
    assert_eq!(go(&mut th, 100, x), 5050);
    assert!(
        vmmate_x86::jit::tier2_stats().regions > regions,
        "the head tiered up at its next live exit: {:#?}",
        vmmate_x86::jit::tier2_log()
    );
}
