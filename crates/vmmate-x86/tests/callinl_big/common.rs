//! CALLINL's big leaves (`Config::call_inline_big`): a tier-1 block holds a leaf
//! callee longer than `Config::call_inline_max` (up to 64 guest instructions) when it lies in
//! read-only, never-written image code, with an inline budget of its own and at most
//! `INL_COPIES_MAX` live copies per callee. Every case runs in the oracle (the interpreter; for a
//! fault, the interpreter helper, which takes the host fault as generated code does) and in the
//! JIT under the including crate's `configs()`: CALLINL's lever sets here (tests/callinl_big),
//! the engine's own x64 Config in vmmate-xtajit's tests/callinl_engine.rs.
//! - x264's satd shape: a caller, then a 60-instruction AVX2 leaf (loads, a store, a
//!   VINSERTI128 load, VEXTRACTI128, PMOVMSKB): end states, every YMM bit and memory equal;
//! - a fault at each of the leaf's memory accesses, at the CALL's push and at the RET's pop: RIP,
//!   RSP, the pushed return address ([RSP], what an unwinder's leaf rule reads), every register
//!   and RFLAGS equal the oracle's;
//! - a leaf that rewrites its return address (the guard misses, the RET goes there);
//! - the callee's page made writable as Wine's protection hook does, then written by the guest:
//!   the write fault drops the caller and the new code runs;
//! - a non-leaf calling the big leaf 1000 times keeps the return ring balanced;
//! - the 17th caller of one leaf is not inlined, and dropped copies are counted out;
//! - a block of 63 instructions of its own still inlines the leaf after its CALL.
//!
//! x64 only. The code region is made read-only for each JIT run (image text) and writable again
//! after it.

use super::configs;
use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{self, CALLINL_BIG_SITES, CALLINL_MISSES, Config, fault, smc};
use vmmate_x86::testkit::{self, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// Where the pointer table the leaf's accesses go through is, from RBP.
const TABLE: usize = 0x9000;
/// RBP's offset in the data region.
const RBP: usize = 0x4000;
/// The data region's size.
const DATA: usize = 0x10000;
/// The leaf's memory accesses (table entries 0..ACCESSES); entry 7 is the RSP the pop-fault leaf
/// returns through.
const ACCESSES: usize = 7;
/// A word the write test's guest reads (0 unless the test sets it), from RBP.
const FLAG: usize = 0x9100;

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    testkit::lock()
}

/// x264's satd shape: 59 to 61 instructions, RET included. Each access loads its pointer from the
/// table first (entry k for access k), so a bad entry faults exactly that access. `tail` goes
/// before the RET.
fn leaf(name: &str, tail: &str) -> String {
    let mut v: Vec<String> = Vec::new();
    let acc = [
        "vmovdqu (%rax),%ymm0",
        "vmovdqu (%rax),%ymm1",
        "vmovq (%rax),%xmm2",
        "vinserti128 $1,(%rax),%ymm2,%ymm2",
        "vmovdqu (%rax),%ymm3",
        "vpaddw (%rax),%ymm3,%ymm3",
        "vmovdqu %ymm0,(%rax)",
    ];
    for (k, a) in acc.iter().enumerate() {
        v.push(format!("mov {:#x}(%rbp),%rax", TABLE + 8 * k));
        v.push((*a).to_string());
    }
    v.extend(
        [
            "vpsubw %ymm1,%ymm0,%ymm4",
            "vpaddw %ymm1,%ymm0,%ymm5",
            "vpsubw %ymm3,%ymm2,%ymm6",
            "vpaddw %ymm3,%ymm2,%ymm7",
            "vpabsw %ymm4,%ymm4",
            "vpabsw %ymm5,%ymm5",
            "vpabsw %ymm6,%ymm6",
            "vpabsw %ymm7,%ymm7",
            "vpaddw %ymm5,%ymm4,%ymm4",
            "vpaddw %ymm7,%ymm6,%ymm6",
            "vpunpcklwd %ymm6,%ymm4,%ymm8",
            "vpunpckhwd %ymm6,%ymm4,%ymm9",
            "vpmaddwd %ymm8,%ymm8,%ymm8",
            "vpmaddwd %ymm9,%ymm9,%ymm9",
            "vpaddd %ymm9,%ymm8,%ymm8",
            "vpshufd $0x4e,%ymm8,%ymm9",
            "vpaddd %ymm9,%ymm8,%ymm8",
            "vpshufd $0xb1,%ymm8,%ymm9",
            "vpaddd %ymm9,%ymm8,%ymm8",
            "vpblendw $0xaa,%ymm1,%ymm0,%ymm10",
            "vpxor %ymm10,%ymm8,%ymm10",
            "vpermq $0x1b,%ymm10,%ymm11",
            "vpsrlq $3,%ymm11,%ymm11",
            "vpsllq $1,%ymm10,%ymm12",
            "vpor %ymm12,%ymm11,%ymm11",
            "vpand %ymm11,%ymm8,%ymm12",
            "vpcmpeqw %ymm4,%ymm6,%ymm13",
            "vpmovmskb %ymm13,%r8d",
            "add %r8d,%r9d",
            "vpmaxsw %ymm6,%ymm4,%ymm14",
            "vpminsw %ymm6,%ymm4,%ymm15",
            "vpsubw %ymm15,%ymm14,%ymm14",
            "vpaddw %ymm14,%ymm12,%ymm12",
            "vextracti128 $1,%ymm8,%xmm9",
            "vpaddd %xmm9,%xmm8,%xmm8",
            "vmovd %xmm8,%eax",
            "vpextrd $1,%xmm8,%r10d",
            "add %r10d,%eax",
            "vextracti128 $1,%ymm12,%xmm13",
            "vpaddw %xmm13,%xmm12,%xmm12",
            "vmovq %xmm12,%r11",
            "xor %r11,%r12",
        ]
        .map(String::from),
    );
    v.push(tail.to_string());
    v.push("ret".to_string());
    let n: usize = v.iter().map(|s| s.split("; ").count()).sum();
    assert!((59..=61).contains(&n), "the leaf's length {n}");
    format!("{name}: {}", v.join("; "))
}

/// The usual leaf end: CF and the low result bits from the sum.
const PLAIN: &str = "lea (%rax,%rax,2),%rax; shr $1,%eax";
/// RSP from table entry 7 before the RET (the pop faults when it is bad).
const POP_AT: &str = "mov %rsp,%r15; mov 0x9038(%rbp),%rsp";
/// The return address moved to the caller's label 8 (the guard misses).
const REDIRECT: &str = "mov (%rsp),%rax; add $(8b-2b),%rax; mov %rax,(%rsp); inc %r13";

/// satd's caller: a straight-line block (no loop head, so no tier-1 region under the engine's
/// REGION) loading a YMM register the leaf reads after the CALL.
const CALLER: &str = "xor %edx,%edx; xor %r9d,%r9d; xor %r12d,%r12d; vmovdqu 0x40(%rbp),%ymm7; add $1,%r13; call Ls; add %eax,%edx; vpaddw %ymm7,%ymm4,%ymm7; vextracti128 $1,%ymm7,%xmm1; vmovq %xmm1,%rsi; add %rsi,%rdx; vmovdqu %ymm7,0x300(%rbp); pushf; pop %r14";

/// `body`, a jump past `funcs`, `funcs`, and the code's last instruction.
fn program(body: &str, funcs: &str) -> String {
    format!("{body}; jmp 99f; {funcs}; 99: nop")
}

/// Every program assembled in one clang run.
fn asm_all(progs: &[String]) -> Vec<Vec<u8>> {
    let mut src = String::new();
    for (n, p) in progs.iter().enumerate() {
        src += &format!("_p{n}:\n{}\n", p.replace("; ", "\n"));
    }
    src += "_e:\n";
    let o = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}"));
    (0..progs.len())
        .map(|n| o.func(&format!("p{n}")).to_vec())
        .collect()
}

/// RCX 5, RBX, RSI and RBP into the data region, RSP its top (or `rsp`), R8-R15 values whose
/// sums carry and change sign, YMM registers with a pattern in both halves.
fn start(rsp: Option<u64>) -> CpuState {
    let w = testkit::window();
    let mut c = CpuState::new();
    c.gpr[0] = 100;
    c.gpr[1] = 5;
    c.gpr[3] = w.data + 0x1000;
    c.gpr[4] = rsp.unwrap_or(w.data + 0x8000);
    c.gpr[5] = w.data + RBP as u64;
    c.gpr[6] = w.data + 0x2000;
    c.gpr[8..16].copy_from_slice(&[
        0x7fff_ffff_ffff_ffff,
        1,
        0x8000_0000,
        0xffff_ffff,
        u64::MAX,
        0x0123_4567_89ab_cdef,
        0xfedc_ba98_7654_3210,
        0x8000_0000_0000_0000,
    ]);
    for r in 0..16u64 {
        c.xmm[r as usize] = [0x0101_0101_0101_0101 * (r + 1), 0x7f80_0000_3f80_0000 ^ r];
        c.ymmh[r as usize] = [0x8000_7fff_0001_ffff ^ r, 0x1234_5678_9abc_def0 + r];
    }
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    c
}

/// The data region: a byte pattern, and at RBP + [`TABLE`] the leaf's pointers (32 bytes
/// apart, the store's at +0x800), entry `bad` (if any) 0x10 instead, which faults.
fn data_of(w: &Window, bad: Option<usize>) -> Vec<u8> {
    let mut d: Vec<u8> = (0..DATA as u32).map(|k| (k * 7 + 3) as u8).collect();
    for e in 0..=ACCESSES {
        let p = if bad == Some(e) {
            0x10
        } else if e == 6 {
            w.data + RBP as u64 + 0x800
        } else {
            w.data + RBP as u64 + 0x100 + 0x20 * e as u64
        };
        let at = RBP + TABLE + 8 * e;
        d[at..at + 8].copy_from_slice(&p.to_le_bytes());
    }
    d[RBP + FLAG..RBP + FLAG + 4].fill(0);
    d
}

/// The code region read-only (image text) while it lives, read/write again after.
struct ReadOnly(u64);

impl ReadOnly {
    fn new(w: &Window) -> ReadOnly {
        protect(w.code, libc::PROT_READ);
        ReadOnly(w.code)
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        protect(self.0, libc::PROT_READ | libc::PROT_WRITE);
    }
}

fn protect(at: u64, prot: i32) {
    // SAFETY: the window's code region, mapped for the life of the process; setup()'s lock makes
    // this test its only user.
    let rc = unsafe { libc::mprotect(at as *mut libc::c_void, testkit::CODE_REGION, prot) };
    assert_eq!(rc, 0, "mprotect");
}

#[derive(Debug)]
struct End {
    cpu: CpuState,
    data: Vec<u8>,
    exit: Exit,
    /// [RSP] at a fault (the pushed return address an unwinder's leaf rule reads).
    top: Option<u64>,
}

/// The window loaded with `code` and the data (`bad` entry faulting).
fn load(code: &[u8], bad: Option<usize>) {
    let w = testkit::window();
    let data = data_of(&w, bad);
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: the window is mapped read/write for the life of the process (the code region
    // writable outside ReadOnly), and setup()'s lock makes this test its only user.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
}

/// One run of the loaded code from its start in `emu`.
fn run_on(emu: &mut Emulator, len: usize, rsp: Option<u64>) -> End {
    let w = testkit::window();
    let end = w.code + len as u64;
    emu.add_exit(end);
    let mut cpu = Box::new(start(rsp));
    cpu.rip = w.code;
    // SAFETY: the code, data and stack live in the window (a bad pointer faults).
    let exit = unsafe { emu.run(&mut cpu) };
    assert!(
        !matches!(exit, Exit::Boundary(a) if a != end),
        "stopped at an unexpected boundary: {exit:x?}"
    );
    let sp = cpu.gpr[4];
    let top = (matches!(exit, Exit::Fault(_)) && sp >= w.data && sp + 8 <= w.data + DATA as u64)
        // SAFETY: inside the data region.
        .then(|| unsafe { (sp as *const u64).read_unaligned() });
    // SAFETY: the data region, read after the run.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, DATA) }.to_vec();
    End {
        cpu: *cpu,
        data,
        exit,
        top,
    }
}

/// `code` run once in a fresh emulator (the JIT's with the code region read-only).
fn exec(code: &[u8], bad: Option<usize>, rsp: Option<u64>, mode: Mode, cfg: Config) -> End {
    load(code, bad);
    let _ro = (mode == Mode::Jit && !cfg.interp_only).then(|| ReadOnly::new(&testkit::window()));
    let mut emu = Emulator::with_config(mode, cfg);
    run_on(&mut emu, code.len(), rsp)
}

/// The oracle: the interpreter, or for a fault the interpreter helper (which takes the host
/// fault as generated code does).
fn oracle(code: &[u8], bad: Option<usize>, rsp: Option<u64>) -> End {
    if bad.is_some() || rsp.is_some() {
        let cfg = Config {
            interp_only: true,
            ..Config::default()
        };
        exec(code, bad, rsp, Mode::Jit, cfg)
    } else {
        exec(code, bad, rsp, Mode::Interp, Config::default())
    }
}

/// What differs between the oracle's end a and the JIT's b (empty: nothing): every register,
/// all 256 bits of each YMM register, MXCSR, RFLAGS, memory, and at a fault RIP and [RSP].
fn diff(a: &End, b: &End) -> String {
    let mut s = String::new();
    if a.exit != b.exit {
        s += &format!("  exit: oracle {:x?} JIT {:x?}\n", a.exit, b.exit);
    }
    if a.cpu.rip != b.cpu.rip && matches!(a.exit, Exit::Fault(_)) {
        s += &format!("  rip: oracle {:#x} JIT {:#x}\n", a.cpu.rip, b.cpu.rip);
    }
    if a.top != b.top {
        s += &format!("  [rsp]: oracle {:x?} JIT {:x?}\n", a.top, b.top);
    }
    for r in 0..16 {
        if a.cpu.gpr[r] != b.cpu.gpr[r] {
            s += &format!(
                "  r{r}: oracle {:#x} JIT {:#x}\n",
                a.cpu.gpr[r], b.cpu.gpr[r]
            );
        }
        if a.cpu.xmm[r] != b.cpu.xmm[r] || a.cpu.ymmh[r] != b.cpu.ymmh[r] {
            s += &format!(
                "  ymm{r}: oracle {:x?}{:x?} JIT {:x?}{:x?}\n",
                a.cpu.ymmh[r], a.cpu.xmm[r], b.cpu.ymmh[r], b.cpu.xmm[r]
            );
        }
    }
    if a.cpu.mxcsr != b.cpu.mxcsr {
        s += &format!(
            "  mxcsr: oracle {:#x} JIT {:#x}\n",
            a.cpu.mxcsr, b.cpu.mxcsr
        );
    }
    let (fa, fb) = (a.cpu.rflags(), b.cpu.rflags());
    if fa != fb {
        s += &format!("  rflags: oracle {fa:#x} JIT {fb:#x}\n");
    }
    if let Some(k) = (0..a.data.len()).find(|&k| a.data[k] != b.data[k]) {
        s += &format!(
            "  data[{k:#x}]: oracle {:#04x} JIT {:#04x}\n",
            a.data[k], b.data[k]
        );
    }
    s
}

/// Each program against the oracle under every config (entry `bad` faulting, RSP `rsp`);
/// returns the differences and the big sites inlined per config.
fn compare(progs: &[String], bad: Option<usize>, rsp: Option<u64>) -> (Vec<String>, Vec<u64>) {
    let cfgs = configs();
    let mut out = Vec::new();
    let mut big = vec![0; cfgs.len()];
    for (prog, code) in progs.iter().zip(asm_all(progs)) {
        let i = oracle(&code, bad, rsp);
        if bad.is_some() || rsp.is_some() {
            assert!(matches!(i.exit, Exit::Fault(_)), "{prog}: {:?}", i.exit);
        }
        for (k, (levers, c)) in cfgs.iter().enumerate() {
            // (RFLAGS at a fault is exact under Config::fault_flags only: without it, the JIT's
            // without inlining is the oracle's)
            let want = if matches!(i.exit, Exit::Fault(_)) && !c.fault_flags {
                let plain = Config {
                    call_inline: false,
                    ..*c
                };
                let mut cpu = i.cpu.clone();
                cpu.set_rflags(exec(&code, bad, rsp, Mode::Jit, plain).cpu.rflags());
                End {
                    cpu,
                    data: i.data.clone(),
                    exit: i.exit,
                    top: i.top,
                }
            } else {
                End {
                    cpu: i.cpu.clone(),
                    data: i.data.clone(),
                    exit: i.exit,
                    top: i.top,
                }
            };
            let b0 = CALLINL_BIG_SITES.load(Relaxed);
            let j = exec(&code, bad, rsp, Mode::Jit, *c);
            big[k] += CALLINL_BIG_SITES.load(Relaxed) - b0;
            let d = diff(&want, &j);
            if !d.is_empty() {
                out.push(format!("{prog}\n[{levers}] bad {bad:?} rsp {rsp:x?}\n{d}"));
            }
        }
    }
    (out, big)
}

fn assert_inlined(big: &[u64], what: &str) {
    for ((levers, _), n) in configs().iter().zip(big) {
        assert!(*n > 0, "{what} [{levers}]: no big leaf inlined");
    }
}

fn satd() -> String {
    program(CALLER, &leaf("Ls", PLAIN))
}

#[test]
fn satd_matches_the_interpreter() {
    let _g = setup();
    // (and the leaf in a loop, CF from the leaf read by the caller)
    let looped = program(
        "mov $3,%ecx; xor %edx,%edx; 1: vmovdqu 0x40(%rbp),%ymm7; call Lt; adc %eax,%edx; vpaddw %ymm7,%ymm4,%ymm7; dec %ecx; jnz 1b; vmovdqu %ymm7,0x300(%rbp); pushf; pop %r14",
        &leaf("Lt", PLAIN),
    );
    let (bad, big) = compare(&[satd(), looped], None, None);
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
    assert_inlined(&big, "satd");
}

/// A fault at each of the leaf's memory accesses (6 loads, VINSERTI128's among them, and a
/// store).
#[test]
fn a_fault_at_each_access() {
    let _g = setup();
    let mut bad = Vec::new();
    for e in 0..ACCESSES {
        let (d, big) = compare(&[satd()], Some(e), None);
        bad.extend(d);
        assert_inlined(&big, &format!("access {e}"));
    }
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
}

/// A fault at the CALL's push (the stack unmapped) and at the RET's pop (RSP moved to an
/// unmapped address).
#[test]
fn a_fault_at_the_push_and_at_the_pop() {
    let _g = setup();
    let (mut bad, _) = compare(&[satd()], None, Some(0x1008));
    let (d, big) = compare(
        &[program(CALLER, &leaf("Ls", POP_AT))],
        Some(ACCESSES),
        None,
    );
    bad.extend(d);
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
    assert_inlined(&big, "pop fault");
}

/// The leaf moves its return address: the guard misses and the RET goes where the address
/// says, once per call (`Config::count_ind`).
#[test]
fn a_rewritten_return_address_misses_the_guard() {
    let _g = setup();
    // (four sites of the same shape, none a loop head, so the leaf's 8b-2b fits each)
    let p = program(
        &["xor %edx,%edx"]
            .into_iter()
            .chain(["call Lr; 2: add $1000,%rdx; jmp 99f; 8: add %eax,%edx"; 4])
            .collect::<Vec<_>>()
            .join("; "),
        &leaf("Lr", REDIRECT),
    );
    let (bad, big) = compare(std::slice::from_ref(&p), None, None);
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
    assert_inlined(&big, "rewritten return");
    let code = asm_all(&[p]).remove(0);
    for (levers, c) in configs() {
        let cfg = Config {
            count_ind: true,
            ..c
        };
        let m0 = CALLINL_MISSES.load(Relaxed);
        let j = exec(&code, None, None, Mode::Jit, cfg);
        assert!(
            matches!(j.exit, Exit::Boundary(_)),
            "[{levers}] {:?}",
            j.exit
        );
        assert_eq!(
            CALLINL_MISSES.load(Relaxed) - m0,
            4,
            "[{levers}] guard misses"
        );
    }
}

/// The callee's page made writable as Wine's protection hook does (the filter keeps it
/// write-protected and tracked), then written by the guest: the write fault drops the caller
/// holding the copy, and the next call runs the new code (as in the oracle). The leaf's first
/// instruction loads its pointer through a displacement the store rewrites.
#[test]
fn a_write_to_the_callee_drops_the_caller() {
    let _g = setup();
    let leaf = leaf("Ls", PLAIN);
    let src = program(
        "xor %edx,%edx; xor %r9d,%r9d; call Ls; add %eax,%edx; vmovdqu %ymm4,0x300(%rbp); cmpl $0,0x9100(%rbp); je 1f; movb $0x08,Ls+3(%rip); call Ls; add %eax,%edx; 1: pushf; pop %r14",
        &leaf,
    );
    let code = asm_all(&[src]).remove(0);
    let w = testkit::window();
    // the guest's write: table entry 0's displacement (0x9000) becomes 0x9008 (entry 1)
    let on = |d: &mut [u8]| d[RBP + FLAG] = 1;
    let off = |d: &mut [u8]| d[RBP + FLAG] = 0;
    for (levers, c) in configs() {
        // the oracle: first run (no write), then the run that writes
        load(&code, None);
        let mut emu = Emulator::with_config(Mode::Interp, Config::default());
        let want0 = run_on(&mut emu, code.len(), None);
        write_data(&on);
        let want1 = run_on(&mut emu, code.len(), None);
        write_data(&off);
        let want2 = run_on(&mut emu, code.len(), None);
        load(&code, None);
        let b0 = CALLINL_BIG_SITES.load(Relaxed);
        let mut emu = Emulator::with_config(Mode::Jit, c);
        let got0 = {
            let _ro = ReadOnly::new(&w);
            let got0 = run_on(&mut emu, code.len(), None);
            // Wine's VirtualProtect(PAGE_EXECUTE_READWRITE) through the engine's filter
            let ps = smc::page_size();
            let (lo, end) = (w.code, w.code + testkit::CODE_REGION as u64);
            let f = smc::host_filter_begin(lo, end);
            let mut page = lo;
            while page < end {
                let prot = if f == smc::FILTER_PAGES {
                    smc::host_filter_page(page, libc::PROT_READ | libc::PROT_WRITE)
                } else {
                    libc::PROT_READ | libc::PROT_WRITE
                };
                // SAFETY: the window's code region (as Wine's mprotect_range).
                let rc = unsafe { libc::mprotect(page as *mut libc::c_void, ps as usize, prot) };
                assert_eq!(rc, 0);
                page += ps;
            }
            if f != smc::FILTER_OFF {
                smc::host_filter_end();
            }
            if smc::host_writable(lo, end) {
                emu.invalidate(lo, end - lo);
            }
            std::mem::forget(_ro);
            got0
        };
        assert!(
            CALLINL_BIG_SITES.load(Relaxed) > b0,
            "[{levers}] no big leaf inlined"
        );
        write_data(&on);
        let got1 = run_on(&mut emu, code.len(), None);
        // (the first block, which held the old copy, runs the new code too)
        write_data(&off);
        let got2 = run_on(&mut emu, code.len(), None);
        drop(emu);
        protect(w.code, libc::PROT_READ | libc::PROT_WRITE);
        for (k, (a, b)) in [(&want0, &got0), (&want1, &got1), (&want2, &got2)]
            .into_iter()
            .enumerate()
        {
            let d = diff(a, b);
            assert!(d.is_empty(), "[{levers}] run {k}:\n{d}");
        }
    }
}

fn write_data(f: &impl Fn(&mut [u8])) {
    let w = testkit::window();
    // SAFETY: the data region, mapped read/write for the life of the process.
    let d = unsafe { std::slice::from_raw_parts_mut(w.data as *mut u8, DATA) };
    f(d);
}

/// A non-leaf calling the big leaf, 1000 times: its own return still hits the ring (the
/// indirect stub is entered rarely, never once per round) and no guard misses.
#[test]
fn the_ring_stays_balanced() {
    use jit::ic::STUB_PROBES;
    let _g = setup();
    let p = program(
        "mov $1000,%ecx; 1: call Lb; dec %ecx; jnz 1b",
        &format!(
            "Lb: call Ls; test %eax,%eax; jz 2f; inc %rdx; 2: ret; {}",
            leaf("Ls", PLAIN)
        ),
    );
    let (bad, big) = compare(std::slice::from_ref(&p), None, None);
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
    assert_inlined(&big, "ring");
    let code = asm_all(&[p]).remove(0);
    for (levers, c) in configs() {
        let cfg = Config {
            count_ind: true,
            ..c
        };
        let (p0, m0) = (STUB_PROBES.load(Relaxed), CALLINL_MISSES.load(Relaxed));
        let j = exec(&code, None, None, Mode::Jit, cfg);
        assert!(
            matches!(j.exit, Exit::Boundary(_)),
            "[{levers}] {:?}",
            j.exit
        );
        assert_eq!(CALLINL_MISSES.load(Relaxed), m0, "[{levers}] guard misses");
        let probes = STUB_PROBES.load(Relaxed) - p0;
        assert!(probes < 50, "[{levers}] stub entries {probes}");
    }
}

/// 17 blocks call the same big leaf: 16 hold a copy, the 17th calls it. Dropped, the copies are
/// counted out, and the blocks translated again hold 16 again.
#[test]
fn copies_per_leaf_are_capped() {
    let _g = setup();
    let mut body = String::from("xor %edx,%edx; xor %ecx,%ecx");
    for _ in 0..17 {
        body += "; call Ls; add %eax,%edx; test %ecx,%ecx; jnz 99f";
    }
    let p = program(&body, &leaf("Ls", PLAIN));
    let (bad, _) = compare(std::slice::from_ref(&p), None, None);
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
    let code = asm_all(&[p]).remove(0);
    let w = testkit::window();
    for (levers, c) in configs() {
        load(&code, None);
        let _ro = ReadOnly::new(&w);
        let mut emu = Emulator::with_config(Mode::Jit, c);
        for round in 0..2 {
            let b0 = CALLINL_BIG_SITES.load(Relaxed);
            let j = run_on(&mut emu, code.len(), None);
            assert!(
                matches!(j.exit, Exit::Boundary(_)),
                "[{levers}] {:?}",
                j.exit
            );
            assert_eq!(
                CALLINL_BIG_SITES.load(Relaxed) - b0,
                u64::from(jit::INL_COPIES_MAX),
                "[{levers}] round {round}: big sites"
            );
            emu.invalidate(w.code, testkit::CODE_REGION as u64);
        }
    }
}

/// A flush of the code drops its blocks and leaves the page's slot untracked: the first
/// translation after it inlines the big leaf again (a FALLSB superblock holding
/// every call site of copies_per_leaf_are_capped refused them all).
#[test]
fn a_big_leaf_is_inlined_again_after_a_flush() {
    let _g = setup();
    let p = program("xor %edx,%edx; call Ls; add %eax,%edx", &leaf("Ls", PLAIN));
    let code = asm_all(&[p]).remove(0);
    let w = testkit::window();
    for (levers, c) in configs() {
        load(&code, None);
        let _ro = ReadOnly::new(&w);
        let mut emu = Emulator::with_config(Mode::Jit, c);
        for round in 0..3 {
            let b0 = CALLINL_BIG_SITES.load(Relaxed);
            let j = run_on(&mut emu, code.len(), None);
            assert!(
                matches!(j.exit, Exit::Boundary(_)),
                "[{levers}] {:?}",
                j.exit
            );
            assert_eq!(
                CALLINL_BIG_SITES.load(Relaxed) - b0,
                1,
                "[{levers}] round {round}: big sites"
            );
            emu.invalidate(w.code, testkit::CODE_REGION as u64);
        }
    }
}

/// satd's call site in host words: the caller's block and the leaf's with the switch off, and
/// the caller's block holding the leaf with it on (no BL, no ring push or pop, no host RET).
#[test]
fn satd_call_site_words() {
    // stp x9, x10, [x24] (main's ring push); stp x9, x10, [x24, #-16]! (dispatch2's); ret x10
    const STP: u32 = 0xa900_2b09;
    const STP_D2: u32 = 0xa9bf_2b09;
    const RET_T1: u32 = 0xd65f_0140;
    let _g = setup();
    let w = testkit::window();
    let progs = [satd(), program(&leaf("Lw", PLAIN), "")];
    let codes = asm_all(&progs);
    for (levers, c) in configs() {
        let off = Config {
            call_inline: false,
            ..c
        };
        let mut words = Vec::new();
        for (code, cfgs) in [(&codes[0], vec![off, c]), (&codes[1], vec![off])] {
            load(code, None);
            let _ro = ReadOnly::new(&w);
            let mut jits: Vec<jit::Jit> = cfgs.iter().map(|c| jit::Jit::new(*c)).collect();
            let mut refs: Vec<&mut jit::Jit> = jits.iter_mut().collect();
            for x in jit::codegen_words_in_place(&mut refs, w.code) {
                words.push(x.expect("translates"));
            }
        }
        let (caller, on, callee) = (&words[0], &words[1], &words[2]);
        eprintln!(
            "satd words [{levers}]: off caller {} + leaf {} = {}, on {}",
            caller.len(),
            callee.len(),
            caller.len() + callee.len(),
            on.len()
        );
        assert!(!on.contains(&STP) && !on.contains(&STP_D2) && !on.contains(&RET_T1));
        assert!(on.len() < caller.len() + callee.len(), "[{levers}]");
    }
}

/// A block of 63 instructions of its own then the CALL: the leaf's budget is its own, so the
/// 60 instructions go in after the block's 64th.
#[test]
fn the_leaf_budget_is_its_own() {
    let _g = setup();
    let mut body = String::from("xor %edx,%edx");
    for k in 0..62 {
        body += &format!("; lea {}(%rdx),%rdx", k + 1);
    }
    body += "; call Ls; add %eax,%edx; vmovdqu %ymm4,0x300(%rbp)";
    let (bad, big) = compare(&[program(&body, &leaf("Ls", PLAIN))], None, None);
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
    assert_inlined(&big, "budget");
}
