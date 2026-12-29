//! MASKMOVDQU / MASKMOVQ are all or nothing (review of app-v4, 2026-10-29): when a selected
//! byte lies on an inaccessible page, the guest gets the fault and no byte is written, also
//! the ones before it on an accessible page (the interpreter stored byte by byte, so the
//! bytes before the bad page were already written when it faulted). Interpreter and JIT.
//!
//! Its own test binary: the fault handler is process-wide.

use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::state::reg;
use vmmate_x86::{CpuState, Exit, Fault};

fn ps() -> u64 {
    smc::page_size()
}

/// Two pages: code and data on the first (read/write), the second never accessible.
fn map2() -> u64 {
    // SAFETY: a fresh anonymous mapping of our own; then the second page's protection.
    unsafe {
        let m = libc::mmap(
            std::ptr::null_mut(),
            (2 * ps()) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        assert_ne!(m, libc::MAP_FAILED);
        let t = m as u64 + ps();
        assert_eq!(
            libc::mprotect(t as *mut _, ps() as usize, libc::PROT_NONE),
            0
        );
        m as u64
    }
}

#[test]
fn maskmov_store_that_faults_writes_nothing() {
    fault::install_guest_faults();
    // (name, code, bytes stored)
    let cases: [(&str, &[u8], u64); 2] = [
        ("maskmovdqu", &[0x66, 0x0f, 0xf7, 0xc1], 16),
        ("maskmovq", &[0x0f, 0xf7, 0xc1], 8),
    ];
    for interp_only in [true, false] {
        for (name, code, n) in cases {
            let m = map2();
            // SAFETY: the first page of our mapping
            unsafe {
                std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len());
                *((m + code.len() as u64) as *mut u8) = 0x90;
            }
            let j = SharedJit::new(Config {
                interp_only,
                ..Config::default()
            });
            j.lock().add_exit(m + code.len() as u64 + 1);
            let mut th = JitThread::new(j.clone());
            let mut cpu = CpuState::new();
            cpu.rip = m;
            // the last n/2 bytes of page 0, then n/2 on the inaccessible page; every byte selected
            let dst = m + ps() - n / 2;
            cpu.gpr[reg::RDI] = dst;
            cpu.xmm[0] = [0x1111_1111_1111_1111, 0x2222_2222_2222_2222];
            cpu.xmm[1] = [u64::MAX, u64::MAX];
            vmmate_x86::x87::mmx_set(&mut cpu, 0, 0x3333_3333_3333_3333);
            vmmate_x86::x87::mmx_set(&mut cpu, 1, u64::MAX);
            // SAFETY: the code and the accessible bytes lie in our mapping; page 1 faults as intended.
            let e = unsafe { th.run(&mut cpu) };
            assert_eq!(
                e,
                Exit::Fault(Fault::PageFault),
                "{name} interp_only {interp_only}"
            );
            assert_eq!(cpu.rip, m, "{name}: the fault is the store's");
            // SAFETY: page 0 of our mapping
            let before = unsafe { std::slice::from_raw_parts(dst as *const u8, (n / 2) as usize) };
            assert!(
                before.iter().all(|&b| b == 0),
                "{name} interp_only {interp_only}: bytes before the bad page written: {before:02x?}"
            );
            fault::forget_cpu(&mut cpu);
            drop((th, j));
            // SAFETY: our own mapping.
            unsafe { libc::munmap(m as *mut _, (2 * ps()) as usize) };
        }
    }
}

/// The native MASKMOVDQU (`Config::maskmov_inline`, x86-emulator.md 10.54) faults as the
/// helper does: a destination across into the inaccessible page (the helper's path) and one
/// inside it (the native byte loop and STR Q), every byte or some selected: the page fault at
/// the instruction, no byte written, registers as before; once the page is writable the same
/// instruction runs again from there and stores the selected bytes.
#[test]
fn maskmovdqu_inline_faults_write_nothing_and_restart() {
    fault::install_guest_faults();
    let code = [0x66, 0x0f, 0xf7, 0xc1, 0x90]; // maskmovdqu %xmm1,%xmm0; nop
    for (at, mask) in [
        (ps() - 8, [u64::MAX, u64::MAX]),
        (ps() - 8, [0, 0x80 << 56]),
        (ps() + 0x20, [u64::MAX, u64::MAX]),
        (ps() + 0x20, [0x8000_0000_0000_0080, 0x80]),
    ] {
        let m = map2();
        // SAFETY: the first page of our mapping
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
        let j = SharedJit::new(Config {
            maskmov_inline: true,
            ..Config::default()
        });
        j.lock().add_exit(m + code.len() as u64);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.rip = m;
        cpu.gpr[reg::RDI] = m + at;
        cpu.xmm[0] = [0x1111_1111_1111_1111, 0x2222_2222_2222_2222];
        cpu.xmm[1] = mask;
        let (gpr, xmm) = (cpu.gpr, cpu.xmm);
        // SAFETY: the code lies in our mapping; page 1 faults as intended.
        let e = unsafe { th.run(&mut cpu) };
        let what = format!("rDI = m + {at:#x}, mask {mask:x?}");
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{what}");
        assert_eq!(cpu.rip, m, "{what}: the fault is the store's");
        assert_eq!((cpu.gpr, cpu.xmm), (gpr, xmm), "{what}: registers");
        // SAFETY: page 0 of our mapping
        let page0 = unsafe {
            std::slice::from_raw_parts(
                (m + code.len() as u64) as *const u8,
                (ps() as usize) - code.len(),
            )
        };
        assert!(
            page0.iter().all(|&b| b == 0),
            "{what}: a byte written before the fault"
        );
        // SAFETY: our mapping's second page
        let rc = unsafe {
            libc::mprotect(
                (m + ps()) as *mut _,
                ps() as usize,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        assert_eq!(rc, 0);
        // SAFETY: as above, now all writable
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(
            e,
            Exit::Boundary(m + code.len() as u64),
            "{what}: the restart"
        );
        for k in 0..16u64 {
            let sel = (mask[(k / 8) as usize] >> (8 * (k % 8))) & 0x80 != 0;
            let v = (cpu.xmm[0][(k / 8) as usize] >> (8 * (k % 8))) as u8;
            // SAFETY: our mapping
            let b = unsafe { *((m + at + k) as *const u8) };
            assert_eq!(
                b,
                if sel { v } else { 0 },
                "{what}: byte {k} after the restart"
            );
        }
        fault::forget_cpu(&mut cpu);
        drop((th, j));
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, (2 * ps()) as usize) };
    }
}

/// VMASKMOVDQU (review B M2) is all or nothing as MASKMOVDQU is: across into the inaccessible
/// page (the helper's path) and inside it (the inline byte loop and STR Q), in the interpreter,
/// the JIT's helper and the inline path: the fault at the instruction, no byte written,
/// registers (upper halves included) as before.
#[test]
fn vmaskmovdqu_store_that_faults_writes_nothing() {
    fault::install_guest_faults();
    let code = [0xc5, 0xf9, 0xf7, 0xc1, 0x90]; // vmaskmovdqu %xmm1,%xmm0; nop
    for (name, interp_only, maskmov_inline) in [
        ("interp", true, false),
        ("jit", false, false),
        ("jit-inline", false, true),
    ] {
        for (at, mask) in [
            (ps() - 8, [u64::MAX, u64::MAX]),
            (ps() + 0x20, [u64::MAX, u64::MAX]),
            (ps() + 0x20, [0x8000_0000_0000_0080, 0x80]),
        ] {
            let m = map2();
            // SAFETY: the first page of our mapping
            unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
            let j = SharedJit::new(Config {
                interp_only,
                maskmov_inline,
                ..Config::default()
            });
            j.lock().add_exit(m + code.len() as u64);
            let mut th = JitThread::new(j.clone());
            let mut cpu = CpuState::new();
            cpu.rip = m;
            cpu.gpr[reg::RDI] = m + at;
            cpu.xmm[0] = [0x1111_1111_1111_1111, 0x2222_2222_2222_2222];
            cpu.xmm[1] = mask;
            cpu.ymmh[0] = [0x3333_3333_3333_3333, 0x4444_4444_4444_4444];
            cpu.ymmh[1] = [0x5555_5555_5555_5555, 0x6666_6666_6666_6666];
            let (gpr, xmm, ymmh) = (cpu.gpr, cpu.xmm, cpu.ymmh);
            // SAFETY: the code lies in our mapping; page 1 faults as intended.
            let e = unsafe { th.run(&mut cpu) };
            let what = format!("{name}: rDI = m + {at:#x}, mask {mask:x?}");
            assert_eq!(e, Exit::Fault(Fault::PageFault), "{what}");
            assert_eq!(cpu.rip, m, "{what}: the fault is the store's");
            assert_eq!(
                (cpu.gpr, cpu.xmm, cpu.ymmh),
                (gpr, xmm, ymmh),
                "{what}: registers"
            );
            // SAFETY: page 0 of our mapping
            let page0 = unsafe {
                std::slice::from_raw_parts(
                    (m + code.len() as u64) as *const u8,
                    (ps() as usize) - code.len(),
                )
            };
            assert!(
                page0.iter().all(|&b| b == 0),
                "{what}: a byte written before the fault"
            );
            fault::forget_cpu(&mut cpu);
            drop((th, j));
            // SAFETY: our own mapping.
            unsafe { libc::munmap(m as *mut _, (2 * ps()) as usize) };
        }
    }
}
