//! CALLINL (`Config::call_inline`, docs/designs/xlat-2x-plan.md 8): a tier-1 block
//! goes on into a short leaf callee of a direct CALL and, from its RET, at the code after the
//! CALL; the RET compares the address it popped with the CALL's return address and leaves as a
//! ring miss does when they differ. Every case runs in the interpreter (the oracle) and in the
//! JIT under several lever sets with the switch off and on; the state and memory (the stack
//! included) match the oracle's, and the leaf cases inline at least one call site. The i386
//! cases run on Linux only (the i386 window).

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config, Jit, fault};
use vmmate_x86::testkit::{self, Case, Snap};

#[path = "callinl_cases/mod.rs"]
mod cases;
use cases::{CASES, LEVERS, code};

/// CF PF AF ZF SF OF.
const ARITH: u64 = 0x8d5;

fn levers(names: &str) -> Config {
    Config::default()
        .with_levers(names)
        .unwrap_or_else(|| panic!("unknown lever in {names}"))
}

fn inl(cfg: Config) -> Config {
    Config {
        call_inline: true,
        ..cfg
    }
}

fn data() -> Vec<u8> {
    let mut d = vec![0u8; 0x9000];
    for (k, c) in d[..0x100].chunks_mut(4).enumerate() {
        c.copy_from_slice(&(1.25f32 + k as f32).to_le_bytes());
    }
    d
}

fn snap(bits32: bool, rflags: u64) -> Snap {
    let w = window(bits32);
    let mut s = Snap {
        rflags,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[6] = 0x1234;
    s.gpr[7] = w.data + 0x100;
    s.xmm[1] = [0x7fc0_0001_3f80_0000, 0x0000_0001_bf80_0000];
    s.xmm[2] = [0x4000_0000_0080_0000, 0xff80_0000_3fc0_0000];
    s
}

fn window(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

/// An address that faults (the fault cases' operand): the middle 64 KiB of a mapping of our
/// own made inaccessible, as the difforacle's guard area (i386: below 4 GiB).
fn guard(bits32: bool) -> u64 {
    static G64: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static G32: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let make = |bits32: bool| {
        let len = 0x30000usize;
        let base = if bits32 {
            testkit::map_fixed(0x2800_0000, len).expect("i386 guard area at 0x28000000")
        } else {
            // SAFETY: a fresh anonymous mapping of our own, kept for the process.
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
        };
        // SAFETY: the middle 64 KiB of the mapping just made.
        let rc = unsafe {
            libc::mprotect(
                (base + 0x10000) as *mut libc::c_void,
                0x10000,
                libc::PROT_NONE,
            )
        };
        assert_eq!(rc, 0);
        base + 0x10000
    };
    if bits32 {
        *G32.get_or_init(|| make(true))
    } else {
        *G64.get_or_init(|| make(false))
    }
}

type Run = Result<(Snap, Vec<u8>), String>;

fn run(code: &[u8], bits32: bool, mode: Mode, cfg: Config, s: Snap) -> Run {
    let data = data();
    let case = Case {
        name: "callinl",
        code,
        data: &data,
        snap: s,
        flag_mask: ARITH,
    };
    let r = if bits32 {
        testkit::run_emulated32(&case, mode, cfg)
    } else {
        testkit::run_emulated(&case, mode, cfg)
    };
    // (a fault: its kind and the state at it, the faulting instruction's address and stack)
    r.map_err(|f| {
        let st = testkit::last_state();
        format!("{f:?} at rip {:#x} rsp {:#x}", st.rip, st.gpr[4])
    })
}

fn same(want: &Run, got: &Run) -> String {
    match (want, got) {
        (Ok(a), Ok(b)) => testkit::diff(a, b, ARITH),
        (Err(a), Err(b)) if a == b => String::new(),
        _ => format!("oracle {want:?}\nemu {got:?}"),
    }
}

/// `body` (with `funcs`) under each of `sets`, the switch off and on, against the oracle,
/// entering with CF clear and set; returns the call sites the switch-on runs inlined.
fn check(name: &str, body: &str, funcs: &str, bits32: bool, sets: &[&str]) -> u64 {
    let code = code(body, funcs, bits32);
    let mut sites = 0;
    for rflags in [0x202, 0x203] {
        let s = snap(bits32, rflags);
        let want = run(&code, bits32, Mode::Interp, Config::default(), s);
        for names in sets {
            for on in [false, true] {
                let cfg = if on {
                    inl(levers(names))
                } else {
                    levers(names)
                };
                let s0 = jit::CALLINL_SITES.load(Relaxed);
                let got = run(&code, bits32, Mode::Jit, cfg, s);
                let n = jit::CALLINL_SITES.load(Relaxed) - s0;
                assert!(on || n == 0, "{name}: inlined with the switch off");
                sites += n;
                let d = same(&want, &got);
                assert!(
                    d.is_empty(),
                    "{name} [{names}] callinl {on} bits32 {bits32} rflags {rflags:#x}:\n{d}"
                );
            }
        }
    }
    sites
}

fn all_cases(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for &(name, body, funcs, inlined) in CASES {
        let sites = check(name, body, funcs, bits32, &LEVERS);
        if inlined {
            assert!(sites > 0, "{name} bits32 {bits32}: no call site inlined");
        } else {
            assert_eq!(sites, 0, "{name} bits32 {bits32}: inlined a non-leaf");
        }
    }
}

#[test]
fn cases_match_the_interpreter_x64() {
    all_cases(false);
}

#[test]
fn cases_match_the_interpreter_i386() {
    if testkit::skip_i386() {
        return;
    }
    all_cases(true);
}

/// (j) Blocks cut short by `max_block_insts` before, at and after the callee: the callee's
/// budget is taken whole or not at all, and the block links on at its end.
fn short_blocks(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = code(
        "mov $7,%ecx; 1: inc DX; call Lf; add AX,DX; dec %ecx; jnz 1b",
        "Lf: lea 3(AX),AX; xor $5,AX; ret",
        bits32,
    );
    let s = snap(bits32, 0x202);
    let want = run(&code, bits32, Mode::Interp, Config::default(), s);
    for max in 1..=8 {
        for names in ["", "call_cont", "every,ic,fault_flags,x87_t1"] {
            let cfg = Config {
                max_block_insts: max,
                ..inl(levers(names))
            };
            let s0 = jit::CALLINL_SITES.load(Relaxed);
            let got = run(&code, bits32, Mode::Jit, cfg, s);
            let d = same(&want, &got);
            assert!(d.is_empty(), "max {max} [{names}] bits32 {bits32}:\n{d}");
            // the call and its 3-instruction callee fit whole from 6 on (inc, call, callee, add)
            if max >= 6 {
                assert!(
                    jit::CALLINL_SITES.load(Relaxed) > s0,
                    "max {max} [{names}] bits32 {bits32}: not inlined"
                );
            }
        }
    }
}

#[test]
fn short_blocks_x64() {
    short_blocks(false);
}

#[test]
fn short_blocks_i386() {
    if testkit::skip_i386() {
        return;
    }
    short_blocks(true);
}

/// (f) A fault inside the inlined callee reports the callee's instruction and the stack with
/// the return address pushed, as without the switch.
fn fault_in_callee(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = code("call Lz; inc DX", "Lz: inc %esi; mov (DI),AX; ret", bits32);
    let mut s = snap(bits32, 0x202);
    s.gpr[7] = guard(bits32) + 0x10;
    // (the oracle is the JIT without the switch: the interpreter alone turns no host fault into
    // a guest one)
    for names in LEVERS {
        let want = run(&code, bits32, Mode::Jit, levers(names), s);
        assert!(want.is_err(), "{want:?}");
        let got = run(&code, bits32, Mode::Jit, inl(levers(names)), s);
        let d = same(&want, &got);
        assert!(d.is_empty(), "[{names}] bits32 {bits32}:\n{d}");
    }
}

#[test]
fn fault_in_callee_x64() {
    fault_in_callee(false);
}

#[test]
fn fault_in_callee_i386() {
    if testkit::skip_i386() {
        return;
    }
    fault_in_callee(true);
}

/// (r) A fault inside the inlined callee, fixed and resumed (an SEH handler returning
/// EXCEPTION_CONTINUE_EXECUTION): the run goes on in the callee and returns through its guard.
#[test]
fn fault_in_callee_resumed_x64() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = code(
        "mov $4,%ecx; 1: call Lz; add AX,DX; dec %ecx; jnz 1b",
        "Lz: inc %esi; mov (DI),AX; ret",
        false,
    );
    let mut s = snap(false, 0x202);
    s.gpr[7] = guard(false) + 0x10;
    let data = data();
    let case = Case {
        name: "callinl resumed",
        code: &code,
        data: &data,
        snap: s,
        flag_mask: ARITH,
    };
    let good = testkit::window().data + 0x20;
    let fix = |cpu: &mut vmmate_x86::CpuState, _| {
        cpu.gpr[7] = good;
        true
    };
    for names in LEVERS {
        // (the oracle: the JIT without the switch, as in fault_in_callee)
        let off = levers(names);
        let mut emu = vmmate_x86::Emulator::with_config(Mode::Jit, off);
        let want = testkit::run_emulated_on_resuming(&mut emu, true, &case, Mode::Jit, off, fix)
            .expect("the JIT resumes without the switch");
        let cfg = inl(off);
        let mut emu = vmmate_x86::Emulator::with_config(Mode::Jit, cfg);
        let got = testkit::run_emulated_on_resuming(&mut emu, true, &case, Mode::Jit, cfg, fix)
            .expect("the JIT resumes");
        let d = testkit::diff(&want, &got, ARITH);
        assert!(d.is_empty(), "[{names}]:\n{d}");
    }
}

/// (k) The program rewrites its inlined callee and calls it again: the second call runs the
/// new code, with the switch as without it.
fn smc_callee(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let body = if bits32 {
        "call 5f; 5: pop %esi; call Lf; add %eax,%edx; movl $9,(Lf+1-5b)(%esi); call Lf; add %eax,%edx"
    } else {
        "call Lf; add %eax,%edx; movl $9,Lf+1(%rip); call Lf; add %eax,%edx"
    };
    let n = check("smc", body, "Lf: mov $1,%eax; ret", bits32, &LEVERS);
    assert!(n > 0, "smc bits32 {bits32}: no call site inlined");
}

#[test]
fn smc_callee_x64() {
    smc_callee(false);
}

#[test]
fn smc_callee_i386() {
    if testkit::skip_i386() {
        return;
    }
    smc_callee(true);
}

/// (s) x64: a callee reading the caller's flags, and the caller reading the callee's, under the
/// Windows x64 ABI rule (`x64_flags_calls` off) as with it on: the inlined code is exact.
#[test]
fn flags_across_inlined_call_abi_rule_x64() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = code(
        "cmp $1,%rdx; call Ld; setc %cl; adc $0,%rdx",
        "Ld: adc $0,%rsi; setbe %al; cmp $3,%rsi; ret",
        false,
    );
    for rflags in [0x202, 0x203] {
        let s = snap(false, rflags);
        let want = run(&code, false, Mode::Interp, Config::default(), s);
        for flags_calls in [true, false] {
            let cfg = Config {
                x64_flags_calls: flags_calls,
                ..inl(levers("call_cont"))
            };
            let s0 = jit::CALLINL_SITES.load(Relaxed);
            let got = run(&code, false, Mode::Jit, cfg, s);
            assert!(jit::CALLINL_SITES.load(Relaxed) > s0, "not inlined");
            let d = same(&want, &got);
            assert!(
                d.is_empty(),
                "x64_flags_calls {flags_calls} rflags {rflags:#x}:\n{d}"
            );
        }
    }
}

/// (o) B (not a leaf) calls C (a leaf) 1000 times: with the switch, B's call of C makes no
/// ring entry and C's RET pops none, so B's own return still hits the ring: the indirect stub
/// is entered no more often than without inlining and never once per round, and no guard
/// misses.
fn ring_stays_balanced(bits32: bool) {
    use jit::ic::STUB_PROBES;
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = code(
        "mov $1000,%ecx; 1: call Lb; dec %ecx; jnz 1b",
        "Lb: call Lc; test AX,AX; jz 2f; inc DX; 2: ret; Lc: lea 1(AX),AX; ret",
        bits32,
    );
    let s = snap(bits32, 0x202);
    let want = run(&code, bits32, Mode::Interp, Config::default(), s);
    for names in ["call_cont", "call_cont,dispatch2", "every,ic,dispatch2"] {
        let mut probes = [0; 2];
        for (k, on) in [false, true].into_iter().enumerate() {
            let base = Config {
                count_ind: true,
                ..levers(names)
            };
            let cfg = if on { inl(base) } else { base };
            let (p0, m0) = (STUB_PROBES.load(Relaxed), jit::CALLINL_MISSES.load(Relaxed));
            let got = run(&code, bits32, Mode::Jit, cfg, s);
            probes[k] = STUB_PROBES.load(Relaxed) - p0;
            assert_eq!(
                jit::CALLINL_MISSES.load(Relaxed),
                m0,
                "[{names}] guard misses"
            );
            let d = same(&want, &got);
            assert!(d.is_empty(), "[{names}] callinl {on}:\n{d}");
        }
        assert!(
            probes[1] <= probes[0] && probes[1] < 50,
            "[{names}] bits32 {bits32}: stub entries off {} on {}",
            probes[0],
            probes[1]
        );
    }
}

#[test]
fn ring_stays_balanced_x64() {
    ring_stays_balanced(false);
}

#[test]
fn ring_stays_balanced_i386() {
    if testkit::skip_i386() {
        return;
    }
    ring_stays_balanced(true);
}

/// A rewritten return address counts one guard miss per round (`Config::count_ind`).
#[test]
fn guard_misses_are_counted_x64() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = code(
        "mov $10,%ecx; 1: call Lm; 2: jmp 99f; 8: dec %ecx; jnz 1b",
        "Lm: mov (SP),AX; add $(8b-2b),AX; mov AX,(SP); ret",
        false,
    );
    let cfg = Config {
        count_ind: true,
        ..inl(levers("call_cont"))
    };
    let m0 = jit::CALLINL_MISSES.load(Relaxed);
    let got = run(&code, false, Mode::Jit, cfg, snap(false, 0x202));
    assert!(got.is_ok(), "{got:?}");
    assert_eq!(jit::CALLINL_MISSES.load(Relaxed) - m0, 10);
}

/// The first block of `src` (x64) as each config translates it.
fn words(src: &str, cfgs: &[Config]) -> Vec<Vec<u32>> {
    let code = testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble")
        .func("p")
        .to_vec();
    let mut jits: Vec<Jit> = cfgs.iter().map(|c| Jit::new(*c)).collect();
    let mut refs: Vec<&mut Jit> = jits.iter_mut().collect();
    jit::codegen_words(&mut refs, &code)
        .into_iter()
        .map(|w| w.expect("translates"))
        .collect()
}

/// (h) The switch changes no block without a direct call of a leaf: there the code is the
/// same word for word with it on as off.
#[test]
fn other_blocks_do_not_change() {
    let _g = testkit::lock();
    for names in ["", "call_cont", "every,ic,fault_flags,x87_t1,dispatch2"] {
        for src in [
            "add %rax,%rbx; sub $3,%rcx; jne 1f; nop; 1: nop",
            "1: dec %rcx; jnz 1b",
            "mov 8(%rsp),%rax; call *%rax; add %eax,%edx; ret",
            "call 2f; add %eax,%edx; ret; 2: test %eax,%eax; jz 3f; inc %eax; 3: ret",
            "call 2f; add %eax,%edx; ret; 2: pop %rax; jmp *%rax",
            "call 2f; 2: pop %rax; ret",
            "call 2f; add %eax,%edx; ret; 2: fld1; fstpl (%rbx); ret",
            "fld1; fstpl (%rbx); ret",
        ] {
            let w = words(src, &[levers(names), inl(levers(names))]);
            assert_eq!(w[0], w[1], "[{names}] {src}");
        }
    }
}

/// (h) An inlined call has no ring push and its RET no ring pop or host RET, and the block
/// with the callee inside is shorter than the caller's and the callee's blocks together.
#[test]
fn inlined_call_words() {
    let _g = testkit::lock();
    // stp x9, x10, [x24] (main's ring push); stp x9, x10, [x24, #-16]! (dispatch2's); ret x10
    const STP: u32 = 0xa900_2b09;
    const STP_D2: u32 = 0xa9bf_2b09;
    const RET_T1: u32 = 0xd65f_0140;
    let src = "call 2f; add %eax,%edx; jmp 3f; 2: lea 3(%rax),%eax; xor $5,%eax; ret; 3: jmp *%rcx";
    for names in ["call_cont", "call_cont,dispatch2"] {
        let w = words(src, &[levers(names), inl(levers(names))]);
        let (off, on) = (&w[0], &w[1]);
        assert!(off.contains(&STP) || off.contains(&STP_D2), "{off:08x?}");
        assert!(!on.contains(&STP) && !on.contains(&STP_D2), "{on:08x?}");
        assert!(!on.contains(&RET_T1), "{on:08x?}");
        let callee = words("lea 3(%rax),%eax; xor $5,%eax; ret", &[levers(names)]);
        assert!(
            on.len() < off.len() + callee[0].len(),
            "[{names}] on {} off {} + callee {}",
            on.len(),
            off.len(),
            callee[0].len()
        );
    }
}

/// The callee pre-scan reads guest code the block has not read. Code at the
/// start of a mapping of our own whose second 16 KiB is inaccessible; the CALL's callee lies
/// on the inaccessible part, ends right before it (code_avail < MAX_LEN at its RET) or runs
/// into it, or sits on a page the execute checks have not verified. Each case runs with the
/// switch off and on: the same exit and state, inlined only where the callee is all readable
/// and verified.
mod page_edges {
    use std::sync::atomic::Ordering::Relaxed;
    use vmmate_x86::jit::{self, Config, exec, fault};
    use vmmate_x86::testkit;
    use vmmate_x86::{CpuState, Emulator, Exit, Mode};

    const LEN: u64 = 0x4000;

    /// The mapping (`2 * LEN`, LEN-aligned, the second half inaccessible): its base.
    fn area() -> u64 {
        static A: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        *A.get_or_init(|| {
            // SAFETY: a fresh anonymous mapping of our own, kept for the process.
            let m = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    3 * LEN as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            assert_ne!(m, libc::MAP_FAILED);
            let base = (m as u64).next_multiple_of(LEN);
            // SAFETY: inside the mapping.
            let r = unsafe {
                libc::mprotect(
                    (base + LEN) as *mut libc::c_void,
                    LEN as usize,
                    libc::PROT_NONE,
                )
            };
            assert_eq!(r, 0);
            base
        })
    }

    /// At `base`: call `callee`; add $1,%ecx (the exit after it). `body` goes at `callee`
    /// (its bytes on the inaccessible half are not written). Returns the exit, rip, rax and
    /// rcx with the switch `on` or off, and the call sites inlined.
    fn go(callee: u64, body: &[u8], on: bool) -> ((Exit, u64, u64, u64), u64) {
        let base = area();
        let rel = (callee - (base + 5)) as u32;
        let mut caller = vec![0xe8];
        caller.extend_from_slice(&rel.to_le_bytes());
        caller.extend_from_slice(&[0x83, 0xc1, 0x01]);
        // SAFETY: the readable half of our mapping.
        unsafe {
            std::ptr::write_bytes(base as *mut u8, 0xcc, LEN as usize);
            std::ptr::copy_nonoverlapping(caller.as_ptr(), base as *mut u8, caller.len());
            let n = body.len().min((base + LEN).saturating_sub(callee) as usize);
            std::ptr::copy_nonoverlapping(body.as_ptr(), callee as *mut u8, n);
        }
        let cfg = Config {
            call_inline: on,
            ..Config::default()
        };
        let mut emu = Emulator::with_config(Mode::Jit, cfg);
        emu.add_exit(base + caller.len() as u64);
        let mut stack = vec![0u64; 512];
        let mut cpu = CpuState::new();
        cpu.rip = base;
        cpu.gpr[0] = 5;
        cpu.gpr[3] = 7;
        cpu.gpr[1] = 1;
        cpu.gpr[4] = stack.as_mut_ptr() as u64 + 256 * 8;
        cpu.set_rflags(0x202);
        let s0 = jit::CALLINL_SITES.load(Relaxed);
        // SAFETY: the code lies in our mapping; it touches only the stack above.
        let e = unsafe { emu.run(&mut cpu) };
        (
            (e, cpu.rip, cpu.gpr[0], cpu.gpr[1]),
            jit::CALLINL_SITES.load(Relaxed) - s0,
        )
    }

    /// lea (%rax,%rbx),%rax; ret
    const LEAF: [u8; 5] = [0x48, 0x8d, 0x04, 0x18, 0xc3];

    fn case(name: &str, callee: u64, inlined: bool) {
        let (off, n_off) = go(callee, &LEAF, false);
        let (on, n_on) = go(callee, &LEAF, true);
        assert_eq!(off, on, "{name}: switch on differs");
        assert_eq!(n_off, 0, "{name}");
        assert_eq!(n_on > 0, inlined, "{name}: {n_on} sites inlined");
    }

    #[test]
    fn callees_at_an_inaccessible_page() {
        fault::install_guest_faults();
        let _g = testkit::lock();
        let base = area();
        case("on the inaccessible page", base + LEN, false);
        case("its ret on the inaccessible page", base + LEN - 4, false);
        // (its RET is the last readable byte: code_avail gives 1 there)
        case("ending right before it", base + LEN - 5, true);
        let ((e, ..), _) = go(base + LEN - 5, &LEAF, true);
        assert_eq!(e, Exit::Boundary(base + 8));
    }

    #[test]
    fn a_callee_on_an_unverified_page() {
        fault::install_guest_faults();
        let _g = testkit::lock();
        let base = area();
        exec::test_set_enabled(true);
        exec::allow(base);
        // (a run verifies the callee's page when the CALL reaches it: forgotten before each)
        exec::forget(base + 0x2000, 0x1000);
        let unverified = !exec::verified(base + 0x2000);
        let (off, n_off) = go(base + 0x2000, &LEAF, false);
        exec::forget(base + 0x2000, 0x1000);
        let (on, n_on) = go(base + 0x2000, &LEAF, true);
        exec::allow(base + 0x2000);
        let (vf, n_vf) = go(base + 0x2000, &LEAF, true);
        exec::forget(base, LEN);
        exec::test_set_enabled(false);
        assert!(unverified);
        assert_eq!(off, on, "unverified: switch on differs");
        assert_eq!((n_off, n_on), (0, 0), "an unverified callee was inlined");
        assert_eq!(vf, on, "verified: switch on differs");
        assert!(n_vf > 0, "a verified callee was not inlined");
    }
}

/// CALLINL-U and CALLINL-X87: how a case is translated with a switch off and on, and
/// the counter of the call sites it inlined.
struct Arm {
    name: &'static str,
    off: fn(Config) -> Config,
    on: fn(Config) -> Config,
    sites: &'static std::sync::atomic::AtomicU64,
}

/// Function units (UNIT on) without and with CALLINL-U.
const UNIT: Arm = Arm {
    name: "unit",
    off: |c| Config {
        unit_cap: jit::UNIT_CAP_DEFAULT,
        ..c
    },
    on: |c| Config {
        unit_cap: jit::UNIT_CAP_DEFAULT,
        call_inline_unit: true,
        ..c
    },
    sites: &jit::CALLINL_UNIT_SITES,
};

/// ... with CALLINL-X87 too.
const UNIT_X87: Arm = Arm {
    name: "unit x87",
    off: |c| Config {
        unit_cap: jit::UNIT_CAP_DEFAULT,
        ..c
    },
    on: |c| Config {
        unit_cap: jit::UNIT_CAP_DEFAULT,
        call_inline_unit: true,
        call_inline_x87: true,
        ..c
    },
    sites: &jit::CALLINL_X87_SITES,
};

/// Tier-1 blocks without and with CALLINL and CALLINL-X87.
const BLOCK_X87: Arm = Arm {
    name: "block x87",
    off: |c| c,
    on: |c| Config {
        call_inline: true,
        call_inline_x87: true,
        ..c
    },
    sites: &jit::CALLINL_X87_SITES,
};

/// Units over the lever sets that make CALLs go on (call_cont), the engine's x87 runs among
/// them.
const LEVERS_U: [&str; 6] = [
    "call_cont",
    "call_cont,call_next,dispatch2",
    "every,ic,fault_flags,x87_t1",
    "every,ic,fault_flags,x87_t1,dispatch2,avxq",
    "every,ic,fault_flags,statemap,flags2,ywb,avxq",
    "every,ic,fault_flags,x87_t1,x87_f64,x87_range,x87_static",
];

/// [`check`] for an [`Arm`].
fn check_arm(name: &str, body: &str, funcs: &str, bits32: bool, sets: &[&str], arm: &Arm) -> u64 {
    let code = code(body, funcs, bits32);
    let mut sites = 0;
    for rflags in [0x202, 0x203] {
        let s = snap(bits32, rflags);
        let want = run(&code, bits32, Mode::Interp, Config::default(), s);
        for names in sets {
            for on in [false, true] {
                let cfg = if on {
                    (arm.on)(levers(names))
                } else {
                    (arm.off)(levers(names))
                };
                let s0 = arm.sites.load(Relaxed);
                let got = run(&code, bits32, Mode::Jit, cfg, s);
                let n = arm.sites.load(Relaxed) - s0;
                assert!(
                    on || n == 0,
                    "{name} [{}]: inlined with the switch off",
                    arm.name
                );
                sites += n;
                let d = same(&want, &got);
                assert!(
                    d.is_empty(),
                    "{name} [{names}] {} {on} bits32 {bits32} rflags {rflags:#x}:\n{d}",
                    arm.name
                );
            }
        }
    }
    sites
}

/// The cases of [`CASES`] a unit does not inline: the x87 ones start with an x87
/// instruction (no unit forms at their entry), "fall into"'s callee calls on.
const NOT_IN_UNITS: [&str; 3] = ["x87 miss", "x87 hit", "fall into"];

/// (a)-(u) in function units: every case matches the oracle with CALLINL-U off and on, and the
/// leaf cases inline at least one unit call site.
fn unit_cases(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for &(name, body, funcs, inlined) in CASES {
        let sites = check_arm(name, body, funcs, bits32, &LEVERS_U, &UNIT);
        if inlined && !NOT_IN_UNITS.contains(&name) {
            assert!(
                sites > 0,
                "{name} bits32 {bits32}: no unit call site inlined"
            );
        } else if !inlined {
            assert_eq!(
                sites, 0,
                "{name} bits32 {bits32}: a unit inlined a non-leaf"
            );
        }
    }
}

#[test]
fn unit_cases_match_the_interpreter_x64() {
    unit_cases(false);
}

#[test]
fn unit_cases_match_the_interpreter_i386() {
    if testkit::skip_i386() {
        return;
    }
    unit_cases(true);
}

/// x87 leaves (CALLINL-X87): (name, body, funcs, the caller holds no x87 code, so a unit forms
/// at its entry). BX holds singles 1.25, 2.25, ... (data()).
const X87_CASES: &[(&str, &str, &str, bool)] = &[
    (
        "fld fmul fstp leaf",
        "mov $5,%ecx; 1: call Lx; dec %ecx; jnz 1b; mov 0x40(BX),%eax",
        "Lx: flds (BX); fmuls 4(BX); fadds 0x40(BX); fstps 0x40(BX); ret",
        true,
    ),
    (
        "x87 leaf with ret imm16",
        "mov $3,%ecx; 1: push CX; call Lx; dec %ecx; jnz 1b",
        "Lx: fildl W(SP); fmuls 8(BX); fstpl 0x48(BX); ret $W",
        true,
    ),
    (
        "x87 leaf, guard misses",
        "mov $3,%ecx; 1: call Lm; 2: jmp 3f; 8: dec %ecx; jnz 1b; jmp 99f; 3: ud2",
        "Lm: flds (BX); fstps 0x50(BX); mov (SP),AX; add $(8b-2b),AX; mov AX,(SP); ret",
        true,
    ),
    (
        "zone open across the call",
        "fld1; fldpi; mov $3,%ecx; 1: fmul %st(1),%st(0); call Lx; fadd %st(1),%st(0); dec %ecx; jnz 1b; fstpl 0x60(BX); fstp %st(0)",
        "Lx: flds 4(BX); fmuls 8(BX); fstps 0x58(BX); ret",
        false,
    ),
    // (MXCSR put back at the end: under a directed RC the JIT's x87 code leaves MXCSR.PE set
    // where the interpreter does not, with the switches off too: a main deviation)
    (
        "directed rounding",
        "mov $2,%esi; fnstcw 0x70(BX); movw $0x0f7f,0x72(BX); fldcw 0x72(BX); 1: call Ld; dec %esi; jnz 1b; fldcw 0x70(BX); movl $0x1f80,0x88(BX); ldmxcsr 0x88(BX)",
        "Ld: flds (BX); fdivs 8(BX); fsts 0x74(BX); fmuls 0x74(BX); fstpl 0x78(BX); ret",
        false,
    ),
    (
        "unmasked precision",
        "mov $2,%esi; fnstcw 0x70(BX); movw $0x035f,0x72(BX); fldcw 0x72(BX); 1: call Le; dec %esi; jnz 1b; fldcw 0x70(BX)",
        "Le: flds (BX); fmuls 4(BX); fstpl 0x80(BX); ret",
        false,
    ),
];

fn x87_cases(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for &(name, body, funcs, unit) in X87_CASES {
        let b = check_arm(name, body, funcs, bits32, &LEVERS, &BLOCK_X87);
        assert!(
            b > 0,
            "{name} bits32 {bits32}: no x87 leaf inlined in a block"
        );
        let u = check_arm(name, body, funcs, bits32, &LEVERS_U, &UNIT_X87);
        if unit {
            assert!(
                u > 0,
                "{name} bits32 {bits32}: no x87 leaf inlined in a unit"
            );
        }
    }
    // (the x87 switch alone inlines nothing: it needs an inlining switch)
    let code = code(X87_CASES[0].1, X87_CASES[0].2, bits32);
    let s0 = jit::CALLINL_SITES.load(Relaxed);
    let cfg = Config {
        call_inline_x87: true,
        ..levers("call_cont")
    };
    let got = run(&code, bits32, Mode::Jit, cfg, snap(bits32, 0x202));
    assert!(got.is_ok(), "{got:?}");
    assert_eq!(jit::CALLINL_SITES.load(Relaxed), s0);
}

#[test]
fn x87_leaves_match_the_interpreter_x64() {
    x87_cases(false);
}

#[test]
fn x87_leaves_match_the_interpreter_i386() {
    if testkit::skip_i386() {
        return;
    }
    x87_cases(true);
}

/// (f) in units and for x87 leaves: a fault inside the inlined callee (an integer load, an x87
/// load) reports the callee's instruction and the stack with the return address pushed, as
/// with the switches off.
fn unit_fault_in_callee(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    for (body, funcs) in [
        (
            "mov $2,%ecx; 1: call Lz; dec %ecx; jnz 1b",
            "Lz: inc %esi; mov (DI),AX; ret",
        ),
        (
            "mov $2,%ecx; 1: call Lz; dec %ecx; jnz 1b",
            "Lz: inc %esi; flds 4(BX); fmuls (DI); fstps 8(BX); ret",
        ),
    ] {
        let code = code(body, funcs, bits32);
        let mut s = snap(bits32, 0x202);
        s.gpr[7] = guard(bits32) + 0x10;
        for arm in [&UNIT_X87, &BLOCK_X87] {
            let sets: &[&str] = if arm.name == "block x87" {
                &LEVERS
            } else {
                &LEVERS_U
            };
            for names in sets {
                let s0 = arm.sites.load(Relaxed) + jit::CALLINL_UNIT_SITES.load(Relaxed);
                let want = run(&code, bits32, Mode::Jit, (arm.off)(levers(names)), s);
                assert!(want.is_err(), "{want:?}");
                let s1 = arm.sites.load(Relaxed) + jit::CALLINL_UNIT_SITES.load(Relaxed);
                assert_eq!(s0, s1, "inlined with the switch off");
                let got = run(&code, bits32, Mode::Jit, (arm.on)(levers(names)), s);
                let d = same(&want, &got);
                assert!(
                    d.is_empty(),
                    "{funcs} [{names}] {} bits32 {bits32}:\n{d}",
                    arm.name
                );
            }
        }
    }
}

#[test]
fn unit_fault_in_callee_x64() {
    unit_fault_in_callee(false);
}

#[test]
fn unit_fault_in_callee_i386() {
    if testkit::skip_i386() {
        return;
    }
    unit_fault_in_callee(true);
}

/// (k) in units: the program rewrites its inlined callee and calls it again; the second call
/// runs the new code (the write drops the unit holding the old one), and a callee that spans a
/// page boundary is inlined and exact.
fn unit_smc_and_page_span(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let body = if bits32 {
        "mov $2,%ecx; call 5f; 5: pop %esi; 1: call Lf; add %eax,%edx; movl $9,(Lf+1-5b)(%esi); dec %ecx; jnz 1b"
    } else {
        "mov $2,%ecx; 1: call Lf; add %eax,%edx; movl $9,Lf+1(%rip); dec %ecx; jnz 1b"
    };
    let n = check_arm(
        "smc",
        body,
        "Lf: mov $1,%eax; ret",
        bits32,
        &LEVERS_U,
        &UNIT,
    );
    assert!(n > 0, "smc bits32 {bits32}: no unit call site inlined");
    let n = check_arm(
        "page span",
        "mov $4,%ecx; 1: call Lsp; dec %ecx; jnz 1b",
        ".p2align 12; .skip 4094; Lsp: lea 3(AX),AX; add $5,DX; ret",
        bits32,
        &LEVERS_U,
        &UNIT,
    );
    assert!(
        n > 0,
        "page span bits32 {bits32}: no unit call site inlined"
    );
}

#[test]
fn unit_smc_and_page_span_x64() {
    unit_smc_and_page_span(false);
}

#[test]
fn unit_smc_and_page_span_i386() {
    if testkit::skip_i386() {
        return;
    }
    unit_smc_and_page_span(true);
}

/// A unit's rewritten return address counts one unit guard miss per round, none in the
/// block counter.
#[test]
fn unit_guard_misses_are_counted_x64() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = code(
        "mov $10,%ecx; 1: call Lm; 2: jmp 99f; 8: dec %ecx; jnz 1b",
        "Lm: mov (SP),AX; add $(8b-2b),AX; mov AX,(SP); ret",
        false,
    );
    let cfg = Config {
        count_ind: true,
        ..(UNIT.on)(levers("call_cont"))
    };
    let (m0, b0) = (
        jit::CALLINL_UNIT_MISSES.load(Relaxed),
        jit::CALLINL_MISSES.load(Relaxed),
    );
    let got = run(&code, false, Mode::Jit, cfg, snap(false, 0x202));
    assert!(got.is_ok(), "{got:?}");
    assert_eq!(jit::CALLINL_UNIT_MISSES.load(Relaxed) - m0, 10);
    assert_eq!(jit::CALLINL_MISSES.load(Relaxed), b0);
}

/// (h) in units: a unit without a direct call of a leaf is the same word for word with
/// CALLINL-U (and CALLINL-X87) on as off; with a leaf call, the unit's code has no ring push
/// and no host RET, and is shorter than the unit without it plus the callee's block. Prints
/// the host words.
#[test]
fn unit_words() {
    let _g = testkit::lock();
    const STP: u32 = 0xa900_2b09;
    const STP_D2: u32 = 0xa9bf_2b09;
    const RET_T1: u32 = 0xd65f_0140;
    for names in ["call_cont", "every,ic,fault_flags,x87_t1,dispatch2"] {
        for src in [
            "1: add %rax,%rbx; sub $3,%rcx; jne 1b; ret",
            "1: mov 8(%rsp),%rax; call *%rax; dec %ecx; jnz 1b; ret",
            "1: call 2f; dec %ecx; jnz 1b; ret; 2: test %eax,%eax; jz 3f; inc %eax; 3: ret",
            "1: call 2f; dec %ecx; jnz 1b; ret; 2: pop %rax; jmp *%rax",
            // (a callee that is the unit's entry, or one of its own blocks: never inlined)
            "1: call 1b; dec %ecx; jnz 1b; ret",
            "1: call 2f; dec %ecx; jnz 1b; 2: ret",
        ] {
            let w = words(
                src,
                &[(UNIT.off)(levers(names)), (UNIT_X87.on)(levers(names))],
            );
            assert_eq!(w[0], w[1], "[{names}] {src}");
        }
        let leaf = "lea 3(%rax),%eax; xor $5,%eax; ret";
        let src = format!("1: call 2f; add %eax,%edx; dec %ecx; jnz 1b; jmp *%rcx; 2: {leaf}");
        let w = words(&src, &[(UNIT.off)(levers(names)), (UNIT.on)(levers(names))]);
        let (off, on) = (&w[0], &w[1]);
        let c = (UNIT.off)(levers(names));
        assert!(
            off.contains(&STP) || off.contains(&STP_D2),
            "[{names}] {} {} {}: {off:08x?}\non {on:08x?}",
            c.call_inline,
            c.call_inline_unit,
            c.unit_cap
        );
        assert!(!on.contains(&STP) && !on.contains(&STP_D2), "{on:08x?}");
        assert!(!on.contains(&RET_T1), "{on:08x?}");
        let callee = words(leaf, &[levers(names)]);
        eprintln!(
            "unit words [{names}]: caller unit {} + callee block {} -> with the leaf inlined {}",
            off.len(),
            callee[0].len(),
            on.len()
        );
        assert!(on.len() < off.len() + callee[0].len(), "[{names}]");
        // the guard leaves NZCV alone: EOR x9, x9, x16; CBNZ x9 to the miss, no
        // CMP x9, x16; in a unit and in a tier-1 block alike
        // (the trailing JMP *%rcx keeps its own CMP x9, x16 in the indirect cache probe, so the
        // inlined arm must add none)
        let block = words(
            &src,
            &[
                levers(names),
                Config {
                    call_inline: true,
                    ..levers(names)
                },
            ],
        );
        for (kind, w, base) in [("unit", on, off), ("block", &block[1], &block[0])] {
            // (EOR x9, x9, x16 with LSL or LSR #0: with the carrier forced, a unit's guard
            // takes the plain form)
            const EOR: u32 = 0xca10_0129;
            const CMP: u32 = 0xeb10_013f;
            let k = w.iter().position(|&x| x & 0xff3f_ffff == EOR);
            assert!(
                k.is_some_and(|k| w[k + 1] & 0xff00_001f == 0xb500_0009),
                "[{names}] {kind}: no EOR + CBNZ guard: {w:08x?}"
            );
            let cmps = |w: &[u32]| w.iter().filter(|&&x| x == CMP).count();
            assert_eq!(cmps(w), cmps(base), "[{names}] {kind}: {w:08x?}");
        }
    }
}

/// FLAGS-CONTRACT.md §7: units keep the lazy flag record at their internal joins.
/// Flags set before a join (in the caller on one arm, in an inlined callee on the other) are
/// read after it: the join (8 instructions, past tail_dup's 6, so it stays a join) must see the
/// record each arm left, with CALLINL-U as without it.
fn unit_record_at_joins(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let n = check_arm(
        "record at joins",
        "mov $5,%ecx; 1: cmp $3,%ecx; jb 2f; call Lf; jmp 3f; 2: call Lg; 3: setb %al; adc $0,DX; add $1,%esi; add $2,%esi; add $3,%esi; sub $1,%esi; dec %ecx; jnz 1b",
        "Lf: cmp $4,%ecx; ret; Lg: lea 1(AX),AX; ret",
        bits32,
        &LEVERS_U,
        &UNIT,
    );
    assert!(n > 0, "bits32 {bits32}: no unit call site inlined");
}

#[test]
fn unit_record_at_joins_x64() {
    unit_record_at_joins(false);
}

#[test]
fn unit_record_at_joins_i386() {
    if testkit::skip_i386() {
        return;
    }
    unit_record_at_joins(true);
}

/// tail_dup's copies of a block hold one CALL address and flags_rw tells
/// inlined sites by address, so every copy of a CALL is inlined or none is. The callee reads the
/// caller's CF (flags_cross: i386, x64 with x64_flags_calls); over a range of caps the room runs
/// out between two copies at some cap.
fn unit_tail_copies(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let body = "mov $3,%ecx; 1: test $1,%ecx; jz 2f; inc %ebx; jmp 3f; 2: dec %ebx; 3: stc; call Lf; dec %ecx; jnz 1b";
    let code = code(body, "Lf: adc $0,%eax; ret", bits32);
    for rflags in [0x202, 0x203] {
        let s = snap(bits32, rflags);
        let want = run(&code, bits32, Mode::Interp, Config::default(), s);
        for cap in 4..=40 {
            let cfg = Config {
                unit_cap: cap,
                call_inline_unit: true,
                x64_flags_calls: true,
                ..levers("call_cont")
            };
            let d = same(&want, &run(&code, bits32, Mode::Jit, cfg, s));
            assert!(
                d.is_empty(),
                "cap {cap} bits32 {bits32} rflags {rflags:#x}:\n{d}"
            );
        }
    }
}

#[test]
fn unit_tail_copies_inline_alike_x64() {
    unit_tail_copies(false);
}

#[test]
fn unit_tail_copies_inline_alike_i386() {
    if testkit::skip_i386() {
        return;
    }
    unit_tail_copies(true);
}
