//! User-mode reads of the system registers: SGDT, SIDT, SMSW, SLDT and STR store
//! what they read on Windows 10/11 x64, where CR4.UMIP is clear (interp::GDTR and its siblings),
//! in 64-bit and 32-bit code, the interpreter and the JIT, each form against fixed bytes. Memory
//! forms store exactly their width and the bytes around them stay; register forms write their
//! operand size (32 bits zero-extended, 16 bits into the low word only). Real programs run
//! SGDT: an installer died there with an illegal instruction.
//! Its own test binary: the guest-fault handlers are process-wide.

use vmmate_x86::jit::{Config, JitThread, SharedJit, fault, smc};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{CpuState, Exit, Fault, Mode};

const MODES: [Mode; 2] = [Mode::Interp, Mode::Jit];

/// SGDT's 10 bytes in 64-bit code: limit 0x57, base 0xfffff8036a45afb0.
const GDT64: [u8; 10] = [0x57, 0x00, 0xb0, 0xaf, 0x45, 0x6a, 0x03, 0xf8, 0xff, 0xff];
/// SIDT's: limit 0xfff, base 0xfffff8036a458000.
const IDT64: [u8; 10] = [0xff, 0x0f, 0x00, 0x80, 0x45, 0x6a, 0x03, 0xf8, 0xff, 0xff];
const FILL: u8 = 0xaa;
const RAX: u64 = 0x1122_3344_5566_7788;

/// The start state: RBX = the data region, RAX, RCX and R8 = RAX, CF set.
fn snap(data: u64) -> Snap {
    let mut s = Snap::default();
    s.gpr[0] = RAX;
    s.gpr[1] = RAX;
    s.gpr[8] = RAX;
    s.gpr[3] = data;
    s.gpr[4] = data + 0x8000;
    s.rflags = 0x203;
    s.mxcsr = 0x1f80;
    s
}

/// Run STC then code, in 64-bit or 32-bit code; returns (RAX, RCX, R8, the data region).
fn exec(mode: Mode, bits32: bool, code: &[u8]) -> (u64, u64, u64, Vec<u8>) {
    let mut c = vec![0xf9];
    c.extend_from_slice(code);
    let data = vec![FILL; 0x200];
    let w = if bits32 {
        testkit::window32().data
    } else {
        testkit::window().data
    };
    let case = Case {
        name: "umip",
        code: &c,
        data: &data,
        snap: snap(w),
        flag_mask: 0,
    };
    let (s, out) = if bits32 {
        testkit::run_emulated32(&case, mode, Config::default())
    } else {
        testkit::run_emulated(&case, mode, Config::default())
    }
    .unwrap_or_else(|f| panic!("{code:02x?} {mode:?} bits32 {bits32}: {f:?}"));
    assert!(s.rflags & fl::CF != 0, "{code:02x?} {mode:?}: flags kept");
    (s.gpr[0], s.gpr[1], s.gpr[8], out)
}

/// The data region after bytes were stored at offset at.
fn stored(at: usize, bytes: &[u8]) -> Vec<u8> {
    let mut d = vec![FILL; 0x200];
    d[at..at + bytes.len()].copy_from_slice(bytes);
    d
}

#[test]
fn sgdt_sidt_store_windows_x64_registers_in_64_bit_code() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for mode in MODES {
        // (code, offset, bytes): sgdt [rbx]; sidt [rbx+0x20]; mov ecx, 0x10; o16 sgdt
        // [rbx+rcx*4+0x100] (the operand size does not matter in 64-bit mode); rex.w sidt [rbx+0x60]
        let cases: [(&[u8], usize, [u8; 10]); 4] = [
            (&[0x0f, 0x01, 0x03], 0, GDT64),
            (&[0x0f, 0x01, 0x4b, 0x20], 0x20, IDT64),
            (
                &[
                    0xb9, 0x10, 0, 0, 0, 0x66, 0x0f, 0x01, 0x84, 0x8b, 0x00, 0x01, 0x00, 0x00,
                ],
                0x140,
                GDT64,
            ),
            (&[0x48, 0x0f, 0x01, 0x4b, 0x60], 0x60, IDT64),
        ];
        for (code, at, bytes) in cases {
            let (rax, _, _, d) = exec(mode, false, code);
            assert_eq!(rax, RAX, "{code:02x?} {mode:?}");
            assert_eq!(d, stored(at, &bytes), "{code:02x?} {mode:?}");
        }
        // RIP-relative: sgdt [rip+disp32] at the data region's 0x80 (after the STC)
        let w = testkit::window();
        let next = w.code + 1 + 7;
        let disp = (w.data + 0x80).wrapping_sub(next) as u32;
        let mut code = vec![0x0f, 0x01, 0x05];
        code.extend_from_slice(&disp.to_le_bytes());
        assert_eq!(
            exec(mode, false, &code).3,
            stored(0x80, &GDT64),
            "rip {mode:?}"
        );
    }
}

#[test]
fn smsw_sldt_str_in_64_bit_code() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for mode in MODES {
        // memory forms: 16 bits whatever the operand size
        for (code, at, word) in [
            (&[0x0f, 0x01, 0x63, 0x30][..], 0x30, 0x0033u16), // smsw [rbx+0x30]
            (&[0x48, 0x0f, 0x01, 0x63, 0x30], 0x30, 0x0033),  // rex.w smsw [rbx+0x30]
            (&[0x0f, 0x00, 0x43, 0x40], 0x40, 0),             // sldt [rbx+0x40]
            (&[0x0f, 0x00, 0x4b, 0x50], 0x50, 0x40),          // str [rbx+0x50]
            (&[0x66, 0x0f, 0x00, 0x4b, 0x50], 0x50, 0x40),    // o16 str [rbx+0x50]
        ] {
            assert_eq!(
                exec(mode, false, code).3,
                stored(at, &word.to_le_bytes()),
                "{code:02x?} {mode:?}"
            );
        }
        // register forms: (code, RAX, RCX, R8)
        let low = |v: u64| RAX & !0xffff | v;
        for (code, rax, rcx, r8) in [
            (&[0x0f, 0x01, 0xe0][..], 0x8005_0033, RAX, RAX), // smsw eax
            (&[0x66, 0x0f, 0x01, 0xe0], low(0x33), RAX, RAX), // smsw ax
            (&[0x48, 0x0f, 0x01, 0xe0], 0x8005_0033, RAX, RAX), // smsw rax
            (&[0x41, 0x0f, 0x01, 0xe0], RAX, RAX, 0x8005_0033), // smsw r8d
            (&[0x0f, 0x00, 0xc0], 0, RAX, RAX),               // sldt eax
            (&[0x66, 0x0f, 0x00, 0xc0], low(0), RAX, RAX),    // sldt ax
            (&[0x0f, 0x00, 0xc9], RAX, 0x40, RAX),            // str ecx
            (&[0x66, 0x0f, 0x00, 0xc9], RAX, low(0x40), RAX), // str cx
            (&[0x48, 0x0f, 0x00, 0xc9], RAX, 0x40, RAX),      // str rcx
            (&[0x49, 0x0f, 0x00, 0xc8], RAX, RAX, 0x40),      // str r8
        ] {
            let (a, c, r, d) = exec(mode, false, code);
            assert_eq!((a, c, r), (rax, rcx, r8), "{code:02x?} {mode:?}");
            assert_eq!(d, vec![FILL; 0x200], "{code:02x?} {mode:?}: no store");
        }
    }
}

#[test]
fn sgdt_sidt_smsw_sldt_str_in_32_bit_code() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let data = testkit::window32().data;
    // the low 32 bits of the base: what WoW64 code reads (6 bytes)
    let (g, i) = (&GDT64[..6], &IDT64[..6]);
    for mode in MODES {
        let mut abs = vec![0x0f, 0x01, 0x0d];
        abs.extend_from_slice(&(data as u32 + 0x90).to_le_bytes());
        for (code, at, bytes) in [
            (&[0x0f, 0x01, 0x03][..], 0, g),                   // sgdt [ebx]
            (&[0x66, 0x0f, 0x01, 0x4b, 0x20], 0x20, i), // o16 sidt [ebx+0x20]: still a 32-bit base
            (&abs, 0x90, i),                            // sidt [abs32]
            (&[0x0f, 0x01, 0x63, 0x30], 0x30, &[0x33, 0][..]), // smsw [ebx+0x30]
            (&[0x0f, 0x00, 0x43, 0x40], 0x40, &[0, 0]), // sldt [ebx+0x40]
            (&[0x0f, 0x00, 0x4b, 0x50], 0x50, &[0x40, 0]), // str [ebx+0x50]
        ] {
            let (rax, _, _, d) = exec(mode, true, code);
            assert_eq!(rax, RAX & 0xffff_ffff, "{code:02x?} {mode:?}");
            assert_eq!(d, stored(at, bytes), "{code:02x?} {mode:?}");
        }
        let e = RAX & 0xffff_ffff;
        let low = |v: u64| e & 0xffff_0000 | v;
        for (code, rax, rcx) in [
            (&[0x0f, 0x01, 0xe0][..], 0x8005_0033, e), // smsw eax
            (&[0x66, 0x0f, 0x01, 0xe0], low(0x33), e), // smsw ax
            (&[0x0f, 0x00, 0xc0], 0, e),               // sldt eax
            (&[0x0f, 0x00, 0xc9], e, 0x40),            // str ecx
            (&[0x66, 0x0f, 0x00, 0xc9], e, low(0x40)), // str cx
        ] {
            let (a, c, _, d) = exec(mode, true, code);
            assert_eq!((a, c), (rax, rcx), "{code:02x?} {mode:?}");
            assert_eq!(d, vec![FILL; 0x200], "{code:02x?} {mode:?}: no store");
        }
    }
}

/// A destination that is not writable: an access violation at the instruction and at the first
/// byte of the store, as for any other store (generated code catches guest faults; the bare
/// interpreter does not, tests/jit.rs).
#[test]
fn a_read_only_destination_faults_at_its_address() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // SAFETY: a fresh anonymous read-only mapping of our own.
    let ro = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_READ,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(ro, libc::MAP_FAILED);
    let ro = ro as u64;
    let w = testkit::window();
    for code in [
        &[0x0f, 0x01, 0x43, 0x10][..], // sgdt [rbx+0x10]
        &[0x0f, 0x01, 0x4b, 0x10],     // sidt [rbx+0x10]
        &[0x0f, 0x01, 0x63, 0x10],     // smsw [rbx+0x10]
        &[0x0f, 0x00, 0x43, 0x10],     // sldt [rbx+0x10]
        &[0x0f, 0x00, 0x4b, 0x10],     // str [rbx+0x10]
    ] {
        let mut c = vec![0x90];
        c.extend_from_slice(code);
        let mut s = snap(w.data);
        s.gpr[3] = ro;
        let case = Case {
            name: "umip-fault",
            code: &c,
            data: &[0; 16],
            snap: s,
            flag_mask: 0,
        };
        let r = testkit::run_emulated(&case, Mode::Jit, Config::default());
        assert_eq!(r.err(), Some(Fault::PageFault), "{code:02x?}");
        let st = testkit::last_state();
        assert_eq!(st.fault_addr, ro + 0x10, "{code:02x?}: fault address");
        assert_eq!(st.rip, w.code + 1, "{code:02x?}: RIP at the instruction");
    }
    // SAFETY: our mapping.
    unsafe { libc::munmap(ro as *mut libc::c_void, 0x4000) };
}

/// A destination that runs from a writable page into an inaccessible one:
/// the page fault at the instruction and at the second page's first byte, no byte written on
/// the first page, registers as before; once the page is writable the same instruction runs
/// again and stores the whole image. Interpreter and JIT (SGDT and SIDT run in the interpreter
/// either way; the JIT reaches them through its helper).
#[test]
fn a_destination_crossing_into_an_inaccessible_page_writes_nothing() {
    fault::install_guest_faults();
    let ps = smc::page_size();
    for interp_only in [true, false] {
        for (name, op, img) in [("sgdt", 0x07u8, GDT64), ("sidt", 0x0f, IDT64)] {
            for before in [1u64, 4, 9] {
                let code = [0x0f, 0x01, op, 0x90]; // sgdt/sidt [rdi]; nop
                // SAFETY: a fresh anonymous mapping of our own; then the second page's protection.
                let m = unsafe {
                    let m = libc::mmap(
                        std::ptr::null_mut(),
                        (2 * ps) as usize,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANON,
                        -1,
                        0,
                    );
                    assert_ne!(m, libc::MAP_FAILED);
                    let rc =
                        libc::mprotect((m as u64 + ps) as *mut _, ps as usize, libc::PROT_NONE);
                    assert_eq!(rc, 0);
                    std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len());
                    m as u64
                };
                let j = SharedJit::new(Config {
                    interp_only,
                    ..Config::default()
                });
                j.lock().add_exit(m + code.len() as u64);
                let mut th = JitThread::new(j.clone());
                let mut cpu = CpuState::new();
                cpu.rip = m;
                let dst = m + ps - before;
                cpu.gpr[reg::RDI] = dst;
                let gpr = cpu.gpr;
                let what =
                    format!("{name} interp_only {interp_only}, {before} bytes before the page");
                // SAFETY: the code lies in our mapping; page 1 faults as intended.
                let e = unsafe { th.run(&mut cpu) };
                assert_eq!(e, Exit::Fault(Fault::PageFault), "{what}");
                assert_eq!(cpu.rip, m, "{what}: the fault is the store's");
                assert_eq!(cpu.fault_addr, m + ps, "{what}: fault address");
                assert_eq!(cpu.gpr, gpr, "{what}: registers");
                // SAFETY: page 0 of our mapping
                let page0 = unsafe {
                    std::slice::from_raw_parts(
                        (m + code.len() as u64) as *const u8,
                        ps as usize - code.len(),
                    )
                };
                assert!(
                    page0.iter().all(|&b| b == 0),
                    "{what}: a byte written before the fault"
                );
                // SAFETY: our mapping's second page
                let rc = unsafe {
                    libc::mprotect(
                        (m + ps) as *mut _,
                        ps as usize,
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
                // SAFETY: our mapping
                let got = unsafe { std::slice::from_raw_parts(dst as *const u8, 12) };
                assert_eq!(got[..10], img, "{what}: the image after the restart");
                assert_eq!(got[10..], [0, 0], "{what}: bytes after the image");
                fault::forget_cpu(&mut cpu);
                drop((th, j));
                // SAFETY: our own mapping.
                unsafe { libc::munmap(m as *mut _, (2 * ps) as usize) };
            }
        }
    }
}
