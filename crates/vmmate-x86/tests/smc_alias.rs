//! Double-mapped guest code (.NET's W^X: code runs from one view of a shared section and is
//! written through other, read-write views of it). A write through a writable view never touches
//! the executable view's pages, so the translations of the code must be dropped through the
//! alias tracking (jit/smc.rs `AliasIndex`): the writable views' pages are write-protected while
//! code from the same bytes is translated. Its own test binary: smc and the fault handler are
//! process-wide.

use std::os::fd::AsRawFd;
use std::sync::atomic::Ordering;
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::{CpuState, Exit};

const SIZE: usize = 0x10000;

/// A view of `fd` (MAP_SHARED) with `prot`.
fn view(fd: i32, prot: i32) -> u64 {
    // SAFETY: a fresh shared mapping of our own file.
    let m = unsafe { libc::mmap(std::ptr::null_mut(), SIZE, prot, libc::MAP_SHARED, fd, 0) };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

/// `mov eax, v` at `w + off` (written through the view at `w`).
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

#[test]
fn writes_through_another_view_drop_the_translation() {
    smc::enable();
    fault::install_guest_faults();
    let dir = std::env::temp_dir().join(format!("vmm-smc-alias-{}", std::process::id()));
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
    // the executable view (guest code: read-only on the host) and a long-lived writable view
    let x = view(fd, libc::PROT_READ);
    let w = view(fd, libc::PROT_READ | libc::PROT_WRITE);
    let off = 0x2100;
    emit(w, off, 7);
    let shared = SharedJit::new(Config::default());
    shared.lock().add_exit(x + off + 7);
    let mut th = JitThread::new(shared.clone());
    let mut stack = vec![0u64; 512];
    assert_eq!(run(&mut th, x + off, &mut stack), 7);

    // a rewrite through the writable view, without any notification
    let faults = smc::ALIAS_FAULTS.load(Ordering::Relaxed);
    emit(w, off, 9);
    assert!(
        smc::ALIAS_FAULTS.load(Ordering::Relaxed) > faults,
        "no alias write fault"
    );
    assert_eq!(
        run(&mut th, x + off, &mut stack),
        9,
        "stale code ran after a write through the other view"
    );

    // many rewrites of the same bytes
    for v in 100..300 {
        emit(w, off, v);
        assert_eq!(run(&mut th, x + off, &mut stack), v as u64);
    }

    // a view mapped after the code was translated (what ntdll's mapping hook reports)
    let w2 = view(fd, libc::PROT_READ | libc::PROT_WRITE);
    shared.lock().alias_refresh(w2, SIZE as u64);
    emit(w2, off, 11);
    assert_eq!(
        run(&mut th, x + off, &mut stack),
        11,
        "stale code after a write through a fresh view"
    );

    // a writable executable view (PAGE_EXECUTE_READWRITE: its code page is write-protected by
    // the tracker itself) and its aliases: after an alias write fault the code page keeps its
    // state, and the next translation must watch the alias again
    let off2 = 0x5040;
    emit(w, off2, 21);
    let xw = view(fd, libc::PROT_READ | libc::PROT_WRITE);
    shared.lock().add_exit(xw + off2 + 7);
    for v in 22..40 {
        assert_eq!(run(&mut th, xw + off2, &mut stack), v as u64 - 1);
        emit(w, off2, v);
    }
    assert_eq!(
        run(&mut th, xw + off2, &mut stack),
        39,
        "stale code in a writable executable view"
    );

    // SAFETY: unmapping our own views.
    unsafe {
        libc::munmap(w as *mut libc::c_void, SIZE);
        libc::munmap(w2 as *mut libc::c_void, SIZE);
        libc::munmap(xw as *mut libc::c_void, SIZE);
    }
    drop(th);
    drop(shared);
    // SAFETY: as above.
    unsafe { libc::munmap(x as *mut libc::c_void, SIZE) };
    let _ = std::fs::remove_dir_all(&dir);
}
