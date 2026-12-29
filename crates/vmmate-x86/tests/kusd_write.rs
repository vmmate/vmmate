//! KUSER_SHARED_DATA (`mem::KUSD = 0x7ffe_0000`) is read-only to user mode on Windows:
//! interpreter reads keep redirecting to `set_kusd_redirect`'s target page, while
//! any write into the KUSD page (with or without a redirect set) must raise a write
//! `Fault::PageFault` at the exact faulting instruction/element with exact x86 state and must
//! leave the redirect target untouched.
//!
//! Its own test binary: both the guest-fault handler and `mem::set_kusd_redirect` are
//! process-wide.

use std::sync::Mutex;
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::mem;
use vmmate_x86::state::{fault as flt, fl, reg};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Exit, Fault};

static SERIAL: Mutex<()> = Mutex::new(());

fn ps() -> u64 {
    smc::page_size()
}

fn map(pages: u64) -> u64 {
    // SAFETY: fresh anonymous mapping owned by this test.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (pages * ps()) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn unmap(at: u64, pages: u64) {
    // SAFETY: unmaps a mapping created by `map`.
    unsafe { libc::munmap(at as *mut _, (pages * ps()) as usize) };
}

fn put(at: u64, data: &[u8]) {
    for (i, &b) in data.iter().enumerate() {
        // SAFETY: inside caller's writable mapping.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, b) };
    }
}

fn read_bytes(at: u64, n: u64) -> Vec<u8> {
    // SAFETY: inside caller's readable mapping.
    (0..n)
        .map(|i| unsafe { std::ptr::read_volatile((at + i) as *const u8) })
        .collect()
}

fn interp_cfg() -> Config {
    Config {
        interp_only: true,
        ..Config::default()
    }
}

/// Sentinel contents for the 4 KiB KUSD redirect target page.
fn kusd_sentinel() -> Vec<u8> {
    (0..0x1000u64)
        .map(|i| ((i.wrapping_mul(37).wrapping_add(11)) & 0xff) as u8)
        .collect()
}

struct RedirectGuard {
    target: u64,
}

impl RedirectGuard {
    fn new() -> (Self, Vec<u8>) {
        let target = map(1);
        let sentinel = kusd_sentinel();
        put(target, &sentinel);
        mem::set_kusd_redirect(target);
        (Self { target }, sentinel)
    }
}

impl Drop for RedirectGuard {
    fn drop(&mut self) {
        mem::set_kusd_redirect(0);
        unmap(self.target, 1);
    }
}

fn run_one(op: &[u8], prep: impl FnOnce(&mut CpuState)) -> (Exit, CpuState, u64, u64) {
    let code = map(1);
    let first = code + 0x100;
    put(first, op);
    put(first + op.len() as u64, &[0x90]);
    let end = first + op.len() as u64;

    let j = SharedJit::new(interp_cfg());
    j.lock().add_exit(end);
    let mut th = JitThread::new(j.clone());
    let mut cpu = CpuState::new();
    cpu.rip = first;
    prep(&mut cpu);

    // SAFETY: code lives in our mapping; data accesses into KUSD fault as intended.
    let e = unsafe { th.run(&mut cpu) };
    drop((th, j));
    unmap(code, 1);
    (e, cpu, first, end)
}

#[test]
fn mov_stores_to_kusd_fault_and_leave_target_untouched() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let (guard, sentinel) = RedirectGuard::new();

    let mov_stores: [(&str, &[u8]); 4] = [
        ("mov [rdi], al", &[0x88, 0x07]),
        ("mov [rdi], ax", &[0x66, 0x89, 0x07]),
        ("mov [rdi], eax", &[0x89, 0x07]),
        ("mov [rdi], rax", &[0x48, 0x89, 0x07]),
    ];
    for (name, op) in mov_stores {
        let addr = mem::KUSD + 0x320;
        let (e, cpu, first, _) = run_one(op, |c| {
            c.gpr[reg::RDI] = addr;
            c.gpr[reg::RAX] = 0xdead_beef_cafe_babe;
        });
        assert!(
            read_bytes(guard.target, 0x1000) == sentinel,
            "{name}: write landed in redirect target (exit={e:?})"
        );
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{name}: must fault");
        assert_eq!(cpu.rip, first, "{name}: RIP at instruction");
        assert_eq!(cpu.fault_addr, addr, "{name}: fault_addr");
        assert_ne!(cpu.fault_info & flt::WRITE, 0, "{name}: write fault");
    }
}

#[test]
fn rep_stos_to_kusd_faults_and_leaves_target_untouched() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let (guard, sentinel) = RedirectGuard::new();

    // Forward and backward (DF=1) REP STOSB/W/D/Q.
    let rep_stos: [(&str, &[u8]); 4] = [
        ("rep stosb", &[0xf3, 0xaa]),
        ("rep stosw", &[0x66, 0xf3, 0xab]),
        ("rep stosd", &[0xf3, 0xab]),
        ("rep stosq", &[0xf3, 0x48, 0xab]),
    ];
    for (name, op) in rep_stos {
        for (dir, df) in [("fwd", 0u64), ("bwd", fl::DF)] {
            for rax in [0u64, 0xaaaa_aaaa_aaaa_aaaa, 0x0102_0304_0506_0708] {
                for count in [16u64, 256] {
                    let addr = mem::KUSD + 0x200;
                    let (e, cpu, first, _) = run_one(op, |c| {
                        c.flags.rflags |= df;
                        c.gpr[reg::RDI] = addr;
                        c.gpr[reg::RCX] = count;
                        c.gpr[reg::RAX] = rax;
                    });
                    assert!(
                        read_bytes(guard.target, 0x1000) == sentinel,
                        "{name} {dir} rax={rax:#x} count={count}: write landed in redirect target (exit={e:?})"
                    );
                    assert_eq!(
                        e,
                        Exit::Fault(Fault::PageFault),
                        "{name} {dir} rax={rax:#x} count={count}: must fault"
                    );
                    assert_eq!(cpu.rip, first, "{name} {dir}: RIP");
                    assert_eq!(cpu.fault_addr, addr, "{name} {dir}: fault_addr");
                    assert_ne!(cpu.fault_info & flt::WRITE, 0, "{name} {dir}: write fault");
                    assert_eq!(cpu.gpr[reg::RDI], addr, "{name} {dir}: RDI");
                    assert_eq!(cpu.gpr[reg::RCX], count, "{name} {dir}: RCX");
                }
            }
        }
    }

    // Narrow (67h addr32) REP STOSB/W/D/Q.
    let narrow_stos: [(&str, &[u8]); 4] = [
        ("addr32 rep stosb", &[0x67, 0xf3, 0xaa]),
        ("addr32 rep stosw", &[0x67, 0x66, 0xf3, 0xab]),
        ("addr32 rep stosd", &[0x67, 0xf3, 0xab]),
        ("addr32 rep stosq", &[0x67, 0xf3, 0x48, 0xab]),
    ];
    for (name, op) in narrow_stos {
        let addr = mem::KUSD + 0x100;
        let count = 8u64;
        let (e, cpu, first, _) = run_one(op, |c| {
            c.gpr[reg::RDI] = addr;
            c.gpr[reg::RCX] = count;
            c.gpr[reg::RAX] = 0x1122_3344_5566_7788;
        });
        assert!(
            read_bytes(guard.target, 0x1000) == sentinel,
            "{name}: write landed in redirect target (exit={e:?})"
        );
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{name}: must fault");
        assert_eq!(cpu.rip, first, "{name}: RIP");
        assert_eq!(cpu.fault_addr, addr, "{name}: fault_addr");
        assert_ne!(cpu.fault_info & flt::WRITE, 0, "{name}: write fault");
        assert_eq!(cpu.gpr[reg::RDI], addr, "{name}: RDI");
        assert_eq!(cpu.gpr[reg::RCX], count, "{name}: RCX");
    }

    // Non-REP STOSB/W/D/Q.
    let single_stos: [(&str, &[u8]); 4] = [
        ("stosb", &[0xaa]),
        ("stosw", &[0x66, 0xab]),
        ("stosd", &[0xab]),
        ("stosq", &[0x48, 0xab]),
    ];
    for (name, op) in single_stos {
        let addr = mem::KUSD + 0x80;
        let (e, cpu, first, _) = run_one(op, |c| {
            c.gpr[reg::RDI] = addr;
            c.gpr[reg::RAX] = 0x1122_3344_5566_7788;
        });
        assert!(
            read_bytes(guard.target, 0x1000) == sentinel,
            "{name}: write landed in redirect target (exit={e:?})"
        );
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{name}: must fault");
        assert_eq!(cpu.rip, first, "{name}: RIP");
        assert_eq!(cpu.fault_addr, addr, "{name}: fault_addr");
        assert_ne!(cpu.fault_info & flt::WRITE, 0, "{name}: write fault");
        assert_eq!(cpu.gpr[reg::RDI], addr, "{name}: RDI");
    }

    // REP STOS with RCX == 0 targeting KUSD must not fault and must not modify anything.
    let (e, cpu, _, end) = run_one(&[0xf3, 0xab], |c| {
        c.gpr[reg::RDI] = mem::KUSD;
        c.gpr[reg::RCX] = 0;
        c.gpr[reg::RAX] = 0x5555_5555;
    });
    assert_eq!(e, Exit::Boundary(end), "rep stosd RCX=0");
    assert_eq!(cpu.gpr[reg::RDI], mem::KUSD);
    assert_eq!(cpu.gpr[reg::RCX], 0);
    assert_eq!(read_bytes(guard.target, 0x1000), sentinel);
}

#[test]
fn rep_movs_to_kusd_faults_and_leaves_target_untouched() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let (guard, sentinel) = RedirectGuard::new();

    let src = map(1);
    put(src, &vec![0xccu8; 0x1000]);
    let rep_movs: [(&str, &[u8]); 4] = [
        ("rep movsb", &[0xf3, 0xa4]),
        ("rep movsw", &[0x66, 0xf3, 0xa5]),
        ("rep movsd", &[0xf3, 0xa5]),
        ("rep movsq", &[0xf3, 0x48, 0xa5]),
    ];
    for (name, op) in rep_movs {
        for (dir, df) in [("fwd", 0u64), ("bwd", fl::DF)] {
            let addr = mem::KUSD + 0x240;
            let s0 = src + 0x240;
            let count = 32u64;
            let (e, cpu, first, _) = run_one(op, |c| {
                c.flags.rflags |= df;
                c.gpr[reg::RSI] = s0;
                c.gpr[reg::RDI] = addr;
                c.gpr[reg::RCX] = count;
            });
            assert!(
                read_bytes(guard.target, 0x1000) == sentinel,
                "{name} {dir}: write landed in redirect target (exit={e:?})"
            );
            assert_eq!(e, Exit::Fault(Fault::PageFault), "{name} {dir}: must fault");
            assert_eq!(cpu.rip, first, "{name} {dir}: RIP");
            assert_eq!(cpu.fault_addr, addr, "{name} {dir}: fault_addr");
            assert_ne!(cpu.fault_info & flt::WRITE, 0, "{name} {dir}: write fault");
            assert_eq!(cpu.gpr[reg::RDI], addr, "{name} {dir}: RDI");
            assert_eq!(cpu.gpr[reg::RSI], s0, "{name} {dir}: RSI");
            assert_eq!(cpu.gpr[reg::RCX], count, "{name} {dir}: RCX");
        }
    }
    unmap(src, 1);
}

#[test]
fn atomic_and_masked_writes_to_kusd_fault() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let (guard, sentinel) = RedirectGuard::new();

    let other_writes: [(&str, &[u8], u64); 6] = [
        ("add [rdi], eax", &[0x01, 0x07], mem::KUSD + 0x3c),
        ("xchg [rdi], eax", &[0x87, 0x07], mem::KUSD + 0x40),
        ("lock add [rdi], eax", &[0xf0, 0x01, 0x07], mem::KUSD + 0x44),
        (
            "lock cmpxchg [rdi], ecx (aligned)",
            &[0xf0, 0x0f, 0xb1, 0x0f],
            mem::KUSD + 0x48,
        ),
        (
            "lock cmpxchg [rdi], ecx (misaligned)",
            &[0xf0, 0x0f, 0xb1, 0x0f],
            mem::KUSD + 0x49,
        ),
        (
            "maskmovdqu xmm0, xmm1",
            &[0x66, 0x0f, 0xf7, 0xc1],
            mem::KUSD + 0x60,
        ),
    ];
    for (name, op, addr) in other_writes {
        let (e, cpu, first, _) = run_one(op, |c| {
            c.gpr[reg::RDI] = addr;
            c.gpr[reg::RAX] = 0x1234_5678;
            c.gpr[reg::RCX] = 0x9abc_def0;
            c.xmm[0] = [0xaaaa_aaaa_aaaa_aaaa, 0xbbbb_bbbb_bbbb_bbbb];
            c.xmm[1] = [u64::MAX, u64::MAX];
        });
        assert!(
            read_bytes(guard.target, 0x1000) == sentinel,
            "{name}: write landed in redirect target (exit={e:?})"
        );
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{name}: must fault");
        assert_eq!(cpu.rip, first, "{name}: RIP");
        assert_eq!(cpu.fault_addr, addr, "{name}: fault_addr");
        assert_ne!(cpu.fault_info & flt::WRITE, 0, "{name}: write fault");
    }
}

#[test]
fn kusd_reads_still_redirect() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let (_guard, sentinel) = RedirectGuard::new();

    let off = 0x320usize;
    let want64 = u64::from_le_bytes(sentinel[off..off + 8].try_into().unwrap());
    let (e, cpu, _, end) = run_one(&[0x48, 0x8b, 0x06], |c| {
        c.gpr[reg::RSI] = mem::KUSD + off as u64;
    });
    assert_eq!(e, Exit::Boundary(end), "mov rax, [rsi] from KUSD");
    assert_eq!(cpu.gpr[reg::RAX], want64, "mov rax, [rsi] value");

    let dst = map(1);
    put(dst, &[0u8; 64]);
    let (e, cpu, _, end) = run_one(&[0xf3, 0xa5], |c| {
        c.gpr[reg::RSI] = mem::KUSD + off as u64;
        c.gpr[reg::RDI] = dst;
        c.gpr[reg::RCX] = 16; // 64 bytes
    });
    assert_eq!(e, Exit::Boundary(end), "rep movsd from KUSD");
    assert_eq!(cpu.gpr[reg::RCX], 0);
    assert_eq!(
        read_bytes(dst, 64),
        sentinel[off..off + 64],
        "rep movsd copied KUSD redirect bytes"
    );
    unmap(dst, 1);

    let want32 = u32::from_le_bytes(sentinel[off + 4..off + 8].try_into().unwrap()) as u64;
    let (e, cpu, _, end) = run_one(&[0xf3, 0xad], |c| {
        c.gpr[reg::RSI] = mem::KUSD + off as u64;
        c.gpr[reg::RCX] = 2;
    });
    assert_eq!(e, Exit::Boundary(end), "rep lodsd from KUSD");
    assert_eq!(cpu.gpr[reg::RCX], 0);
    assert_eq!(cpu.gpr[reg::RAX], want32, "rep lodsd value");
}

#[test]
fn kusd_writes_without_redirect_fault_with_exact_state() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    mem::set_kusd_redirect(0);

    for (name, op, count) in [
        ("no-redirect mov [rdi], rax", &[0x48, 0x89, 0x07][..], 0u64),
        ("no-redirect rep stosb", &[0xf3, 0xaa], 32),
        ("no-redirect rep stosw", &[0x66, 0xf3, 0xab], 32),
        ("no-redirect rep stosd", &[0xf3, 0xab], 32),
        ("no-redirect rep stosq", &[0xf3, 0x48, 0xab], 32),
        ("no-redirect lock add [rdi], eax", &[0xf0, 0x01, 0x07], 0),
    ] {
        let addr = mem::KUSD + 0x140;
        let (e, cpu, first, _) = run_one(op, |c| {
            c.gpr[reg::RDI] = addr;
            c.gpr[reg::RCX] = count;
            c.gpr[reg::RAX] = 0x0102_0304_0506_0708;
        });
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{name}: must fault");
        assert_eq!(cpu.rip, first, "{name}: RIP");
        assert_eq!(cpu.fault_addr, addr, "{name}: fault_addr");
        assert_ne!(cpu.fault_info & flt::WRITE, 0, "{name}: write fault");
        assert_eq!(cpu.gpr[reg::RDI], addr, "{name}: RDI");
        assert_eq!(cpu.gpr[reg::RCX], count, "{name}: RCX");
    }
}

/// Try to map a fresh anonymous RW page at `mem::KUSD` without clobbering any existing mapping.
/// Returns `Some(len)` where the window below 4 GiB can be mapped (on macOS in the signed runner),
/// or `None` when the address is unavailable.
fn try_map_rw_kusd() -> Option<usize> {
    let len = ps() as usize;
    testkit::map_fixed(mem::KUSD, len).map(|_| len)
}

#[test]
fn no_redirect_rw_kusd_page_preserves_bytes_on_atomics() {
    if testkit::skip_i386() {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    mem::set_kusd_redirect(0);

    let Some(len) = try_map_rw_kusd() else {
        eprintln!(
            "SKIP no_redirect_rw_kusd_page_preserves_bytes_on_atomics: cannot map {:#x} read-write on this host",
            mem::KUSD
        );
        return;
    };

    // The page stays reserved without access: unmapped, it could become a later test's own buffer.
    struct NoAccessGuard(usize);
    impl Drop for NoAccessGuard {
        fn drop(&mut self) {
            // SAFETY: the mapping created by `try_map_rw_kusd`, not used after this test.
            let r =
                unsafe { libc::mprotect(mem::KUSD as *mut libc::c_void, self.0, libc::PROT_NONE) };
            assert_eq!(r, 0, "mprotect {:#x}", mem::KUSD);
        }
    }
    let _no_access = NoAccessGuard(len);

    // 1. mem::probe_write must not zero the byte.
    let a_probe = mem::KUSD + 0x40;
    put(a_probe, &0x1122_3344u32.to_le_bytes());
    // SAFETY: `a_probe` lies inside our RW mapping at `mem::KUSD`.
    unsafe { mem::probe_write(a_probe) };
    assert_eq!(
        read_bytes(a_probe, 4),
        0x1122_3344u32.to_le_bytes(),
        "probe_write must not zero bytes when no redirect is set"
    );

    // 2. mem::cas must compare against the real bytes (not a zeroed low byte).
    let a_cas = mem::KUSD + 0x48;
    put(a_cas, &0x5566_7788u32.to_le_bytes());
    // SAFETY: `a_cas` is 4-byte aligned inside our RW mapping.
    let old = unsafe { mem::cas(a_cas, 4, 0x5566_7788, 0x99aa_bbcc) };
    assert_eq!(old, 0x5566_7788, "cas old value");
    assert_eq!(
        read_bytes(a_cas, 4),
        0x99aa_bbccu32.to_le_bytes(),
        "cas stored value"
    );

    // 3. mem::cas128 must compare against the real 16 bytes.
    let a_cas128 = mem::KUSD + 0x50;
    let init128 = [0x0102_0304_0506_0708u64, 0x1112_1314_1516_1718u64];
    let next128 = [0x2122_2324_2526_2728u64, 0x3132_3334_3536_3738u64];
    put(a_cas128, &init128[0].to_le_bytes());
    put(a_cas128 + 8, &init128[1].to_le_bytes());
    // SAFETY: `a_cas128` is 16-byte aligned inside our RW mapping.
    let old128 = unsafe { mem::cas128(a_cas128, init128, next128) };
    assert_eq!(old128, init128, "cas128 old value");
    assert_eq!(read_bytes(a_cas128, 8), next128[0].to_le_bytes());
    assert_eq!(read_bytes(a_cas128 + 8, 8), next128[1].to_le_bytes());

    // 4. mem::rmw must see the exact bytes before adding.
    let a_rmw = mem::KUSD + 0x60;
    put(a_rmw, &0x1020_3040u32.to_le_bytes());
    // SAFETY: `a_rmw` is 4-byte aligned inside our RW mapping.
    let (old, new) = unsafe { mem::rmw(a_rmw, 4, |v| v.wrapping_add(0x0102_0304)) };
    assert_eq!(old, 0x1020_3040, "rmw old value");
    assert_eq!(new, 0x1122_3344, "rmw new value");
    assert_eq!(read_bytes(a_rmw, 4), 0x1122_3344u32.to_le_bytes());

    // 5. Interpreter `lock add dword ptr [rdi], eax` must compute the exact sum (no zeroed byte).
    let a_lock = mem::KUSD + 0x70;
    put(a_lock, &0x0102_0304u32.to_le_bytes());
    let (e, _, _, end) = run_one(&[0xf0, 0x01, 0x07], |c| {
        c.gpr[reg::RDI] = a_lock;
        c.gpr[reg::RAX] = 0x1010_1010;
    });
    assert_eq!(e, Exit::Boundary(end), "lock add should succeed on RW page");
    assert_eq!(
        read_bytes(a_lock, 4),
        0x1112_1314u32.to_le_bytes(),
        "lock add exact arithmetic"
    );
}
