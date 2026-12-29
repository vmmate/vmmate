//! XPERF-ADDR32FOLD (`Config::addr32_fold`): i386 displacements in the access's own
//! offset, exact through the guard at 4 GB (`jit::addr32_guard`). The word counts run on every
//! host (translation only); the runs, faults past 4 GB included, run where the window below
//! 4 GiB can be mapped, on macOS in the signed runner.

use vmmate_x86::jit::Config;
use vmmate_x86::testkit;

fn words_of(code: &[u8], cfg: Config) -> usize {
    let w = testkit::window();
    assert!(code.len() < testkit::CODE_LIMIT);
    // SAFETY: the window is mapped read/write for the life of the process; the caller holds
    // testkit::lock.
    let region = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
    region.fill(0xcc);
    region[..code.len()].copy_from_slice(code);
    vmmate_x86::jit::block_words(cfg, w.code)
        .expect("block")
        .len()
}

/// Whether the guard at 4 GB is held, for the tests that need it. In the engine it always is:
/// ntdll execs the stage-1 loader with ASLR off, so its VMM_A32GUARD segment lies at 4 GB. This
/// test executable is a plain PIE under ASLR instead: macOS slides its image by a random multiple
/// of 16 KiB above page zero, and a slide under 64 KiB puts its own __TEXT inside the range (about
/// one run in 1,700). Such a run cannot hold the guard, so the test runs again
/// in a fresh process, where the slide is drawn anew, and this one returns false; anything else
/// holding the range fails the test.
fn guard_held(test: &str) -> bool {
    if vmmate_x86::jit::addr32_guard() {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn _dyld_get_image_header(image: u32) -> *const u8;
        }
        // SAFETY: image 0 is the main executable, mapped for the life of the process.
        let image = unsafe { _dyld_get_image_header(0) } as usize;
        let depth: u32 = std::env::var("ADDR32FOLD_RESPAWN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if ((1usize << 32)..(1 << 32) + (64 << 10)).contains(&image) && depth < 4 {
            let out = std::process::Command::new(std::env::current_exe().expect("test executable"))
                .args(["--exact", test, "--test-threads=1"])
                .env("ADDR32FOLD_RESPAWN", (depth + 1).to_string())
                .output()
                .expect("respawn");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("test result: ok. 1 passed"),
                "{test} in a fresh process (image at {image:#x} here): {stdout}"
            );
            return false;
        }
    }
    panic!("{test}: guard at 4 GB reserved");
}

/// Host words of one instruction (before a RET) without and with the switch.
fn words(insn: &[u8], bits32: bool) -> (usize, usize) {
    let off = Config {
        bits32,
        ..Config::default()
    };
    let on = Config {
        addr32_fold: true,
        ..off
    };
    let code: Vec<u8> = insn.iter().copied().chain([0xc3]).collect();
    (words_of(&code, off), words_of(&code, on))
}

/// The forms the census counts as foldable lose a word each (two where the W path needs a MOV
/// for a displacement of 4 KiB or more); the rest, and x64 code (the same bytes with the
/// switch set: Jit::new clears it there), are word for word unchanged.
#[test]
fn foldable_forms_lose_words() {
    let _g = testkit::lock();
    if !guard_held("foldable_forms_lose_words") {
        return;
    }
    let fold: &[(&str, &[u8], usize)] = &[
        ("mov 0x20(%ecx),%eax", &[0x8b, 0x41, 0x20], 1),
        ("mov 8(%ebp),%eax", &[0x8b, 0x45, 0x08], 1),
        ("mov %eax,8(%ebx)", &[0x89, 0x43, 0x08], 1),
        ("add %eax,8(%ebx)", &[0x01, 0x43, 0x08], 1),
        ("mov 0x10(%ebx,%ecx,4),%eax", &[0x8b, 0x44, 0x8b, 0x10], 1),
        (
            "mov 0x400(%ecx),%eax",
            &[0x8b, 0x81, 0x00, 0x04, 0x00, 0x00],
            1,
        ),
        (
            "mov %eax,0x3ffc(%esi)",
            &[0x89, 0x86, 0xfc, 0x3f, 0x00, 0x00],
            2,
        ),
        (
            "movzbl 0x800(%ecx),%eax",
            &[0x0f, 0xb6, 0x81, 0x00, 0x08, 0x00, 0x00],
            1,
        ),
        ("movups 0x10(%ecx),%xmm0", &[0x0f, 0x10, 0x41, 0x10], 1),
        ("movsd %xmm1,0x18(%edx)", &[0xf2, 0x0f, 0x11, 0x4a, 0x18], 1),
    ];
    let keep: &[(&str, &[u8])] = &[
        ("mov -0x20(%ecx),%eax", &[0x8b, 0x41, 0xe0]),
        ("mov (%ecx),%eax", &[0x8b, 0x01]),
        (
            "mov 0x401(%ecx),%eax",
            &[0x8b, 0x81, 0x01, 0x04, 0x00, 0x00],
        ),
        (
            "mov 0x4000(%ecx),%eax",
            &[0x8b, 0x81, 0x00, 0x40, 0x00, 0x00],
        ),
        ("mov 0x10(%esp),%eax", &[0x8b, 0x44, 0x24, 0x10]),
        ("mov %fs:0x18,%eax", &[0x64, 0xa1, 0x18, 0x00, 0x00, 0x00]),
        ("lea 0x20(%ecx),%eax", &[0x8d, 0x41, 0x20]),
    ];
    for &(name, insn, saved) in fold {
        let (off, on) = words(insn, true);
        assert_eq!(
            on + saved,
            off,
            "{name}: i386 words without and with the switch"
        );
    }
    for (name, insn) in keep {
        let (off, on) = words(insn, true);
        assert_eq!(on, off, "{name}: i386 words without and with the switch");
    }
    for (name, insn) in fold
        .iter()
        .map(|&(n, i, _)| (n, i))
        .chain(keep.iter().copied())
    {
        let (off, on) = words(insn, false);
        assert_eq!(on, off, "{name}: x64 words without and with the switch");
    }
}

/// Host words of an i386 snippet (AT&T, `; `-separated, before a RET) without and with the switch.
fn snippet_words(body: &str, bits32: bool) -> (usize, usize) {
    (
        snippet_words_with(body, bits32, false, false),
        snippet_words_with(body, bits32, true, true),
    )
}

/// Host words of an i386 snippet with ADDR32FOLD and ADDR32CARRY as given.
fn snippet_words_with(body: &str, bits32: bool, fold: bool, carry: bool) -> usize {
    let src = format!(
        "{}_p:\n{}\nret\n_e:\n",
        if bits32 { ".code32\n" } else { "" },
        body.replace("; ", "\n")
    );
    let obj = testkit::assemble(&src).expect("assemble");
    let code = obj.func("p");
    let cfg = Config {
        bits32,
        addr32_fold: fold,
        addr32_carry: carry,
        ..Config::default()
    };
    words_of(code, cfg)
}

/// The address a plain MOV left in AD serves the next instruction's access of the same base,
/// index and scale within -256..=255 (int64 halves on i386, `disp32(,%idx,8)`
/// pairs): the whole address computation is saved; not after a load into its base or index,
/// across an instruction, past 255, for another base, index or scale, or in x64 code. (Where
/// control may also enter, a branch target, see `runs::no_shared_address_at_a_branch_target`:
/// i386 branch targets wrap at 4 GB, and this window lies above it.)
#[test]
fn adjacent_accesses_share_the_address() {
    let _g = testkit::lock();
    assert!(vmmate_x86::jit::addr32_guard(), "guard at 4 GB reserved");
    let share: &[(&str, usize)] = &[
        ("mov 0x555a44(,%edi,8),%ebx; mov 0x555a40(,%edi,8),%ecx", 3),
        ("mov %ecx,0x555a40(%edx); mov %ebx,0x555a44(%edx)", 2),
        ("mov 0x555a44(%edx),%ecx; mov %ebx,0x555a40(%edx)", 2),
        ("mov 0x555a40(%edx),%ecx; mov %ebx,0x555b3f(%edx)", 2),
        (
            "mov 0x9000(%esi,%edi,4),%ecx; movl $0,0x9004(%esi,%edi,4)",
            3,
        ),
        (
            "mov 0x555a40(,%edi,8),%ecx; mov 0x555a44(,%edi,8),%edx; movl $0,0x555a48(,%edi,8)",
            6,
        ),
    ];
    let keep: &[&str] = &[
        "mov 0x555a40(,%edi,8),%edi; mov 0x555a44(,%edi,8),%ecx",
        "mov 0x555a40(%edx),%edx; mov 0x555a44(%edx),%ecx",
        "mov 0x555a40(%edx),%ecx; add $1,%ecx; mov 0x555a44(%edx),%ebx",
        "mov 0x555a40(%edx),%ecx; mov 0x555b40(%edx),%ebx",
        "mov 0x555a40(%edx),%ecx; mov 0x555a44(%esi),%ebx",
        "mov 0x555a40(,%edi,8),%ecx; mov 0x555a44(,%edi,4),%ebx",
    ];
    for &(body, saved) in share {
        let (off, on) = snippet_words(body, true);
        assert_eq!(
            on + saved,
            off,
            "{body}: i386 words without and with the switch"
        );
    }
    for body in keep {
        let (off, on) = snippet_words(body, true);
        assert_eq!(on, off, "{body}: i386 words without and with the switch");
    }
    let (off, on) = snippet_words(
        "mov 0x555a44(,%edi,8),%ebx; mov 0x555a40(,%edi,8),%ecx",
        false,
    );
    assert_eq!(on, off, "x64 (0x67) words without and with the switch");
}

/// ADDR32CARRY=0 keeps ADDR32FOLD's words and drops only the shared
/// addresses; the carry is nothing without the fold.
#[test]
fn carry_off_keeps_the_fold_words() {
    let _g = testkit::lock();
    assert!(vmmate_x86::jit::addr32_guard(), "guard at 4 GB reserved");
    let pairs = [
        "mov 0x555a44(,%edi,8),%ebx; mov 0x555a40(,%edi,8),%ecx",
        "mov %ecx,0x555a40(%edx); mov %ebx,0x555a44(%edx)",
        "mov 0x9000(%esi,%edi,4),%ecx; movl $0,0x9004(%esi,%edi,4)",
    ];
    for body in pairs {
        let plain = snippet_words_with(body, true, false, false);
        let fold = snippet_words_with(body, true, true, false);
        let carry = snippet_words_with(body, true, true, true);
        assert!(
            carry < fold,
            "{body}: the carry saves words ({carry} vs {fold})"
        );
        assert_eq!(
            snippet_words_with(body, true, false, true),
            plain,
            "{body}: carry without the fold"
        );
        let a = body
            .split("; ")
            .map(|i| snippet_words_with(i, true, true, false));
        let b = body
            .split("; ")
            .map(|i| snippet_words_with(i, true, false, false));
        assert_eq!(
            plain - fold,
            a.zip(b).map(|(f, p)| p - f).sum::<usize>(),
            "{body}: carry off saves only what each access's fold saves"
        );
    }
}

/// i386 address forms with a displacement past 12 bits take fewer words with or without the
/// switch: `disp32(,%idx,s)` is the constant and one shifted ADD, and a base plus a displacement
/// below 16 MiB two ADDs (#hi, LSL #12 and #lo) instead of MOVZ, MOVK and ADD.
#[test]
fn wide_displacements_take_fewer_words() {
    let _g = testkit::lock();
    for (body, words) in [
        ("mov 0x555a44(,%edi,8),%ebx", 4),
        ("mov 0x555a40(%edx),%ecx", 3),
        ("mov 0x123000(%edx),%ecx", 2),
        ("mov -0x1234(%edx),%ecx", 3),
        ("mov 0x12345678(%edx),%ecx", 4),
    ] {
        let (off, _) = snippet_words(body, true);
        let (ret, _) = snippet_words("nop", true);
        assert_eq!(off - ret, words, "{body}: i386 words of the access");
    }
}

/// The guard's whole range is inaccessible on this host: the kernel refuses to read a byte
/// from any 4 KiB of it (EFAULT, no signal), as a folded access past 4 GB must fault there.
/// On macOS the range lies below the map's lowest address; on Linux it is our PROT_NONE
/// mapping. (The folded code itself runs in `runs`, where the window below 4 GiB can be mapped,
/// on macOS in the signed runner.)
#[test]
fn guard_range_is_inaccessible() {
    if !guard_held("guard_range_is_inaccessible") {
        return;
    }
    let mut fds = [0; 2];
    // SAFETY: a fresh pipe of our own.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    for off in (0..64usize << 10).step_by(4096) {
        let a = (1usize << 32) + off;
        // SAFETY: write(2) copies from `a` in the kernel, which reports an inaccessible source
        // as EFAULT instead of a signal; the pipe is ours.
        let n = unsafe { libc::write(fds[1], a as *const libc::c_void, 1) };
        let e = std::io::Error::last_os_error().raw_os_error();
        assert_eq!((n, e), (-1, Some(libc::EFAULT)), "{a:#x} readable");
    }
    // SAFETY: our pipe's descriptors.
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
}

mod runs {
    use vmmate_x86::jit::{Config, fault};
    use vmmate_x86::testkit::{self, Case, Rng, Snap};
    use vmmate_x86::{Fault, Mode};

    fn code32(body: &str) -> Vec<u8> {
        let src = format!(".code32\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
        testkit::assemble(&src)
            .expect("assemble")
            .func("p")
            .to_vec()
    }

    fn snap32(rng: &mut Rng) -> Snap {
        let w = testkit::window32();
        let mut s = Snap::default();
        for r in &mut s.gpr {
            *r = rng.u64() & 0xffff_ffff;
        }
        s.gpr[4] = w.data + 0x8000;
        s.gpr[3] = w.data;
        s.gpr[6] = w.data + 0x400;
        s.gpr[7] = w.data + 0x800;
        s.rflags = 0x202;
        s.mxcsr = 0x1f80;
        s
    }

    fn fold() -> Config {
        Config {
            addr32_fold: true,
            ..Config::default()
        }
    }

    /// Folded loads, stores, read-modify-writes and vector accesses end in the interpreter's
    /// state; so do a base + index sum that wraps at 4 GB into valid memory (folded: the W
    /// ADD wraps it) and a negative displacement outside the fold's range (kept).
    #[test]
    fn folded_accesses_match_the_interpreter() {
        if testkit::skip_i386() {
            return;
        }
        fault::install_guest_faults();
        let _g = testkit::lock();
        let code = code32(
            "mov 0x20(%ebx), %ecx; mov %ecx, 0x104(%ebx); addl $5, 8(%ebx); \
             mov $3, %eax; mov 0x10(%ebx,%eax,4), %edx; add %edx, 0x200(%ebx,%eax,8); \
             movups 0x30(%ebx), %xmm0; movups %xmm0, 0x300(%ebx); movzbl 0x7ff(%ebx), %ebp; \
             mov %ebp, 0x400(%esi); incl 0x7c(%edi); lea 0x40000(%ebx), %eax; \
             mov -0x3fff0(%eax), %ecx; mov $-16, %eax; mov 0x20(%ebx,%eax), %edx",
        );
        for seed in 1..=4 {
            let mut rng = Rng(0xadd3_2000 + seed);
            let snap = snap32(&mut rng);
            let data: Vec<u8> = (0..0x1000).map(|_| rng.u64() as u8).collect();
            let case = Case {
                name: "fold",
                code: &code,
                data: &data,
                snap,
                flag_mask: 0x8d5,
            };
            let i = testkit::run_emulated32(&case, Mode::Interp, Config::default())
                .unwrap_or_else(|f| panic!("seed {seed}: interpreter faulted: {f:?}"));
            let j = testkit::run_emulated32(&case, Mode::Jit, fold())
                .unwrap_or_else(|f| panic!("seed {seed}: JIT faulted: {f:?}"));
            let d = testkit::diff(&i, &j, 0x8d5);
            assert!(d.is_empty(), "seed {seed}: interpreter vs JIT:\n{d}");
        }
    }

    /// Adjacent MOVs sharing the address in AD (base, base + index and `disp32(,%idx,s)`
    /// pairs and chains, loads and stores, forward and back) end in the interpreter's state.
    #[test]
    fn shared_addresses_match_the_interpreter() {
        if testkit::skip_i386() {
            return;
        }
        fault::install_guest_faults();
        let _g = testkit::lock();
        let d = testkit::window32().data;
        let code = code32(&format!(
            "mov $3, %eax; mov 0x420(%ebx,%eax,8), %ecx; mov 0x424(%ebx,%eax,8), %edx; \
             mov %edx, 0x520(%ebx,%eax,8); mov %ecx, 0x51c(%ebx,%eax,8); \
             mov 0x600(%ebx), %ecx; mov 0x6ff(%ebx), %edx; mov %ecx, 0x700(%ebx); \
             movl $0, 0x704(%ebx); mov %edx, 0x708(%ebx); \
             mov {a}(,%eax,8), %ecx; mov {b}(,%eax,8), %edx; mov %edx, {c}(,%eax,8); \
             mov %ecx, {e}(,%eax,8); mov {a}(,%eax,8), %eax; mov {b}(,%eax,4), %ebp",
            a = d + 0x800,
            b = d + 0x804,
            c = d + 0x900,
            e = d + 0x8fc,
        ));
        for seed in 1..=4 {
            let mut rng = Rng(0xadd3_3000 + seed);
            let snap = snap32(&mut rng);
            let mut data: Vec<u8> = (0..0x1000).map(|_| rng.u64() as u8).collect();
            // (the last load's value indexes the next access: a small one keeps it inside)
            data[0x818..0x81c].copy_from_slice(&0x40u32.to_le_bytes());
            let case = Case {
                name: "share",
                code: &code,
                data: &data,
                snap,
                flag_mask: 0x8d5,
            };
            let i = testkit::run_emulated32(&case, Mode::Interp, Config::default())
                .unwrap_or_else(|f| panic!("seed {seed}: interpreter faulted: {f:?}"));
            let carry = Config {
                addr32_carry: true,
                ..fold()
            };
            let j = testkit::run_emulated32(&case, Mode::Jit, carry)
                .unwrap_or_else(|f| panic!("seed {seed}: JIT faulted: {f:?}"));
            let df = testkit::diff(&i, &j, 0x8d5);
            assert!(df.is_empty(), "seed {seed}: interpreter vs JIT:\n{df}");
        }
    }

    /// A branch target held in the block (a loop head) takes no address from the instruction
    /// before it: control also enters there from the branch.
    #[test]
    fn no_shared_address_at_a_branch_target() {
        if testkit::skip_i386() {
            return;
        }
        let _g = testkit::lock();
        if !super::guard_held("runs::no_shared_address_at_a_branch_target") {
            return;
        }
        let words = |body: &str, on: bool| {
            let code = code32(body);
            let w = testkit::window32();
            // SAFETY: the i386 window is mapped read/write for the life of the process; the
            // caller holds testkit::lock.
            let region =
                unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
            region.fill(0xcc);
            region[..code.len()].copy_from_slice(&code);
            let cfg = Config {
                bits32: true,
                addr32_fold: on,
                addr32_carry: on,
                ..Config::default()
            };
            vmmate_x86::jit::block_words(cfg, w.code)
                .expect("block")
                .len()
        };
        let straight = "mov 0x555a40(%edx),%ecx; mov 0x555a44(%edx),%ebx; dec %eax; jne 1f; 1: ret";
        assert_eq!(
            words(straight, true) + 2,
            words(straight, false),
            "{straight}"
        );
        let head = "mov 0x555a40(%edx),%ecx; 1: mov 0x555a44(%edx),%ebx; dec %eax; jne 1b; ret";
        assert_eq!(words(head, true), words(head, false), "{head}");
    }

    /// An access whose register plus displacement passes 4 GB: a page fault at the
    /// instruction, at the wrapped address (below the displacement: the null region), a write
    /// for a store; the same as without the switch.
    #[test]
    fn wrapping_accesses_fault_at_the_wrapped_address() {
        if testkit::skip_i386() {
            return;
        }
        fault::install_guest_faults();
        let _g = testkit::lock();
        let w = testkit::window32();
        // (body, wrapped address, a write, offset of the faulting instruction)
        let cases: &[(&str, u64, bool, u64)] = &[
            (
                "nop; mov $0xfffffff0, %ecx; mov 0x20(%ecx), %eax",
                0x10,
                false,
                6,
            ),
            ("nop; mov $0xfffffffc, %ebp; mov 8(%ebp), %eax", 4, false, 6),
            (
                "nop; mov $0xfffffff0, %ecx; mov %eax, 0x20(%ecx)",
                0x10,
                true,
                6,
            ),
            ("nop; mov $0xfffffffc, %ebx; add %eax, 8(%ebx)", 4, false, 6),
            (
                "nop; mov $0xffffff00, %ebx; mov $0x3e, %ecx; mov 0x10(%ebx,%ecx,4), %eax",
                8,
                false,
                11,
            ),
            (
                "nop; mov $0xffffff00, %ecx; mov 0x400(%ecx), %eax",
                0x300,
                false,
                6,
            ),
            (
                "nop; mov $0xfffff000, %esi; mov %eax, 0x3ffc(%esi)",
                0x2ffc,
                true,
                6,
            ),
            (
                "nop; mov $0xfffffff8, %ecx; movups 0x10(%ecx), %xmm0",
                8,
                false,
                6,
            ),
        ];
        for &(body, addr, write, at) in cases {
            let code = code32(body);
            let data = vec![0u8; 64];
            for (label, cfg) in [("off", Config::default()), ("on", fold())] {
                let mut rng = Rng(7);
                let case = Case {
                    name: "wrap",
                    code: &code,
                    data: &data,
                    snap: snap32(&mut rng),
                    flag_mask: 0,
                };
                let r = testkit::run_emulated32(&case, Mode::Jit, cfg);
                assert_eq!(r.err(), Some(Fault::PageFault), "{body} ({label})");
                let c = testkit::last_state();
                assert_eq!(c.fault_addr, addr, "{body} ({label}): fault address");
                assert_eq!(
                    c.fault_info & vmmate_x86::state::fault::WRITE != 0,
                    write,
                    "{body} ({label}): write"
                );
                assert_eq!(
                    c.rip,
                    w.code + at,
                    "{body} ({label}): RIP at the instruction"
                );
            }
        }
    }
}
