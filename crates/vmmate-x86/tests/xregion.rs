//! Tier-1 local regions (`Config::region_max`, docs/designs/x86-region-tier1.md): the JIT's
//! state where a guest instruction inside a region faults (on the fall-through path and on an
//! out-of-line path) is the interpreter's; a write into a region's second page is seen; side
//! exits (beyond the window, backward) leave and come back; a region past its cap links on;
//! with the switch on, a block that forms no region is translated word for word as with it off.
//! (The kernels of tests/xcodegen.rs run every region shape against the interpreter under the
//! lever combinations.)

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, Config, fault};
use vmmate_x86::state::fl;
use vmmate_x86::testkit::{self, Snap};
use vmmate_x86::{Emulator, Exit, Fault, Mode};

fn region(cap: usize) -> Config {
    Config {
        region_max: cap,
        ..Config::default()
    }
}

fn assemble(src: &str) -> testkit::Object {
    testkit::assemble(&format!(
        ".globl _p\n_p:\n{}\n.globl _e\n_e:\n",
        src.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{src}: {e}"))
}

/// A mapping of our own that is never accessible.
fn bad_page() -> u64 {
    static P: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        // SAFETY: a fresh anonymous mapping, never accessible.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x4000,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        p as u64
    })
}

/// Run `src` (x64) in `mode` from RCX = `iters`, RBX = the data, R10 = an inaccessible page,
/// to its end or to the label `stop`: how it left, the state, RIP and the data.
fn run(
    src: &str,
    iters: u64,
    mode: Mode,
    cfg: Config,
    stop: Option<&str>,
) -> (Exit, Snap, u64, Vec<u8>) {
    let obj = assemble(src);
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    let w = testkit::window();
    let data = vec![0u8; 0x1000];
    // SAFETY: the window is ours while we hold testkit::lock (the callers do).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[10] = bad_page();
    let mut c = s.to_cpu(w.code);
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    if let Some(l) = stop {
        emu.add_exit(w.code + (obj.sym(l) - obj.sym("p")) as u64);
    }
    // SAFETY: the code touches the window's data region and the inaccessible page only.
    let exit = unsafe { emu.run(&mut c) };
    // SAFETY: as above.
    let d = unsafe { std::slice::from_raw_parts(w.data as *const u8, data.len()) }.to_vec();
    (exit, Snap::from_cpu(&c), c.rip, d)
}

/// `src` ends where the interpreter ends, with the switch off and on (and with the engine's
/// levers), and the runs with it on translate at least one region. With `fault`: the
/// interpreter stops at that label, where the JIT faults (the interpreter cannot take a fault
/// of an inaccessible page), with the same state.
fn same_as_interp(what: &str, src: &str, iters: u64) {
    same_as_interp_at(what, src, iters, None);
}

fn same_as_interp_at(what: &str, src: &str, iters: u64, fault: Option<&str>) {
    let want = run(src, iters, Mode::Interp, Config::default(), fault);
    assert!(matches!(want.0, Exit::Boundary(_)), "{what}: {:?}", want.0);
    for (name, cfg) in [
        ("off", Config::default()),
        ("region", region(jit::REGION_DEFAULT)),
        ("region 16", region(16)),
        (
            "every,ic,region",
            Config::default().with_levers("every,ic,region").unwrap(),
        ),
        (
            "every,ic,fault_flags,region",
            Config::default()
                .with_levers("every,ic,fault_flags,region")
                .unwrap(),
        ),
    ] {
        let r0 = jit::REGIONS.load(Ordering::Relaxed);
        let got = run(src, iters, Mode::Jit, cfg, None);
        let exit = if fault.is_some() {
            Exit::Fault(Fault::PageFault)
        } else {
            want.0
        };
        assert_eq!(got.0, exit, "{what} [{name}]: exit");
        let d = testkit::diff(&(want.1, want.3.clone()), &(got.1, got.3.clone()), 0);
        assert!(d.is_empty(), "{what} [{name}]: {d}");
        assert_eq!(got.2, want.2, "{what} [{name}]: rip");
        if cfg.region_max != 0 {
            assert!(
                jit::REGIONS.load(Ordering::Relaxed) > r0,
                "{what} [{name}]: no region formed"
            );
        }
    }
}

/// A loop with an if/else; in one round a load from the inaccessible page runs, on the
/// fall-through path's own fork (rcx = 5) or on an out-of-line path (rcx = 6). The CMP's flags
/// are live past the load (ADC), so the state at the fault is exact.
#[test]
fn a_fault_inside_a_region_sees_the_interpreters_state() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for (what, fall, path, at) in [
        ("fall-through path", 5, 100, "fall"),
        ("out-of-line path", 100, 6, "path"),
    ] {
        let src = format!(
            "xor %edx,%edx; \
             1: mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jne 3f; add $5,%rdx; \
             cmp ${fall},%rcx; jne 4f; .globl _fall; _fall: mov (%r10),%r8; 4: adc $1,%rdx; jmp 2f; \
             3: lea 1(%rdx),%rdx; cmp ${path},%rcx; je _path; sub $2,%rdx; adc $2,%rdx; \
             2: dec %rcx; jnz 1b; jmp 9f; \
             .globl _path; _path: mov 8(%r10),%r8; adc %r8,%rdx; jmp 2b; \
             9: xor %eax,%eax"
        );
        same_as_interp_at(what, &src, 9, Some(at));
    }
}

/// Under
/// Config::fault_flags the flags in the context of a fault inside a region are the
/// interpreter's, where the faulting load is the first instruction of an out-of-line path, a
/// Jcc chained into a path (its producer's flags in NZCV), a SETcc in a path, and an ADC path.
/// In each the flags are dead past the load except through the fault context.
#[test]
fn fault_context_flags_inside_a_region() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let shapes = [
        (
            "a fault at a path's first instruction",
            "xor %edx,%edx; 1: lea 1(%rdx),%rdx; cmp $5,%rcx; je _f; add $2,%rdx; \
             2: dec %rcx; jnz 1b; jmp 9f; _f: mov (%r10),%r8; xor %eax,%eax; jmp 2b; \
             9: xor %eax,%eax",
        ),
        (
            "a Jcc chained into a path",
            "xor %edx,%edx; 1: mov %ecx,%eax; sub $5,%eax; jae 3f; add $1,%rdx; \
             2: dec %rcx; jnz 1b; jmp 9f; 3: jne 4f; _f: mov (%r10),%r8; 4: xor %r9d,%r9d; \
             jmp 2b; 9: xor %eax,%eax",
        ),
        (
            "a SETcc in a path",
            "xor %edx,%edx; 1: cmp $5,%rcx; jbe 3f; add $1,%rdx; 2: dec %rcx; jnz 1b; jmp 9f; \
             3: sete %r9b; cmp $1,%r9b; je _f; 4: xor %eax,%eax; jmp 2b; \
             _f: mov (%r10),%r8; jmp 4b; 9: xor %eax,%eax",
        ),
        (
            "an ADC path",
            "xor %edx,%edx; 1: cmp $5,%rcx; je 3f; add $1,%rdx; 2: dec %rcx; jnz 1b; jmp 9f; \
             3: adc $7,%rdx; _f: mov (%r10),%r8; xor %eax,%eax; jmp 2b; 9: xor %eax,%eax",
        ),
    ];
    let levers = [
        "fault_flags",
        "fault_flags,region",
        "every,ic,fault_flags,region",
        "fault_flags,split_lock_exact",
        "fault_flags,region,split_lock_exact",
        "every,ic,fault_flags,region,split_lock_exact",
    ];
    for (what, src) in shapes {
        let want = run(src, 9, Mode::Interp, Config::default(), Some("f"));
        assert!(matches!(want.0, Exit::Boundary(_)), "{what}: {:?}", want.0);
        for l in levers {
            let cfg = Config::default().with_levers(l).unwrap();
            let r0 = jit::REGIONS.load(Ordering::Relaxed);
            let got = run(src, 9, Mode::Jit, cfg, None);
            assert_eq!(got.0, Exit::Fault(Fault::PageFault), "{what} [{l}]: exit");
            let d = testkit::diff(
                &(want.1, want.3.clone()),
                &(got.1, got.3.clone()),
                fl::ARITH,
            );
            assert!(d.is_empty(), "{what} [{l}]: {d}");
            assert_eq!(got.2, want.2, "{what} [{l}]: rip");
            if cfg.region_max != 0 {
                assert!(
                    jit::REGIONS.load(Ordering::Relaxed) > r0,
                    "{what} [{l}]: no region formed"
                );
            }
        }
    }
}

/// The region's loop head sits 32 bytes before a page boundary, so its out-of-line path is on
/// the next page; in round 20 the fall-through path rewrites that path's ADD immediate (1 -> 9):
/// the region is dropped and the new code runs from then on.
#[test]
fn a_write_into_the_regions_second_page_is_seen() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; jmp 1f; .p2align 14; .skip 0x3fe0; \
               1: test $1,%cl; jnz 3f; add $2,%rdx; cmp $20,%ecx; jne 2f; \
               movb $9,Limm(%rip); jmp 2f; \
               .skip 0x40; 3: .byte 0x48,0x83,0xc2; Limm: .byte 0x01; \
               2: dec %ecx; jnz 1b; xor %eax,%eax";
    let obj = assemble(src);
    // (the loop head at 0x7fe0, 32 bytes before a 16 KiB boundary; the path's ADD past 0x8000,
    // so the region crosses a host page boundary on both 4 KiB and 16 KiB hosts)
    let text = &obj.text[obj.sym("p")..obj.sym("e")];
    let add = text
        .windows(4)
        .position(|w| w == [0x48, 0x83, 0xc2, 0x01])
        .expect("the path's ADD");
    assert_eq!((text[0x7fe0], add >> 14), (0xf6, 2), "the layout");
    let want = run(src, 40, Mode::Interp, Config::default(), None);
    // (20 even rounds of 2; the odd rounds 39..21 add 1, the ones after the write 9)
    assert_eq!(want.1.gpr[2], 20 * 2 + 10 + 10 * 9);
    same_as_interp("second page", src, 40);
}

/// Forks whose taken targets are out of a region's reach leave through slots and come back:
/// one 5,000 bytes on (past the window), one before the region's entry.
#[test]
fn side_exits_leave_and_come_back() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let src = "xor %edx,%edx; jmp 1f; Lback: add $3,%rdx; jmp 2f; \
               1: test $4,%cl; jz 3f; inc %rdx; 3: test $1,%cl; jnz Lback; test $2,%cl; jnz Lfar; \
               add $1,%rdx; \
               2: dec %ecx; jnz 1b; jmp 9f; .skip 5000; Lfar: add $7,%rdx; jmp 2b; \
               9: xor %eax,%eax";
    let x0 = jit::REGION_SIDE_EXITS.load(Ordering::Relaxed);
    same_as_interp("side exits", src, 50);
    assert!(jit::REGION_SIDE_EXITS.load(Ordering::Relaxed) >= x0 + 2);
}

/// A loop longer than a 16-instruction cap: the region stops and links on, with the same result.
#[test]
fn a_region_past_its_cap_links_on() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let mut body = String::new();
    for k in 0..8 {
        body.push_str(&format!(
            "test ${},%cl; jz 3{k}f; add ${},%rdx; 3{k}: ",
            1 << (k % 6),
            k + 1
        ));
    }
    let src = format!("xor %edx,%edx; 1: {body} dec %ecx; jnz 1b; xor %eax,%eax");
    same_as_interp("cap", &src, 70);
}

/// With the switch on, every block that forms no region is the switch-off translation word
/// for word (a linear sweep through a corpus of block starts), and the corpus forms regions
/// elsewhere (at its loop heads with an if/else, the only entries regions form at: `loops_to`;
/// the last four loops are there for that). Skipped under VMMATE_X86_LEVERS_FORCE, which forces its levers on the switch-off
/// Jit too.
#[test]
fn blocks_without_a_region_are_unchanged() {
    if std::env::var_os("VMMATE_X86_LEVERS_FORCE").is_some() {
        return;
    }
    let _g = testkit::lock();
    let src = "1: mov %ecx,%eax; and $3,%eax; cmp $1,%eax; jne 3f; add $5,%edx; jmp 2f; \
               3: sub $1,%edx; 2: dec %ecx; jnz 1b; \
               4: add %eax,%edi; adc $0,%edx; dec %ecx; jnz 4b; \
               cmp $3,%eax; je 5f; jl 6f; inc %edx; 5: dec %edx; 6: \
               mov (%rbx),%rax; test %rax,%rax; jz 7f; call *%rax; 7: \
               fldz; fld1; faddp; fstpl (%rbx); cmp $1,%eax; jne 8f; fld1; fstpl 8(%rbx); 8: \
               movups (%rbx),%xmm0; addps %xmm1,%xmm0; mulps %xmm2,%xmm0; addps %xmm0,%xmm3; \
               9: test $1,%cl; jz 10f; add $1,%edx; 10: dec %ecx; jnz 9b; \
               11: test $2,%cl; jz 12f; sub $1,%edi; 12: dec %ecx; jnz 11b; \
               13: cmp $7,%edx; jae 14f; add %ecx,%edx; 14: dec %ecx; jnz 13b; \
               15: test %edi,%edi; js 16f; shl $1,%edi; 16: dec %ecx; jnz 15b; \
               ret";
    let obj = assemble(src);
    let code = &obj.text[obj.sym("p")..obj.sym("e")];
    // SAFETY: a fresh anonymous mapping, leaked (the JIT's memos keep its addresses).
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x10000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    } as u64;
    // SAFETY: inside the mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
    // (the mapping stands for a mapped PE image: tier-1 regions form only there)
    jit::test_image(m, 0x10000);
    let mut off = jit::Jit::new(Config::default());
    let mut on = jit::Jit::new(region(jit::REGION_DEFAULT));
    let (mut same, mut regions) = (0, 0);
    for at in m..m + code.len() as u64 {
        let (Some((a, ra)), Some((b, rb))) = (
            jit::test_translate_code(&mut off, at),
            jit::test_translate_code(&mut on, at),
        ) else {
            continue;
        };
        assert!(!ra, "{:#x}: a region with the switch off", at - m);
        if rb {
            regions += 1;
        } else {
            // (host addresses particular to each Jit, as MOVZ/MOVK immediates, masked)
            let mask = |v: Vec<u32>| -> Vec<u32> {
                v.into_iter()
                    .map(|w| match w & 0x7f80_0000 {
                        0x5280_0000 | 0x7280_0000 => w & !(0xffff << 5),
                        _ => w,
                    })
                    .collect()
            };
            assert_eq!(
                mask(a),
                mask(b),
                "{:#x}: a block without a region differs",
                at - m
            );
            same += 1;
        }
    }
    assert!(
        same > 20 && regions > 3,
        "{same} unchanged, {regions} regions"
    );
}
