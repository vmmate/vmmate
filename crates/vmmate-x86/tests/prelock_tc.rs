//! `Config::prelock` with a warm persistent cache (docs/designs/x86-emulator.md 10.65): a block
//! holding a lock's first read is not loaded as another block's successor
//! (`VMMATE_X86_TC_GROUP`) while the blocks around the atomic it leads to are missing; its own
//! miss loads those first. Its own test binary: the cache mode is process-wide
//! (`VMMATE_X86_TC`).
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::sync::Arc;

use vmmate_x86::jit::{self, Config, JitThread, SharedJit, prelock, smc};
use vmmate_x86::{CpuState, Exit};

/// A fake PE32+ image at a 64 KiB boundary: (base, size).
fn image(code: &[(u64, &[u8])]) -> (u64, u64) {
    const SIZE: u64 = 0x20000;
    // SAFETY: a fresh anonymous mapping, trimmed to a 64 KiB aligned image below.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (SIZE + 0x10000) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    assert_ne!(m, libc::MAP_FAILED as u64);
    let base = (m + 0xffff) & !0xffff;
    // SAFETY: inside the mapping.
    unsafe {
        let p = base as *mut u8;
        std::ptr::write_bytes(p.add(0x1000), 0xcc, 0x4000);
        *p = b'M';
        *p.add(1) = b'Z';
        *(p.add(60) as *mut u32) = 0x80;
        let pe = p.add(0x80);
        pe.copy_from([b'P', b'E', 0, 0].as_ptr(), 4);
        *(pe.add(8) as *mut u32) = 0x5eed_0002;
        *(pe.add(24) as *mut u16) = 0x20b;
        *(pe.add(24 + 24) as *mut u64) = base;
        *(pe.add(24 + 56) as *mut u32) = SIZE as u32;
        for (rva, bytes) in code {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(*rva as usize), bytes.len());
        }
        assert_eq!(libc::mprotect(p.cast(), SIZE as usize, libc::PROT_READ), 0);
    }
    (base, SIZE)
}

/// mov eax, [rcx]; test eax, eax; je slow; mov eax, 10; ret;
/// slow: mov eax, 1; xchg [rcx], eax; test eax, eax; je init; mov eax, 40; ret;
/// init: mov dword [rcx], 2; mov eax, 20; ret
const LOCK: [u8; 45] = [
    0x8b, 0x01, 0x85, 0xc0, 0x74, 0x06, 0xb8, 10, 0, 0, 0, 0xc3, // 0x00
    0xb8, 1, 0, 0, 0, 0x87, 0x01, 0x85, 0xc0, 0x74, 0x06, 0xb8, 40, 0, 0, 0, 0xc3, // 0x0c
    0xc7, 0x01, 2, 0, 0, 0, 0xb8, 20, 0, 0, 0, 0xc3, // 0x1d
    0xcc, 0xcc, 0xcc, 0xcc,
];
const W: u64 = 0xc000;
const X: u64 = 0xd000;
const SLOW: u64 = X + 0x0c;
const CONT: u64 = X + 0x17;
const INIT: u64 = X + 0x1d;
const EXIT: u64 = 0xe000;

struct Proc {
    shared: Arc<SharedJit>,
    th: JitThread,
    base: u64,
    state: Box<u32>,
    stack: Vec<u64>,
}

impl Proc {
    /// A new process, as far as the cache knows.
    fn new(base: u64, prelock: bool) -> Proc {
        jit::tc_test_reset();
        prelock::test_reset();
        let shared = SharedJit::new(Config {
            prelock,
            ..Config::default()
        });
        shared.lock().add_exit(base + EXIT);
        let th = JitThread::new(shared.clone());
        Proc {
            shared,
            th,
            base,
            state: Box::new(0),
            stack: vec![0; 512],
        }
    }

    /// Enter W: with `r8` = 0 it goes on to X, else it returns 7.
    fn run(&mut self, state: u32, r8: u64) -> u64 {
        *self.state = state;
        let n = self.stack.len() - 8;
        self.stack[n] = self.base + EXIT;
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = self.base + W;
        cpu.gpr[1] = &raw mut *self.state as u64;
        cpu.gpr[4] = &raw mut self.stack[n] as u64;
        cpu.gpr[8] = r8;
        // SAFETY: code, state and stack are ours.
        let e = unsafe { self.th.run(&mut cpu) };
        assert_eq!(e, Exit::Boundary(self.base + EXIT));
        cpu.gpr[0] & 0xffff_ffff
    }

    fn has(&self, rva: u64) -> bool {
        jit::block_span_now(&self.shared.lock(), self.base + rva).is_some()
    }
}

#[test]
fn a_cached_lock_read_waits_for_the_blocks_around_its_atomic() {
    let root = std::env::temp_dir().join(format!("vmmate-prelocktc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: set before any thread or Jit reads them (this test is alone in its binary).
    unsafe {
        std::env::set_var("VMMATE_X86_TC", "1");
        std::env::set_var("VMMATE_X86_TC_KEY", "5eed".repeat(16));
        std::env::set_var("VMMATE_X86_TC_CHECKPOINT_S", "0");
        std::env::set_var("VMMATE_X86_TC_DIR", &root);
    }
    smc::enable();
    jit::fault::install();
    // W: test r8d, r8d; je X; mov eax, 7; ret
    let mut w = vec![0x45, 0x85, 0xc0, 0x0f, 0x84];
    w.extend(((X - (W + 9)) as u32).to_le_bytes());
    w.extend([0xb8, 7, 0, 0, 0, 0xc3]);
    let (base, _) = image(&[(W, &w), (X, &LOCK)]);

    // every path once, so that every block is in the cache
    let mut p = Proc::new(base, false);
    assert_eq!(p.run(2, 1), 7);
    assert_eq!(p.run(2, 0), 10);
    assert_eq!(p.run(0, 0), 20);
    assert_eq!(p.run(1, 0), 10);
    drop(p);
    jit::tc_finish();

    // off: W brings X with it
    let mut p = Proc::new(base, false);
    assert_eq!(p.run(2, 1), 7);
    assert!(p.has(X), "X loaded as W's successor");
    drop(p);

    // on: X is left to its own miss, which has the blocks around the atomic first
    let mut p = Proc::new(base, true);
    assert_eq!(p.run(2, 1), 7);
    assert!(p.has(W));
    assert!(!p.has(X), "X visible before the blocks around its atomic");
    assert_eq!(p.run(2, 0), 10);
    for rva in [X, SLOW, INIT, CONT] {
        assert!(p.has(rva), "{rva:#x}");
    }
    let c = prelock::test_counts();
    assert_eq!(c[prelock::GROUPS], 1, "{c:?}");
    assert!(c[prelock::CACHE_LOADED] >= 2, "{c:?}");
    assert_eq!(p.run(0, 0), 20);
    assert_eq!(*p.state, 2);
    let _ = std::fs::remove_dir_all(&root);
}
