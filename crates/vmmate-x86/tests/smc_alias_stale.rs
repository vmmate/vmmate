//! An alias slot outlives its view (compat-triage1, 2026-11-02): .NET's W^X code heap writes
//! through short-lived read-write views; one that aliases translated code is write-protected
//! (jit/smc.rs alias tracking), then unmapped with no notification that drops its slot. Other
//! memory mapped at that address next must not inherit the write protection when Wine applies
//! its protection through the engine's host filter (`host_filter_begin`/`host_filter_page`,
//! emu-12b): before the fix the filter kept write access off the new memory, the write fault found
//! the alias no longer intact, removed the slot and had nothing to restore, and the write became
//! an access violation (several .NET apps: "Internal CLR error 0x80131506"). Its own test
//! binary: smc and the fault handler are process-wide.

use std::os::fd::AsRawFd;
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::{CpuState, Exit};

const SIZE: usize = 0x10000;

fn view(fd: i32, prot: i32) -> u64 {
    // SAFETY: a fresh shared mapping of our own file.
    let m = unsafe { libc::mmap(std::ptr::null_mut(), SIZE, prot, libc::MAP_SHARED, fd, 0) };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn emit(w: u64, off: u64, v: u32) {
    let b = v.to_le_bytes();
    let code = [0xb8, b[0], b[1], b[2], b[3], 0x90, 0x90];
    for (i, &c) in code.iter().enumerate() {
        // SAFETY: inside our writable view.
        unsafe { std::ptr::write_volatile((w + off + i as u64) as *mut u8, c) };
    }
}

fn run(th: &mut JitThread, rip: u64, stack: &mut [u64]) -> u64 {
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[4] = stack.as_mut_ptr() as u64 + 8 * (stack.len() as u64 - 12);
    // SAFETY: the code lies in our views, the stack is ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(rip + 7));
    cpu.gpr[0]
}

/// Whether `a` is writable on the host, probed without a fault: the kernel's read(2) of one byte
/// into it fails with EFAULT when it is not.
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

#[test]
fn memory_mapped_where_a_dropped_alias_was_stays_writable() {
    smc::enable();
    fault::install_guest_faults();
    let dir = std::env::temp_dir().join(format!("vmm-smc-alias-stale-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("section");
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    f.set_len(SIZE as u64).unwrap();
    let fd = f.as_raw_fd();
    let x = view(fd, libc::PROT_READ);
    let w = view(fd, libc::PROT_READ | libc::PROT_WRITE);
    let off = 0x2100;
    emit(w, off, 7);
    let shared = SharedJit::new(Config::default());
    shared.lock().add_exit(x + off + 7);
    let mut th = JitThread::new(shared.clone());
    let mut stack = vec![0u64; 512];
    assert_eq!(run(&mut th, x + off, &mut stack), 7);
    let ps = smc::page_size();
    let page = (w + off) & !(ps - 1);
    assert!(
        !writable(page),
        "precondition: the alias page is write-protected"
    );

    // the view goes (no notification), private memory is mapped at its address
    // SAFETY: replacing our own view with fresh anonymous memory at the same address.
    let m = unsafe {
        libc::mmap(
            w as *mut libc::c_void,
            SIZE,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    assert_eq!(m as u64, w);
    // Wine commits it read-write: mprotect_range through the engine's host filter
    let lo = w;
    let end = w + SIZE as u64;
    let mode = smc::host_filter_begin(lo, end);
    let mut p = lo;
    while p < end {
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let apply = if mode == smc::FILTER_PAGES {
            smc::host_filter_page(p, prot)
        } else {
            prot
        };
        // SAFETY: our own anonymous memory
        unsafe { libc::mprotect(p as *mut libc::c_void, ps as usize, apply) };
        p += ps;
    }
    if mode != smc::FILTER_OFF {
        smc::host_filter_end();
    }
    assert!(
        writable(page),
        "memory mapped where a dropped alias was kept the alias's write protection"
    );
    // a plain write lands (before the fix: SIGSEGV of the test process)
    // SAFETY: our own read-write memory
    unsafe { std::ptr::write_volatile((page + 0x10) as *mut u32, 0x1234) };

    // the code still runs and still sees writes through a new view
    let w2 = view(fd, libc::PROT_READ | libc::PROT_WRITE);
    shared.lock().alias_refresh(w2, SIZE as u64);
    emit(w2, off, 11);
    assert_eq!(run(&mut th, x + off, &mut stack), 11);

    // SAFETY: unmapping our own memory.
    unsafe {
        libc::munmap(w as *mut libc::c_void, SIZE);
        libc::munmap(w2 as *mut libc::c_void, SIZE);
    }
    drop(th);
    drop(shared);
    // SAFETY: as above.
    unsafe { libc::munmap(x as *mut libc::c_void, SIZE) };
    let _ = std::fs::remove_dir_all(&dir);
}
