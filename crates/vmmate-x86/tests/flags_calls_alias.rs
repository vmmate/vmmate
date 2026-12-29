//! The flag look-ahead reads a code page of shared memory whose writable view an
//! alias write fault disarmed while the page itself stayed write-protected (the view the code
//! runs from is writable, so its slot is PROTECTED and outlives the drop of its code). The look-ahead must
//! arm that view again before it reads (`smc::protect`, `retrack`), not take the page as
//! tracked: a write through the view between the read and the publish otherwise lands unseen,
//! and the publish arms the view again but reads nothing again. The write is made at the start
//! of the publish (`PUBLISH_HOOK`) with no fault in this process, as another thread or process
//! would. Its own test binary: smc, the fault handler and the publish hook are process-wide.

#[path = "flags_ahead/common.rs"]
mod common;

use common::*;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vmmate_x86::jit::{Config, PUBLISH_HOOK, fault, smc};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const SIZE: usize = 0x10000;

/// The caller's entry (the hook writes once, at its publish), the target in the writable view.
static ENTRY: AtomicU64 = AtomicU64::new(0);
static TARGET_W: AtomicU64 = AtomicU64::new(0);
static LANDED: AtomicBool = AtomicBool::new(false);

extern "C" fn rewrite(rip: u64) {
    let e = ENTRY.load(Ordering::SeqCst);
    if rip == e
        && ENTRY
            .compare_exchange(e, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        LANDED.store(
            write_unfaulted(TARGET_W.load(Ordering::SeqCst), &SETB_DL),
            Ordering::SeqCst,
        );
    }
}

/// A view of `fd` (MAP_SHARED) with `prot`.
fn view(fd: i32, prot: i32) -> u64 {
    // SAFETY: a fresh shared mapping of our own file.
    let m = unsafe { libc::mmap(std::ptr::null_mut(), SIZE, prot, libc::MAP_SHARED, fd, 0) };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn go(emu: &mut Emulator, rip: u64, rax: u64, rbx: u64) -> (Exit, CpuState) {
    let mut cpu = CpuState::new();
    cpu.rip = rip;
    cpu.gpr[0] = rax;
    cpu.gpr[3] = rbx;
    cpu.set_rflags(0x202);
    // SAFETY: the code lies in our views; it touches no memory.
    let e = unsafe { emu.run(&mut cpu) };
    (e, cpu)
}

#[test]
fn a_write_through_a_disarmed_view_during_the_translation_is_seen() {
    smc::enable();
    fault::install_guest_faults();
    let dir = std::env::temp_dir().join(format!("vmm-flags-alias-{}", std::process::id()));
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
    // the view the code runs from, writable (so the smc table write-protects it: PROTECTED,
    // kept by a drop of its code) and a long-lived writable view
    let x = view(fd, libc::PROT_READ | libc::PROT_WRITE);
    let w = view(fd, libc::PROT_READ | libc::PROT_WRITE);
    let obj = testkit::assemble(SRC).expect("assemble");
    let code = &obj.text[obj.sym("entry")..];
    store(w, code);
    let off_end = (obj.sym("end") - obj.sym("entry")) as u64;
    let off_t = (obj.sym("target") - obj.sym("entry")) as u64;
    let (end, t) = (x + off_end, x + off_t);
    let ps = smc::page_size();
    assert_ne!(t & !(ps - 1), x & !(ps - 1));
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    for e in [end, t + 3, t + 8] {
        emu.add_exit(e);
    }
    // the target's page holds a translation (its writable view armed), then a write through
    // that view faults: the translation goes, the view is disarmed, the page stays protected
    assert_eq!(go(&mut emu, t, 0, 0).0, Exit::Boundary(t + 8));
    let faults = smc::ALIAS_FAULTS.load(Ordering::Relaxed);
    store(w + off_t, &bytes_at(t, 3));
    assert!(
        smc::tracked(t) && write_unfaulted(w + off_t, &bytes_at(t, 3)),
        "the target's page is not still protected with its writable view disarmed"
    );
    assert!(
        smc::ALIAS_FAULTS.load(Ordering::Relaxed) > faults,
        "no alias write fault: the case does not set up a disarmed view"
    );
    // the caller: its look-ahead reads the target's page; at its publish, a write through the
    // writable view that takes no fault
    TARGET_W.store(w + off_t, Ordering::SeqCst);
    ENTRY.store(x, Ordering::SeqCst);
    PUBLISH_HOOK.store(rewrite as extern "C" fn(u64) as usize, Ordering::SeqCst);
    let (e, _) = go(&mut emu, x, 5, 5);
    PUBLISH_HOOK.store(0, Ordering::SeqCst);
    assert_eq!(e, Exit::Boundary(end));
    assert_eq!(ENTRY.load(Ordering::SeqCst), 0, "the hook did not run");
    let landed = LANDED.load(Ordering::SeqCst);
    // 1 - 2: the branch is taken; the target is setb when the write landed
    let (e, cpu) = go(&mut emu, x, 1, 2);
    let _ = std::fs::remove_dir_all(&dir);
    if landed {
        assert_eq!(e, Exit::Boundary(t + 3));
        assert_eq!(
            cpu.gpr[2] & 0xff,
            1,
            "a write through the disarmed view landed unseen: the caller kept its skipped CF store"
        );
    } else {
        assert_eq!(e, Exit::Boundary(t + 8));
    }
}
