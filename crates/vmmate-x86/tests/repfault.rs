//! Exact x86 fault-time state for REP string instructions in the interpreter (`interp_only`
//! helper path): when a REP string instruction crosses into a not-present or
//! non-writable page mid-way, the guest fault must report RIP at the instruction, RDI/RSI at
//! the faulting element, RCX = elements left, and all earlier elements already stored, and
//! resuming after the page becomes accessible must finish with the architectural result.
//!
//! Its own test binary: the guest-fault handler is process-wide.

use std::sync::Mutex;
use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::state::{fault as flt, fl, reg};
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

fn protect(at: u64, pages: u64, prot: libc::c_int) {
    // SAFETY: protects pages inside a mapping created by `map`.
    let r = unsafe { libc::mprotect(at as *mut _, (pages * ps()) as usize, prot) };
    assert_eq!(r, 0);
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

fn stos_pattern(rax: u64, size: u64, count: u64) -> Vec<u8> {
    (0..count * size)
        .map(|i| (rax >> (8 * (i % size))) as u8)
        .collect()
}

struct StosCase<'a> {
    name: &'a str,
    op: &'a [u8],
    size: u64,
    rax: u64,
    pages_before: u64,
    room: u64,
    extra: u64,
    bad_prot: libc::c_int,
}

/// Forward REP STOS* starting `room` bytes before an inaccessible (or read-only) page, with
/// `count` elements (more than fit before the boundary). Verifies exact fault-time RDI, RCX,
/// fault_addr, fault_info, and bytes written before the boundary, then restores permissions
/// and verifies clean completion.
fn check_forward_stos_fault(c: &StosCase<'_>) {
    let StosCase {
        name,
        op,
        size,
        rax,
        pages_before,
        room,
        extra,
        bad_prot,
    } = *c;
    let total_pages = pages_before + 1;
    let code = map(1);
    let first = code + 0x100;
    put(first, op);
    put(first + op.len() as u64, &[0x90]);
    let end = first + op.len() as u64;

    let dst = map(total_pages);
    put(dst, &vec![0xeeu8; (total_pages * ps()) as usize]);
    let bad_page = dst + pages_before * ps();
    let d0 = bad_page - room;
    let done = room / size;
    let count = done + extra;
    protect(bad_page, 1, bad_prot);

    let j = SharedJit::new(interp_cfg());
    j.lock().add_exit(end);
    let mut th = JitThread::new(j.clone());
    let mut cpu = CpuState::new();
    cpu.rip = first;
    cpu.gpr[reg::RDI] = d0;
    cpu.gpr[reg::RCX] = count;
    cpu.gpr[reg::RAX] = rax;

    // SAFETY: code and data live in our mappings; `bad_page` faults as intended.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(
        e,
        Exit::Fault(Fault::PageFault),
        "{name}: expected PageFault"
    );
    assert_eq!(cpu.rip, first, "{name}: RIP must stay at the REP STOS");
    let fault_elem = d0 + done * size;
    assert_eq!(
        cpu.gpr[reg::RDI],
        fault_elem,
        "{name}: RDI at fault {:#x} != faulting element {fault_elem:#x} (start {d0:#x}, bad_page {bad_page:#x})",
        cpu.gpr[reg::RDI]
    );
    assert_eq!(
        cpu.gpr[reg::RCX],
        count - done,
        "{name}: RCX at fault {} != elements left {} (start {count})",
        cpu.gpr[reg::RCX],
        count - done
    );
    assert_ne!(
        cpu.fault_info & flt::WRITE,
        0,
        "{name}: fault must be a write"
    );
    assert!(
        cpu.fault_addr >= bad_page && cpu.fault_addr < bad_page + ps(),
        "{name}: fault_addr {:#x} outside bad_page {bad_page:#x}",
        cpu.fault_addr
    );
    if room.is_multiple_of(size) {
        assert_eq!(
            cpu.fault_addr, bad_page,
            "{name}: fault_addr should be the first byte of the bad page"
        );
    }
    assert_eq!(
        read_bytes(d0, done * size),
        stos_pattern(rax, size, done),
        "{name}: bytes before boundary must already be written"
    );
    if d0 >= dst + 16 {
        assert_eq!(
            read_bytes(d0 - 16, 16),
            vec![0xee; 16],
            "{name}: bytes before start must be untouched"
        );
    }

    // Make the bad page writable and resume: the instruction must finish cleanly.
    protect(bad_page, 1, libc::PROT_READ | libc::PROT_WRITE);
    // SAFETY: all pages are now RW.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(end), "{name}: resume failed");
    assert_eq!(cpu.gpr[reg::RCX], 0, "{name}: RCX after resume");
    assert_eq!(
        cpu.gpr[reg::RDI],
        d0 + count * size,
        "{name}: RDI after resume"
    );
    assert_eq!(
        read_bytes(d0, count * size),
        stos_pattern(rax, size, count),
        "{name}: full memory after resume"
    );
    assert_eq!(
        read_bytes(d0 + count * size, 16),
        vec![0xee; 16],
        "{name}: bytes past end must be untouched"
    );

    drop((th, j));
    unmap(code, 1);
    unmap(dst, total_pages);
}

#[test]
fn rep_stos_faults_with_exact_state_on_page_boundary() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();

    let ops: [(&str, &[u8], u64); 4] = [
        ("rep stosb", &[0xf3, 0xaa], 1),
        ("rep stosw", &[0x66, 0xf3, 0xab], 2),
        ("rep stosd", &[0xf3, 0xab], 4),
        ("rep stosq", &[0xf3, 0x48, 0xab], 8),
    ];

    for (name, op, size) in ops {
        for rax in [0u64, 0x5a5a_5a5a_5a5a_5a5a, 0x0102_0304_0506_0708] {
            // 5 elements before a PROT_NONE page boundary, 20 more into the bad page
            check_forward_stos_fault(&StosCase {
                name: &format!("{name} prot_none rax={rax:#x}"),
                op,
                size,
                rax,
                pages_before: 1,
                room: 5 * size,
                extra: 20,
                bad_prot: libc::PROT_NONE,
            });
            // Read-only second page (non-writable)
            check_forward_stos_fault(&StosCase {
                name: &format!("{name} prot_read rax={rax:#x}"),
                op,
                size,
                rax,
                pages_before: 1,
                room: 7 * size,
                extra: 32,
                bad_prot: libc::PROT_READ,
            });
            // Multi-page run before faulting on page 2
            check_forward_stos_fault(&StosCase {
                name: &format!("{name} multi_page rax={rax:#x}"),
                op,
                size,
                rax,
                pages_before: 2,
                room: ps() + 11 * size,
                extra: 40,
                bad_prot: libc::PROT_NONE,
            });
            // Fault immediately at the first element (room = 0)
            check_forward_stos_fault(&StosCase {
                name: &format!("{name} immediate rax={rax:#x}"),
                op,
                size,
                rax,
                pages_before: 1,
                room: 0,
                extra: 16,
                bad_prot: libc::PROT_NONE,
            });
            // Element straddling the page boundary (size > 1)
            if size > 1 {
                for rem in [1u64, size - 1] {
                    check_forward_stos_fault(&StosCase {
                        name: &format!("{name} straddle+{rem} rax={rax:#x}"),
                        op,
                        size,
                        rax,
                        pages_before: 1,
                        room: 5 * size + rem,
                        extra: 16,
                        bad_prot: libc::PROT_NONE,
                    });
                }
            }
        }
    }
}

#[test]
fn rep_stos_zero_count_does_not_fault() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let code = map(1);
    let first = code + 0x100;
    // rep stosb; nop
    put(first, &[0xf3, 0xaa, 0x90]);
    let end = first + 2;
    let j = SharedJit::new(interp_cfg());
    j.lock().add_exit(end);
    let mut th = JitThread::new(j.clone());
    let mut cpu = CpuState::new();
    cpu.rip = first;
    cpu.gpr[reg::RDI] = 0; // null pointer: must not touch or UB when RCX == 0
    cpu.gpr[reg::RCX] = 0;
    cpu.gpr[reg::RAX] = 0x42;
    // SAFETY: code is mapped; RCX == 0 touches no data memory.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(end));
    assert_eq!(cpu.gpr[reg::RDI], 0);
    assert_eq!(cpu.gpr[reg::RCX], 0);
    drop((th, j));
    unmap(code, 1);
}

#[test]
fn rep_other_string_ops_fault_with_exact_state() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fault::install_guest_faults();
    let code = map(1);

    // 1. Backward REP STOSB (fallback loop): 6 bytes into page 1 going down into PROT_NONE page 0
    {
        let first = code + 0x100;
        put(first, &[0xf3, 0xaa, 0x90]);
        let end = first + 2;
        let mem = map(2);
        put(mem, &vec![0xee; (2 * ps()) as usize]);
        protect(mem, 1, libc::PROT_NONE);
        let j = SharedJit::new(interp_cfg());
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.rip = first;
        cpu.flags.rflags |= fl::DF;
        cpu.gpr[reg::RDI] = mem + ps() + 5; // 6 bytes in page 1: offsets 5,4,3,2,1,0
        cpu.gpr[reg::RCX] = 10;
        cpu.gpr[reg::RAX] = 0x77;
        // SAFETY: mapped code/data, page 0 faults as intended.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Fault(Fault::PageFault));
        assert_eq!(cpu.rip, first);
        assert_eq!(cpu.gpr[reg::RDI], mem + ps() - 1);
        assert_eq!(cpu.gpr[reg::RCX], 4);
        assert_eq!(read_bytes(mem + ps(), 6), vec![0x77; 6]);
        drop((th, j));
        unmap(mem, 2);
    }

    // 2. Forward REP LODSB (fallback loop): 5 bytes before PROT_NONE page
    {
        let first = code + 0x140;
        put(first, &[0xf3, 0xac, 0x90]);
        let end = first + 2;
        let mem = map(2);
        let s0 = mem + ps() - 5;
        put(s0, &[0x11, 0x22, 0x33, 0x44, 0x55]);
        protect(mem + ps(), 1, libc::PROT_NONE);
        let j = SharedJit::new(interp_cfg());
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.rip = first;
        cpu.gpr[reg::RSI] = s0;
        cpu.gpr[reg::RCX] = 12;
        cpu.gpr[reg::RAX] = 0xdead_beef_0000_0000;
        // SAFETY: mapped code/data, page 1 faults as intended.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Fault(Fault::PageFault));
        assert_eq!(cpu.rip, first);
        assert_eq!(cpu.gpr[reg::RSI], mem + ps());
        assert_eq!(cpu.gpr[reg::RCX], 7);
        assert_eq!(cpu.gpr[reg::RAX], 0xdead_beef_0000_0055);
        drop((th, j));
        unmap(mem, 2);
    }

    // 3. REPE CMPSB (fallback loop): 4 matching bytes before PROT_NONE page
    {
        let first = code + 0x180;
        put(first, &[0xf3, 0xa6, 0x90]);
        let end = first + 2;
        let src = map(2);
        let dst = map(2);
        put(src + ps() - 4, &[0xaa; 4]);
        put(dst + ps() - 4, &[0xaa; 4]);
        protect(dst + ps(), 1, libc::PROT_NONE);
        let j = SharedJit::new(interp_cfg());
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.rip = first;
        cpu.gpr[reg::RSI] = src + ps() - 4;
        cpu.gpr[reg::RDI] = dst + ps() - 4;
        cpu.gpr[reg::RCX] = 10;
        // Clear ZF before starting; matching bytes must set ZF by the time page 1 faults.
        cpu.set_rflags(cpu.rflags() & !fl::ZF);
        // SAFETY: mapped code/data, dst page 1 faults as intended.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Fault(Fault::PageFault));
        assert_eq!(cpu.rip, first);
        assert_eq!(cpu.gpr[reg::RSI], src + ps());
        assert_eq!(cpu.gpr[reg::RDI], dst + ps());
        assert_eq!(cpu.gpr[reg::RCX], 6);
        assert_ne!(
            cpu.rflags() & fl::ZF,
            0,
            "REPE CMPSB must preserve ZF from last match"
        );
        drop((th, j));
        unmap(src, 2);
        unmap(dst, 2);
    }

    // 4. REPNE SCASB (fallback loop): 4 non-matching bytes before PROT_NONE page
    {
        let first = code + 0x1c0;
        put(first, &[0xf2, 0xae, 0x90]);
        let end = first + 2;
        let dst = map(2);
        put(dst + ps() - 4, &[1, 2, 3, 4]);
        protect(dst + ps(), 1, libc::PROT_NONE);
        let j = SharedJit::new(interp_cfg());
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.rip = first;
        cpu.gpr[reg::RDI] = dst + ps() - 4;
        cpu.gpr[reg::RCX] = 10;
        cpu.gpr[reg::RAX] = 0x99;
        cpu.set_rflags(cpu.rflags() | fl::ZF);
        // SAFETY: mapped code/data, dst page 1 faults as intended.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Fault(Fault::PageFault));
        assert_eq!(cpu.rip, first);
        assert_eq!(cpu.gpr[reg::RDI], dst + ps());
        assert_eq!(cpu.gpr[reg::RCX], 6);
        assert_eq!(
            cpu.rflags() & fl::ZF,
            0,
            "REPNE SCASB must clear ZF from last mismatch"
        );
        drop((th, j));
        unmap(dst, 2);
    }

    // 5. Forward REP MOVSB: disjoint (fast path) and overlapping (fallback loop)
    for (label, overlap) in [("disjoint", false), ("overlapping", true)] {
        let first = code + 0x200;
        put(first, &[0xf3, 0xa4, 0x90]);
        let end = first + 2;
        let mem = map(2);
        let src_map = map(1);
        let room = 8u64;
        let count = 20u64;
        let d0 = mem + ps() - room;
        let s0 = if overlap {
            // dst = src + 2: forward overlap (pattern fill) running into page 1
            put(d0 - 2, &[0x12, 0x34]);
            d0 - 2
        } else {
            put(
                src_map,
                &(0..count as u8).map(|k| k + 0x20).collect::<Vec<_>>(),
            );
            src_map
        };
        protect(mem + ps(), 1, libc::PROT_NONE);
        let j = SharedJit::new(interp_cfg());
        j.lock().add_exit(end);
        let mut th = JitThread::new(j.clone());
        let mut cpu = CpuState::new();
        cpu.rip = first;
        cpu.gpr[reg::RSI] = s0;
        cpu.gpr[reg::RDI] = d0;
        cpu.gpr[reg::RCX] = count;
        // SAFETY: mapped code/data, page 1 faults as intended.
        let e = unsafe { th.run(&mut cpu) };
        assert_eq!(e, Exit::Fault(Fault::PageFault), "{label}");
        assert_eq!(cpu.rip, first, "{label}");
        assert_eq!(cpu.gpr[reg::RSI], s0 + room, "{label}: RSI");
        assert_eq!(cpu.gpr[reg::RDI], mem + ps(), "{label}: RDI");
        assert_eq!(cpu.gpr[reg::RCX], count - room, "{label}: RCX");
        let want = if overlap {
            vec![0x12, 0x34, 0x12, 0x34, 0x12, 0x34, 0x12, 0x34]
        } else {
            (0..room as u8).map(|k| k + 0x20).collect()
        };
        assert_eq!(read_bytes(d0, room), want, "{label}: written bytes");
        drop((th, j));
        unmap(mem, 2);
        unmap(src_map, 1);
    }

    unmap(code, 1);
}
