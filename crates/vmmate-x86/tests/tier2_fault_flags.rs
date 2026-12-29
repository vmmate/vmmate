//! Tier 2 under Config::fault_flags (XPERF flips): a guest exception's context shows
//! the guest's flags at the fault (audit F3), in a tier-2 region as in tier 1. Before, the
//! switch refused tier 2 (jit::fault_flags_refusals), since a region's flag liveness counted
//! flag readers alone; now a region takes every fault site as a reader of every flag, as tier
//! 1 does, so a guest fault's deopt stub writes them. The i386 twin is in tests/tier2_i386.rs
//! (Linux: its window).

use vmmate_x86::jit::{Config, fault, tier2_log, tier2_stats};
use vmmate_x86::state::fault::WRITE;
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{Fault, Mode};

/// CF PF AF ZF SF OF.
const ARITH_FLAGS: u64 = 0x8d5;
const CF: u64 = 0x1;
const SF: u64 = 0x80;
/// Iterations, and the one whose pointer is address 8.
const ITERS: u64 = 300;
const BAD: u64 = 200;

/// A loop that loads through a table of pointers (at data + 0x1000, the entry at the
/// iteration): the entry of iteration BAD is address 8, so the load faults there, inside the
/// region once tier 2 has installed one. The CMP before the load computes 0 - RCX (CF and SF
/// set), flags the ADD at the load overwrites: dead to readers, live at the fault.
fn kernel() -> Vec<u8> {
    kernel_with("", "add (%rbp),%rsi", "")
}

/// [`kernel`] with `access` in place of its ADD through RBP, and `tail` after the loop's end
/// (a function the access calls), `pre` before the loop.
fn kernel_with(pre: &str, access: &str, tail: &str) -> Vec<u8> {
    let body = format!(
        "{pre}xor %edx,%edx; xor %esi,%esi; xor %r9d,%r9d; \
         1: mov 0x1000(%rbx,%rdx,8),%rbp; cmp %rcx,%r9; {access}; add $1,%rdx; \
         dec %rcx; jnz 1b; mov %rsi,0xf00(%rbx); xor %eax,%eax; {tail}"
    );
    let src = format!(".text\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn data(bad: bool) -> Vec<u8> {
    data_with(bad.then_some(8))
}

/// The table with entry BAD = `bad` when Some.
fn data_with(bad: Option<u64>) -> Vec<u8> {
    let w = testkit::window();
    let mut d = vec![0u8; 0x3000];
    for k in 0..ITERS {
        let p = if let Some(b) = bad.filter(|_| k == BAD) {
            b
        } else {
            w.data + 0x2000 + 8 * (k & 7)
        };
        let at = 0x1000 + 8 * k as usize;
        d[at..at + 8].copy_from_slice(&p.to_le_bytes());
    }
    for k in 0..8 {
        d[0x2000 + 8 * k..0x2008 + 8 * k].copy_from_slice(&(3 * k as u64 + 1).to_le_bytes());
    }
    d
}

fn case<'a>(code: &'a [u8], data: &'a [u8]) -> Case<'a> {
    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = ITERS;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    Case {
        name: "tier2_fault_flags",
        code,
        data,
        snap: s,
        flag_mask: ARITH_FLAGS,
    }
}

fn cfg(tier2: u32, fault_flags: bool) -> Config {
    Config {
        tier2,
        fault_flags,
        ..Config::default()
    }
}

/// The fault's state: RIP, the registers, the fault address and the arithmetic flags.
fn at_fault(cfg: Config) -> (u64, [u64; 16], u64, u64) {
    let code = kernel();
    let d = data(true);
    let r = testkit::run_emulated(&case(&code, &d), Mode::Jit, cfg);
    assert_eq!(r.err(), Some(Fault::PageFault), "{:#?}", tier2_log());
    let c = testkit::last_state();
    (c.rip, c.gpr, c.fault_addr, c.rflags() & ARITH_FLAGS)
}

/// A guest fault in a region with Config::fault_flags on: through its deopt stub, with tier
/// 1's state, the flags included (CF and SF of the dead CMP, which tier 1 under the switch
/// reports), at 1, 2 and 32 profiled iterations.
#[test]
fn x64_fault_in_region_has_tier1_flags() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let t1 = at_fault(cfg(0, true));
    assert_eq!(t1.2, 8, "fault address");
    assert_eq!(
        t1.3 & (CF | SF),
        CF | SF,
        "tier 1: the CMP's flags at the fault"
    );
    for n in [1, 2, 32] {
        let before = tier2_stats();
        let t2 = at_fault(cfg(n, true));
        let after = tier2_stats();
        assert!(
            after.regions > before.regions,
            "{n}: no region:\n{:#?}",
            tier2_log()
        );
        assert!(
            after.deopts > before.deopts,
            "{n}: the fault did not go through a deopt stub"
        );
        assert_eq!(t2.0, t1.0, "{n}: rip");
        assert_eq!(t2.1, t1.1, "{n}: registers");
        assert_eq!(t2.2, t1.2, "{n}: fault address");
        assert_eq!(t2.3, t1.3, "{n}: flags {:#x} vs tier 1's {:#x}", t2.3, t1.3);
    }
}

/// With no fault, tier 2 under Config::fault_flags ends as the interpreter does, a region
/// installed; and the killed switches: Config::fault_flags off keeps tier 2 as it was (a region,
/// the interpreter's end), tier 2 off installs none (except where the gate forces tier 2 on:
/// VMMATE_X86_TIER2_FORCE or the tier2 lever).
#[test]
fn x64_tier2_runs_under_fault_flags_and_its_kill_switches() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let code = kernel();
    let d = data(false);
    let want = testkit::run_emulated(&case(&code, &d), Mode::Interp, Config::default())
        .expect("interpreter");
    let forced = std::env::var_os("VMMATE_X86_TIER2_FORCE").is_some()
        || std::env::var("VMMATE_X86_LEVERS_FORCE")
            .is_ok_and(|v| v.split(',').any(|l| l.trim() == "tier2"));
    for (c, region) in [
        (cfg(32, true), true),
        (cfg(1, true), true),
        (cfg(32, false), true),
        (cfg(0, true), false),
        (cfg(0, false), false),
    ] {
        let before = tier2_stats().regions;
        let got = testkit::run_emulated(&case(&code, &d), Mode::Jit, c)
            .unwrap_or_else(|f| panic!("tier2 {} fault_flags {}: {f:?}", c.tier2, c.fault_flags));
        assert_eq!(
            got.0.gpr, want.0.gpr,
            "tier2 {} fault_flags {}: registers",
            c.tier2, c.fault_flags
        );
        assert_eq!(
            got.1, want.1,
            "tier2 {} fault_flags {}: data",
            c.tier2, c.fault_flags
        );
        assert_eq!(
            tier2_stats().regions > before,
            region || forced,
            "tier2 {} fault_flags {}: region installed\n{:#?}",
            c.tier2,
            c.fault_flags,
            tier2_log()
        );
    }
}

/// The fault kinds tier 1 and a region must agree on under Config::fault_flags (880 row 94 T4),
/// each at iteration BAD of [`kernel_with`]'s loop, the CMP's CF and SF (0 - RCX) live at the
/// fault unless the access's own instruction overwrote them first: a store fault in a
/// read-modify-write ADD (the page reads, the store faults: the ADDS has run, the context must
/// show the flags before it), an ADC whose carry an ADD just made (a carry in host C), a PUSH
/// and an indirect CALL whose memory operand faults (the context must show RSP and the stack
/// slot as before the instruction). Regions refuse a computed RSP ("RSP written"), so a PUSH or
/// CALL store into a bad stack cannot fault inside one: their store's address is the entry RSP
/// plus a constant, which the profile ran. Each fault's state is tier 1's at 1, 2 and 32
/// profiled iterations, with a region installed, and each goes through the region's deopt
/// stub (a node the region compiler left out, lower.rs deopt_prefix, would fault in tier 1).
#[test]
fn x64_fault_kinds_in_region_have_tier1_flags() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // a page that reads and does not write: the RMW's load succeeds, its store faults
    // SAFETY: a fresh anonymous mapping, unmapped below.
    let ro = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_READ,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    assert_ne!(ro, libc::MAP_FAILED);
    let ro = ro as u64;
    // (the call's targets: every table slot the good pointers name holds the function)
    let fill: String = (0..8)
        .map(|k| format!("mov %rax,{:#x}(%rbx); ", 0x2000 + 8 * k))
        .collect();
    let call_pre = format!("lea 3f(%rip),%rax; {fill}");
    let kinds: [(&str, &str, &str, &str, u64, u64); 4] = [
        ("rmw store", "", "add %rsi,(%rbp)", "", ro, ro),
        (
            "adc after add",
            "",
            "mov $-1,%r11; add %rcx,%r11; adc (%rbp),%rsi",
            "",
            8,
            8,
        ),
        ("push", "", "push (%rbp); pop %r11; add %r11,%rsi", "", 8, 8),
        (
            "call",
            &call_pre,
            "call *(%rbp)",
            "jmp 9f; 3: add $1,%rsi; ret; 9: nop",
            8,
            8,
        ),
    ];
    for (name, pre, access, tail, bad, addr) in kinds {
        let code = kernel_with(pre, access, tail);
        let d = data_with(Some(bad));
        let state = |c: Config| {
            let r = testkit::run_emulated(&case(&code, &d), Mode::Jit, c);
            assert_eq!(
                r.err(),
                Some(Fault::PageFault),
                "{name}: {:#?}",
                tier2_log()
            );
            let s = testkit::last_state();
            (s.rip, s.gpr, s.fault_addr, s.rflags() & ARITH_FLAGS)
        };
        let t1 = state(cfg(0, true));
        assert_eq!(t1.2, addr, "{name}: tier 1's fault address");
        for n in [1, 2, 32] {
            let before = tier2_stats();
            let t2 = state(cfg(n, true));
            let after = tier2_stats();
            assert!(
                after.regions > before.regions,
                "{name}, {n}: no region:\n{:#?}",
                tier2_log()
            );
            assert_eq!(
                t2,
                t1,
                "{name}, {n}: (rip, registers, fault address, flags) vs tier 1's\n{:#?}",
                tier2_log()
            );
            assert!(
                after.deopts > before.deopts,
                "{name}, {n}: the fault did not go through a deopt stub\n{:#?}",
                tier2_log()
            );
        }
    }
    // SAFETY: the mapping made above, which no emulator reads any more.
    unsafe { libc::munmap(ro as *mut libc::c_void, 0x4000) };
}

/// Locked read-modify-write forms of a dword at (%rbp).
const LOCKED: [&str; 4] = [
    "xchg %esi,(%rbp)",
    "lock add %esi,(%rbp)",
    "lock xadd %esi,(%rbp)",
    "lock cmpxchg %r9d,(%rbp)",
];

/// Two pages, the second with `prot`; the address of the second.
fn border(prot: i32) -> u64 {
    // SAFETY: a libc query, a fresh anonymous mapping and its own second page.
    unsafe {
        let ps = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let p = libc::mmap(
            std::ptr::null_mut(),
            2 * ps,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        );
        assert_ne!(p, libc::MAP_FAILED);
        let second = p.cast::<u8>().add(ps);
        assert_eq!(libc::mprotect(second.cast(), ps, prot), 0);
        second as u64
    }
}

/// A locked operation across a page border whose second page is unmapped or read-only (and one
/// across a 16-byte boundary with both sides unmapped) is a write fault at a byte it may not
/// write, with nothing written, in the interpreter steps that profile a loop too: there the
/// write probe's fault, which Apple Silicon reports as a read on an unmapped page, was a read
/// (comparison test, seed 40100005). The bad pointer comes at every iteration around the
/// profile's, so that some land in it.
#[test]
fn x64_locked_split_fault_in_profile_is_a_write() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let none = border(libc::PROT_NONE);
    let ro = border(libc::PROT_READ);
    for access in LOCKED {
        let code = kernel_with("", access, "");
        for (bad, at) in [(none - 2, none), (ro - 2, ro), (0xe, 0xe)] {
            for (n, ks) in [(2, 0..12), (32, 24..80)] {
                let mut profiled = 0;
                for k in ks {
                    let mut d = data(false);
                    let e = 0x1000 + 8 * k;
                    d[e..e + 8].copy_from_slice(&bad.to_le_bytes());
                    let run = |cfg| {
                        let r = testkit::run_emulated(&case(&code, &d), Mode::Jit, cfg);
                        assert_eq!(r.err(), Some(Fault::PageFault), "{access}");
                        let c = testkit::last_state();
                        (c.rip, c.gpr, c.fault_addr, c.fault_info)
                    };
                    let before = tier2_stats().profile_faults;
                    let t2 = run(cfg(n, true));
                    profiled += tier2_stats().profile_faults - before;
                    let what = format!("{access} at {bad:#x}, tier2 {n}, iteration {k}");
                    assert!((at..bad + 4).contains(&t2.2), "{what}: address {:#x}", t2.2);
                    assert_eq!(t2.3, WRITE, "{what}: info");
                    assert_eq!(t2, run(cfg(0, true)), "{what}: tier 1's state");
                }
                assert!(
                    profiled > 0,
                    "{access} at {bad:#x}, tier2 {n}: no profile faulted"
                );
            }
            if bad != at {
                // SAFETY: the first page's last two bytes, mapped and writable.
                let left = unsafe { ((at - 2) as *const u16).read_unaligned() };
                assert_eq!(left, 0, "{access} at {bad:#x}: written before the fault");
            }
        }
    }
}
