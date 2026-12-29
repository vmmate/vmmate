//! MASKMOVDQU (66 0F F7 /r, SSE2): desktop apps store with it on their main
//! thread (without it the instruction raised #UD). The bytes of xmm1 whose xmm2 byte has bit 7
//! set go to [rDI], unaligned allowed, in the interpreter and (through the helper) the JIT; the
//! memory form is #UD.

use vmmate_x86::decode::{Op, Operand, decode, decode32};
use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::testkit::{self, Case, Rng, Snap};
use vmmate_x86::{Fault, Mode};

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
    ]
}

#[test]
fn maskmovdqu_decodes() {
    // maskmovdqu %xmm5,%xmm0, REX forms (xmm8..15), 32-bit mode
    for (b, reg, rm, len, bits64) in [
        (&[0x66, 0x0f, 0xf7, 0xc5][..], 0, 5, 4, true),
        (&[0x66, 0x45, 0x0f, 0xf7, 0xc1], 8, 9, 5, true),
        (&[0x66, 0x0f, 0xf7, 0xcd], 1, 5, 4, false),
    ] {
        let i = if bits64 { decode(b, 0) } else { decode32(b, 0) }.unwrap();
        assert_eq!((i.op, i.len as usize), (Op::Maskmovdqu, len), "{b:02x?}");
        assert!(
            matches!(i.ops[0], Operand::Xmm(n) if n == reg)
                && matches!(i.ops[1], Operand::Xmm(n) if n == rm)
                && matches!(i.ops[2], Operand::Mem(m) if m.base == 7 && m.size == 16),
            "{b:02x?}: {:?}",
            i.ops
        );
    }
    // memory form: #UD
    assert!(decode(&[0x66, 0x0f, 0xf7, 0x07], 0).is_err());
}

#[test]
fn maskmovdqu_stores_the_selected_bytes() {
    let _g = testkit::lock();
    // the stored data is xmm0 / xmm9, the mask xmm5 / xmm2; rDI at data + 0x400 + k (unaligned)
    let code = testkit::assemble("maskmovdqu %xmm5,%xmm0; add $0x20,%rdi; maskmovdqu %xmm2,%xmm9")
        .expect("assemble")
        .text;
    let mut rng = Rng(29);
    for round in 0..32 {
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        let off = rng.below(16); // unaligned destinations
        snap.gpr[7] += off; // random_snap: rDI = data + 0x400
        // a mask with every byte pattern: all set, none set, mixed
        snap.xmm[5] = match round % 3 {
            0 => [u64::MAX, u64::MAX],
            1 => [0x7f7f_7f7f_7f7f_7f7f, 0],
            _ => [rng.u64(), rng.u64()],
        };
        snap.xmm[2] = [rng.u64(), rng.u64()];
        // expected memory: the bytes of data, then the masked stores at 0x400 + off and 0x420 + off
        let mut want = data.clone();
        for (val, mask, at) in [
            (snap.xmm[0], snap.xmm[5], 0x400 + off as usize),
            (snap.xmm[9], snap.xmm[2], 0x420 + off as usize),
        ] {
            for k in 0..16 {
                let (v, m) = (
                    (val[k / 8] >> (8 * (k % 8))) as u8,
                    (mask[k / 8] >> (8 * (k % 8))) as u8,
                );
                if m & 0x80 != 0 {
                    want[at + k] = v;
                }
            }
        }
        for (mname, mode, cfg) in modes() {
            let (s, d) = testkit::run_emulated(
                &Case {
                    name: "maskmovdqu",
                    code: &code,
                    data: &data,
                    snap,
                    flag_mask: 0,
                },
                mode,
                cfg,
            )
            .unwrap_or_else(|e| panic!("[{mname}] round {round}: {e:?}"));
            assert_eq!(d, want, "[{mname}] round {round}");
            assert_eq!(
                s.xmm, snap.xmm,
                "[{mname}] round {round}: registers are not written"
            );
            assert_eq!(s.gpr[7], snap.gpr[7] + 0x20, "[{mname}] round {round}");
        }
    }
}

#[test]
fn maskmovdqu_memory_form_is_ud() {
    let _g = testkit::lock();
    let code = [0x66, 0x0f, 0xf7, 0x07]; // maskmovdqu with mod = 00
    let mut rng = Rng(9);
    let data = vec![0u8; 4096];
    let snap = testkit::random_snap(&mut rng, data.len() as u64);
    for (mname, mode, cfg) in modes() {
        let r = testkit::run_emulated(
            &Case {
                name: "maskmovdqu-mem",
                code: &code,
                data: &data,
                snap,
                flag_mask: 0,
            },
            mode,
            cfg,
        );
        assert!(
            matches!(r, Err(Fault::InvalidOpcode)),
            "[{mname}]: {:?}",
            r.map(|_| ())
        );
    }
}

/// The native MASKMOVDQU (`Config::maskmov_inline`, x86-emulator.md 10.54) ends where the
/// interpreter does: every destination offset from 32 bytes before a 4 KB page boundary to
/// past it (the STR Q and the byte loop in the page, the helper across it) and some in a
/// page, under every mask shape (all, none, one byte, the two ends, alternate bytes, random),
/// in 64-bit and i386 code, under each TSO mode; the CMP's flags survive it into the SETB.
#[test]
fn maskmovdqu_inline_matches_the_interpreter() {
    let _g = testkit::lock();
    // cmp %eax,%ebx; maskmovdqu %xmm5,%xmm0; setb %cl (the same bytes in i386 code)
    let code = [0x39, 0xc3, 0x66, 0x0f, 0xf7, 0xc5, 0x0f, 0x92, 0xc1];
    let jits = [
        ("jit", Config::default()),
        (
            "jit-inline",
            Config {
                maskmov_inline: true,
                ..Config::default()
            },
        ),
        (
            "jit-inline-rcpc",
            Config {
                maskmov_inline: true,
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
    ];
    let mut rng = Rng(54);
    let offsets: Vec<u64> = (0xfe0..0x1010).chain([0x400, 0x407, 0x7f1]).collect();
    for &bits32 in testkit::guest_widths() {
        for &off in &offsets {
            for shape in 0..6 {
                let data: Vec<u8> = (0..0x2000).map(|_| rng.u64() as u8).collect();
                let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
                let k = rng.below(16);
                snap.xmm[5] = match shape {
                    0 => [u64::MAX, u64::MAX],
                    1 => [0x7f7f_7f7f_7f7f_7f7f, 0],
                    2 => [
                        0x80u64.wrapping_shl(8 * k as u32) * (k < 8) as u64,
                        0x80u64.wrapping_shl(8 * (k as u32 % 8)) * (k >= 8) as u64,
                    ],
                    3 => [0x80, 0x80 << 56],
                    4 => [0x0080_0080_0080_0080, 0x8000_8000_8000_8000],
                    _ => [rng.u64(), rng.u64()],
                };
                let run = |mode, cfg| {
                    let mut s = snap;
                    let case = |s: Snap| Case {
                        name: "maskmovdqu-inline",
                        code: &code,
                        data: &data,
                        snap: s,
                        flag_mask: u64::MAX,
                    };
                    if bits32 {
                        s.gpr[7] = testkit::window32().data + off;
                        return testkit::run_emulated32(&case(s), mode, cfg);
                    }
                    s.gpr[7] = testkit::window().data + off;
                    testkit::run_emulated(&case(s), mode, cfg)
                };
                let want = run(Mode::Interp, Config::default()).expect("interpreter");
                for (name, cfg) in jits {
                    let got = run(Mode::Jit, cfg).unwrap_or_else(|e| {
                        panic!("[{name}] bits32 {bits32} off {off:#x} shape {shape}: {e:?}")
                    });
                    assert!(
                        got.1 == want.1,
                        "[{name}] bits32 {bits32} off {off:#x} shape {shape}: memory differs"
                    );
                    // (mxcsr's bit 63 marks a snapshot of generated code, testkit::NO_DE)
                    let regs = |s: &Snap| (s.gpr, s.rflags, s.xmm, s.mxcsr & 0xffff_ffff);
                    assert_eq!(
                        regs(&got.0),
                        regs(&want.0),
                        "[{name}] bits32 {bits32} off {off:#x} shape {shape}"
                    );
                }
            }
        }
    }
}

/// Under `maskmov_inline` a loop of MASKMOVDQU within a page makes no helper call (the mask
/// all set, partial, and zero); without it each one takes the helper (what the switch
/// removes); a destination across a page boundary still takes it.
#[test]
fn maskmovdqu_inline_skips_the_helper() {
    use std::sync::atomic::Ordering;
    use vmmate_x86::jit::{HELPER_PROFILE, helper_profile};
    let _g = testkit::lock();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    // 50 x (maskmovdqu %xmm5,%xmm0; maskmovdqu %xmm6,%xmm0; maskmovdqu %xmm7,%xmm0)
    let code = testkit::assemble(
        "mov $50,%ecx\n1:\nmaskmovdqu %xmm5,%xmm0\nmaskmovdqu %xmm6,%xmm0\nmaskmovdqu %xmm7,%xmm0\ndec %ecx\njnz 1b",
    )
    .expect("assemble")
    .text;
    let data = vec![0u8; 0x2000];
    let count = || -> u64 {
        helper_profile()
            .iter()
            .filter(|(k, _)| k.starts_with("Maskmovdqu"))
            .map(|e| e.1)
            .sum()
    };
    let mut rng = Rng(5);
    for (at, inline_calls) in [(0x400u64, 0u64), (0xff8, 100)] {
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        snap.gpr[7] = testkit::window().data + at;
        snap.xmm[5] = [u64::MAX, u64::MAX];
        snap.xmm[6] = [0x8000_0080_8000_0080, 0x80];
        snap.xmm[7] = [0, 0];
        let case = Case {
            name: "maskmovdqu-loop",
            code: &code,
            data: &data,
            snap,
            flag_mask: 0,
        };
        let before = count();
        let inline = Config {
            maskmov_inline: true,
            ..Config::default()
        };
        testkit::run_emulated(&case, Mode::Jit, inline).expect("run");
        let on = count() - before;
        testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("run");
        let off = count() - before - on;
        assert_eq!(
            on, inline_calls,
            "rDI = data + {at:#x}: helper calls under maskmov_inline"
        );
        // (the gate's levers pass may force the switch on in every Jit)
        if std::env::var_os("VMMATE_X86_LEVERS_FORCE").is_none() {
            assert_eq!(
                off, 150,
                "rDI = data + {at:#x}: helper calls without the switch"
            );
        }
    }
}

/// The bytes MASKMOVDQU does not select are not written (a load-blend-store would write back
/// what it read, losing another thread's store to them): while the JIT stores the even bytes
/// of a 16-byte slot 200,000 times, a host thread keeps storing the odd ones and reading
/// them back; it must always read its own last value.
#[test]
fn maskmovdqu_leaves_unselected_bytes_to_other_threads() {
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use vmmate_x86::jit::{JitThread, SharedJit, fault};
    use vmmate_x86::state::reg;
    use vmmate_x86::{CpuState, Exit};
    let _g = testkit::lock();
    fault::install_guest_faults();
    for (name, cfg) in [
        ("helper", Config::default()),
        (
            "inline",
            Config {
                maskmov_inline: true,
                ..Config::default()
            },
        ),
    ] {
        // SAFETY: a fresh anonymous mapping of our own (code page, then data page).
        let m = unsafe {
            let p = libc::mmap(
                std::ptr::null_mut(),
                0x8000,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            assert_ne!(p, libc::MAP_FAILED);
            p as u64
        };
        // 1: maskmovdqu %xmm1,%xmm0; dec %ecx; jnz 1b; nop
        let code = [0x66, 0x0f, 0xf7, 0xc1, 0xff, 0xc9, 0x75, 0xf8, 0x90];
        let slot = m + 0x4000 + 0x100;
        // SAFETY: our mapping
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
        let stop = AtomicBool::new(false);
        let lost = std::thread::scope(|s| {
            let w = s.spawn(|| {
                // SAFETY: the slot's bytes in our mapping; AtomicU8 has u8's layout
                let b = |k: u64| unsafe { &*((slot + k) as *const AtomicU8) };
                let (mut n, mut lost) = (0u8, 0u64);
                while !stop.load(Ordering::Relaxed) {
                    n = n.wrapping_add(1) | 1;
                    for k in (1..16).step_by(2) {
                        b(k).store(n, Ordering::Relaxed);
                    }
                    for k in (1..16).step_by(2) {
                        lost += (b(k).load(Ordering::Relaxed) != n) as u64;
                    }
                }
                lost
            });
            let j = SharedJit::new(cfg);
            j.lock().add_exit(m + code.len() as u64);
            let mut th = JitThread::new(j.clone());
            let mut cpu = CpuState::new();
            cpu.rip = m;
            cpu.gpr[reg::RCX] = 200_000;
            cpu.gpr[reg::RDI] = slot;
            cpu.xmm[0] = [0xaaaa_aaaa_aaaa_aaaa, 0xaaaa_aaaa_aaaa_aaaa];
            cpu.xmm[1] = [0x0080_0080_0080_0080, 0x0080_0080_0080_0080];
            // SAFETY: the code and the slot lie in our mapping.
            let e = unsafe { th.run(&mut cpu) };
            stop.store(true, Ordering::Relaxed);
            assert_eq!(e, Exit::Boundary(m + code.len() as u64), "{name}");
            fault::forget_cpu(&mut cpu);
            drop((th, j));
            w.join().expect("writer")
        });
        assert_eq!(lost, 0, "{name}: stores to unselected bytes lost");
        // SAFETY: our mapping
        let even: Vec<u8> = (0..16)
            .step_by(2)
            .map(|k| unsafe { *((slot + k) as *const u8) })
            .collect();
        assert!(even.iter().all(|&b| b == 0xaa), "{name}: {even:02x?}");
        // SAFETY: our own mapping.
        unsafe { libc::munmap(m as *mut _, 0x8000) };
    }
}

/// VMASKMOVDQU (VEX.128.66.0F F7 /r; compilers emit it when AVX is allowed; review B M2): the legacy
/// instruction, decoded as such (vex = 0: it writes no register, so nothing is zeroed), with
/// VEX.R/B reaching xmm8..15 and 32-bit code; VEX.L = 1, VEX.vvvv other than 1111b and the
/// memory form are #UD.
#[test]
fn vmaskmovdqu_decodes() {
    for (b, reg, rm, bits64) in [
        (&[0xc5, 0xf9, 0xf7, 0xc5][..], 0, 5, true),
        (&[0xc5, 0x79, 0xf7, 0xc5], 8, 5, true),
        (&[0xc4, 0x41, 0x79, 0xf7, 0xc1], 8, 9, true),
        (&[0xc5, 0xf9, 0xf7, 0xcd], 1, 5, false),
    ] {
        let i = if bits64 { decode(b, 0) } else { decode32(b, 0) }.unwrap();
        assert_eq!(
            (i.op, i.len as usize, i.vex),
            (Op::Maskmovdqu, b.len(), 0),
            "{b:02x?}"
        );
        assert!(
            matches!(i.ops[0], Operand::Xmm(n) if n == reg)
                && matches!(i.ops[1], Operand::Xmm(n) if n == rm)
                && matches!(i.ops[2], Operand::Mem(m) if m.base == 7 && m.size == 16),
            "{b:02x?}: {:?}",
            i.ops
        );
    }
    for b in [
        &[0xc5, 0xfd, 0xf7, 0xc5][..], // VEX.L = 1
        &[0xc5, 0xf1, 0xf7, 0xc5],     // vvvv = 1
        &[0xc5, 0xf9, 0xf7, 0x07],     // memory form
    ] {
        assert!(decode(b, 0).is_err(), "{b:02x?}");
    }
}

fn jits() -> [(&'static str, Config); 3] {
    [
        (
            "interp",
            Config {
                interp_only: true,
                ..Config::default()
            },
        ),
        ("jit", Config::default()),
        (
            "jit-inline",
            Config {
                maskmov_inline: true,
                ..Config::default()
            },
        ),
    ]
}

/// A private read-write mapping of `len` bytes, at `at` when not null.
fn map_rw(at: u64, len: usize) -> u64 {
    if at != 0 {
        return testkit::map_fixed(at, len).unwrap_or_else(|| panic!("{at:#x} is taken"));
    }
    // SAFETY: a fresh anonymous mapping of our own.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    p as u64
}

/// Run `code` (then a NOP, the exit) at `m` with `cpu`'s registers, under `cfg`.
fn run_at(m: u64, code: &[u8], cfg: Config, cpu: &mut vmmate_x86::CpuState) {
    use vmmate_x86::Exit;
    use vmmate_x86::jit::{JitThread, SharedJit, fault};
    fault::install_guest_faults();
    // SAFETY: our mapping
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len());
        *((m + code.len() as u64) as *mut u8) = 0x90;
    }
    let j = SharedJit::new(cfg);
    j.lock().add_exit(m + code.len() as u64);
    let mut th = JitThread::new(j.clone());
    cpu.rip = m;
    // SAFETY: the code and the destinations lie in our mapping.
    let e = unsafe { th.run(cpu) };
    assert_eq!(e, Exit::Boundary(m + code.len() as u64));
    fault::forget_cpu(cpu);
}

/// VMASKMOVDQU stores what MASKMOVDQU stores (the low 128 bits of the data register, the
/// mask's low 128 bits) and writes no register: the upper halves of its data and mask
/// registers, and of every other, stay as they were. Interpreter, JIT helper and inline path,
/// xmm0/xmm5 (C5) and xmm8/xmm9 (C4), unaligned destinations, some across a 4 KB page.
#[test]
fn vmaskmovdqu_stores_and_keeps_every_upper_half() {
    use vmmate_x86::CpuState;
    use vmmate_x86::state::reg;
    let _g = testkit::lock();
    let m = map_rw(0, 0x4000);
    let mut rng = Rng(0x7f7);
    for (code, dn, mn) in [
        (&[0xc5, 0xf9, 0xf7, 0xc5][..], 0usize, 5usize),
        (&[0xc4, 0x41, 0x79, 0xf7, 0xc1], 8, 9),
    ] {
        for off in [0x1400u64, 0x1407, 0x1ff9, 0x2000] {
            for (name, cfg) in jits() {
                let mut cpu = CpuState::new();
                for n in 0..16 {
                    cpu.xmm[n] = [rng.u64(), rng.u64()];
                    cpu.ymmh[n] = [rng.u64(), rng.u64()];
                }
                cpu.gpr[reg::RDI] = m + off;
                let dst = (m + off) as *mut u8;
                // SAFETY: 16 bytes of our mapping
                unsafe { std::ptr::write_bytes(dst, 0x5a, 16) };
                let (xmm, ymmh) = (cpu.xmm, cpu.ymmh);
                run_at(m, code, cfg, &mut cpu);
                let what = format!("{name} {code:02x?} rDI = m + {off:#x}");
                assert_eq!((cpu.xmm, cpu.ymmh), (xmm, ymmh), "{what}: registers");
                assert_eq!(cpu.gpr[reg::RDI], m + off, "{what}: rDI");
                for k in 0..16 {
                    let byte = |v: [u64; 2]| (v[k / 8] >> (8 * (k % 8))) as u8;
                    let want = if byte(xmm[mn]) & 0x80 != 0 {
                        byte(xmm[dn])
                    } else {
                        0x5a
                    };
                    // SAFETY: our mapping
                    assert_eq!(unsafe { *dst.add(k) }, want, "{what}: byte {k}");
                }
            }
        }
    }
    // SAFETY: our own mapping.
    unsafe { libc::munmap(m as *mut _, 0x4000) };
}

/// The 0x67 form (addr32 in 64-bit code: the destination is EDI, zero-extended) under the
/// inline path (review B L2), next to the helper and the interpreter: RDI's high half set,
/// the store lands at EDI, nothing at RDI, RDI unchanged; in a page and across one (the helper).
/// Runs where the window below 4 GiB can be mapped, on macOS in the signed runner.
#[test]
fn maskmovdqu_addr32_inline_stores_at_edi() {
    if testkit::skip_i386() {
        return;
    }
    use vmmate_x86::CpuState;
    use vmmate_x86::state::reg;
    let _g = testkit::lock();
    let m = map_rw(0x5a00_0000, 0x4000);
    let mut rng = Rng(0x67);
    // addr32 maskmovdqu %xmm5,%xmm0
    let code = [0x67, 0x66, 0x0f, 0xf7, 0xc5];
    for off in [0x1400u64, 0x1409, 0x1ff8] {
        for mask in [[u64::MAX, u64::MAX], [0x8000_0080_0000_8080, 0x80 << 56]] {
            for (name, cfg) in jits() {
                let mut cpu = CpuState::new();
                cpu.xmm[0] = [rng.u64(), rng.u64()];
                cpu.xmm[5] = mask;
                let rdi = 0xdead_beef_0000_0000 | (m + off);
                cpu.gpr[reg::RDI] = rdi;
                // SAFETY: our mapping
                unsafe { std::ptr::write_bytes((m + 0x1000) as *mut u8, 0x5a, 0x2000) };
                let xmm = cpu.xmm;
                run_at(m, &code, cfg, &mut cpu);
                let what = format!("{name} EDI = m + {off:#x} mask {mask:x?}");
                assert_eq!(cpu.gpr[reg::RDI], rdi, "{what}: RDI");
                assert_eq!(cpu.xmm, xmm, "{what}: registers");
                for k in 0..0x2000u64 {
                    let i = k.wrapping_sub(off - 0x1000) as usize;
                    let byte = |v: [u64; 2]| (v[i / 8] >> (8 * (i % 8))) as u8;
                    let want = if i < 16 && byte(mask) & 0x80 != 0 {
                        byte(xmm[0])
                    } else {
                        0x5a
                    };
                    // SAFETY: our mapping
                    let got = unsafe { *((m + 0x1000 + k) as *const u8) };
                    assert_eq!(got, want, "{what}: byte at m + {:#x}", 0x1000 + k);
                }
            }
        }
    }
    // SAFETY: our own mapping.
    unsafe { libc::munmap(m as *mut _, 0x4000) };
}
