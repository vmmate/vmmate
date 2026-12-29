//! OPT-X64 Item 2: CALLINL expansion for large AVX2 leaves.
//!
//! Covers:
//! - `CALL_INLINE_BIG` raised to cover 91-instruction and 134-instruction AVX2 direct-call
//!   leaves (word-count reduction, zero ring push / host RET).
//! - Exactness against the interpreter for a 134-inst big leaf: normal execution, faults at
//!   every memory access (loads, VINSERTI128 load, store) plus CALL push and RET pop, a guard
//!   miss (callee rewrites `[RSP]`), an SMC write to the callee after Wine's protection filter,
//!   and 1000-iteration ring balance.
//! - Twin calls to the same big leaf (two calls to a 91-instruction leaf, or two calls to a
//!   134-instruction leaf): both calls are inlined and the post-call epilogue fuses cleanly
//!   without de-inlining the second call.

use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{
    self, CALL_INLINE_BIG, CALLINL_BIG_SITES, CALLINL_MISSES, Config, fault, smc,
};
use vmmate_x86::testkit::{self, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const TABLE: usize = 0x9000;
const RBP: usize = 0x4000;
const DATA: usize = 0x10000;
const ACCESSES: usize = 7;
const FLAG: usize = 0x9100;

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    testkit::lock()
}

fn configs() -> Vec<(String, Config)> {
    let sets = [
        "callinl,callinl_big",
        "call_cont,dispatch2,callinl,callinl_big,callinl_tail",
        "every,ic,fault_flags,statemap,flags2,ywb,avxq,callinl,callinl_big,callinl_tail",
        "every,ic,fault_flags,statemap,flags2,ywb,flagx,nzcv_carrier,dispatch2,avxq,callinl,callinl_big,callinl_tail",
    ];
    sets.iter()
        .map(|l| {
            let c = Config::default()
                .with_levers(l)
                .unwrap_or_else(|| panic!("unknown lever in {l}"));
            ((*l).to_string(), c)
        })
        .collect()
}

/// Build an AVX2 leaf of exact guest instruction count `target_len` (RET included, >= 60).
/// First 14 instructions are 7 distinct memory accesses via `[rbp + TABLE + 8*k]`; remaining
/// instructions mix AVX2/integer ops like a 91-instruction or 134-instruction AVX2 leaf.
fn leaf_n(name: &str, target_len: usize, tail: &str) -> String {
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
    let body_cycle = [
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
        "vpblendw $0xaa,%ymm1,%ymm0,%ymm10",
        "vpxor %ymm10,%ymm8,%ymm10",
        "vpmaxsw %ymm6,%ymm4,%ymm14",
        "vpminsw %ymm6,%ymm4,%ymm15",
        "vpsubw %ymm15,%ymm14,%ymm14",
        "vpaddw %ymm14,%ymm10,%ymm12",
        "add %r8d,%r9d",
    ];
    let finish = [
        "vextracti128 $1,%ymm8,%xmm9",
        "vpaddd %xmm9,%xmm8,%xmm8",
        "vmovd %xmm8,%eax",
        "vpextrd $1,%xmm8,%r10d",
        "add %r10d,%eax",
        "vextracti128 $1,%ymm12,%xmm13",
        "vpaddw %xmm13,%xmm12,%xmm12",
        "vmovq %xmm12,%r11",
        "xor %r11,%r12",
    ];
    let tail_count = tail.split("; ").filter(|s| !s.is_empty()).count();
    let fixed = v.len() + finish.len() + tail_count + 1;
    assert!(target_len >= fixed, "target_len {target_len} < {fixed}");
    let pad = target_len - fixed;
    for k in 0..pad {
        v.push(body_cycle[k % body_cycle.len()].to_string());
    }
    v.extend(finish.iter().map(|s| (*s).to_string()));
    if !tail.is_empty() {
        v.push(tail.to_string());
    }
    v.push("ret".to_string());
    let n: usize = v.iter().map(|s| s.split("; ").count()).sum();
    assert_eq!(n, target_len, "leaf {name} len");
    format!("{name}: {}", v.join("; "))
}

const PLAIN: &str = "lea (%rax,%rax,2),%rax; shr $1,%eax";
const POP_AT: &str = "mov %rsp,%r15; mov 0x9038(%rbp),%rsp";
const REDIRECT: &str = "mov (%rsp),%rax; add $(8b-2b),%rax; mov %rax,(%rsp); inc %r13";

const CALLER_SINGLE: &str = "xor %edx,%edx; xor %r9d,%r9d; xor %r12d,%r12d; vmovdqu 0x40(%rbp),%ymm7; add $1,%r13; call Ls; add %eax,%edx; vpaddw %ymm7,%ymm4,%ymm7; vextracti128 $1,%ymm7,%xmm1; vmovq %xmm1,%rsi; add %rsi,%rdx; vmovdqu %ymm7,0x300(%rbp); pushf; pop %r14";

fn program(body: &str, funcs: &str) -> String {
    format!("{body}; jmp 99f; {funcs}; 99: nop")
}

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
    // SAFETY: testkit window code region under testkit::lock.
    let rc = unsafe { libc::mprotect(at as *mut libc::c_void, testkit::CODE_REGION, prot) };
    assert_eq!(rc, 0, "mprotect");
}

#[derive(Debug)]
struct End {
    cpu: CpuState,
    data: Vec<u8>,
    exit: Exit,
    top: Option<u64>,
}

fn load(code: &[u8], bad: Option<usize>) {
    let w = testkit::window();
    let data = data_of(&w, bad);
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: window mapped for process lifetime under testkit::lock.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
}

fn run_on(emu: &mut Emulator, len: usize, rsp: Option<u64>) -> End {
    let w = testkit::window();
    let end = w.code + len as u64;
    emu.add_exit(end);
    let mut cpu = Box::new(start(rsp));
    cpu.rip = w.code;
    // SAFETY: code, data and stack live in testkit window.
    let exit = unsafe { emu.run(&mut cpu) };
    assert!(
        !matches!(exit, Exit::Boundary(a) if a != end),
        "unexpected boundary: {exit:x?}"
    );
    let sp = cpu.gpr[4];
    let top = (matches!(exit, Exit::Fault(_)) && sp >= w.data && sp + 8 <= w.data + DATA as u64)
        // SAFETY: inside data region.
        .then(|| unsafe { (sp as *const u64).read_unaligned() });
    // SAFETY: data region mapped.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, DATA) }.to_vec();
    End {
        cpu: *cpu,
        data,
        exit,
        top,
    }
}

fn exec(code: &[u8], bad: Option<usize>, rsp: Option<u64>, mode: Mode, cfg: Config) -> End {
    load(code, bad);
    let _ro = (mode == Mode::Jit && !cfg.interp_only).then(|| ReadOnly::new(&testkit::window()));
    let mut emu = Emulator::with_config(mode, cfg);
    run_on(&mut emu, code.len(), rsp)
}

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
    if a.cpu.rflags() != b.cpu.rflags() {
        s += &format!(
            "  rflags: oracle {:#x} JIT {:#x}\n",
            a.cpu.rflags(),
            b.cpu.rflags()
        );
    }
    if let Some(k) = (0..a.data.len()).find(|&k| a.data[k] != b.data[k]) {
        s += &format!(
            "  data[{k:#x}]: oracle {:#04x} JIT {:#04x}\n",
            a.data[k], b.data[k]
        );
    }
    s
}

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
                out.push(format!("[{levers}] bad {bad:?} rsp {rsp:x?}\n{d}"));
            }
        }
    }
    (out, big)
}

/// Word-count test (fails on 633ae38900 where CALL_INLINE_BIG == 64):
/// Both 91-instruction and 134-instruction AVX2 leaves must inline with zero ring push and
/// zero host RET, shrinking total host words vs caller + callee.
#[test]
fn big_leaf_91_and_134_words_shrink_and_inline() {
    const STP: u32 = 0xa900_2b09;
    const STP_D2: u32 = 0xa9bf_2b09;
    const RET_T1: u32 = 0xd65f_0140;
    const {
        assert!(CALL_INLINE_BIG >= 134);
    }
    let _g = setup();
    let w = testkit::window();
    for leaf_len in [91usize, 134usize] {
        let progs = [
            program(CALLER_SINGLE, &leaf_n("Ls", leaf_len, PLAIN)),
            program(&leaf_n("Lw", leaf_len, PLAIN), ""),
        ];
        let codes = asm_all(&progs);
        for (levers, c) in configs() {
            // Enable BLOCKSIMD so the standalone 91/134-inst leaf translates whole (otherwise
            // `off` truncates the leaf at max_block_insts=64 while `on` inlines all 91/134 insts).
            let c = Config {
                max_block_insts_simd: jit::BLOCK_SIMD_DEFAULT,
                ..c
            };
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
                "leaf_{leaf_len} words [{levers}]: off caller {} + leaf {} = {}, on {}",
                caller.len(),
                callee.len(),
                caller.len() + callee.len(),
                on.len()
            );
            assert!(
                !on.contains(&STP) && !on.contains(&STP_D2) && !on.contains(&RET_T1),
                "leaf_{leaf_len} [{levers}] still contains ring push or host RET"
            );
            assert!(
                on.len() < caller.len() + callee.len(),
                "leaf_{leaf_len} [{levers}]: on {} >= off {}",
                on.len(),
                caller.len() + callee.len()
            );
        }
    }
}

/// 134-inst leaf exactness against the interpreter: normal run + fault at EVERY memory
/// access (7 accesses) + CALL push fault + RET pop fault.
#[test]
fn big_leaf_134_exact_and_faults_at_every_access() {
    let _g = setup();
    let p_plain = program(CALLER_SINGLE, &leaf_n("Ls", 134, PLAIN));
    let (bad, big) = compare(std::slice::from_ref(&p_plain), None, None);
    assert!(bad.is_empty(), "normal:\n{}", bad.join("\n"));
    for ((levers, _), n) in configs().iter().zip(&big) {
        assert!(*n > 0, "normal [{levers}]: 134-inst leaf not inlined");
    }
    // Fault at every memory access in the 134-inst leaf.
    for e in 0..ACCESSES {
        let (d, big) = compare(std::slice::from_ref(&p_plain), Some(e), None);
        assert!(d.is_empty(), "access {e}:\n{}", d.join("\n"));
        for ((levers, _), n) in configs().iter().zip(&big) {
            assert!(*n > 0, "access {e} [{levers}]: 134-inst leaf not inlined");
        }
    }
    // Fault at CALL's push (bad RSP).
    let (d, big) = compare(std::slice::from_ref(&p_plain), None, Some(0x10));
    assert!(d.is_empty(), "call push fault:\n{}", d.join("\n"));
    for ((levers, _), n) in configs().iter().zip(&big) {
        assert!(*n > 0, "call push [{levers}]: 134-inst leaf not inlined");
    }
    // Fault at RET's pop (table entry 7 bad).
    let p_pop = program(CALLER_SINGLE, &leaf_n("Ls", 134, POP_AT));
    let (d, big) = compare(&[p_pop], Some(ACCESSES), None);
    assert!(d.is_empty(), "ret pop fault:\n{}", d.join("\n"));
    for ((levers, _), n) in configs().iter().zip(&big) {
        assert!(*n > 0, "ret pop [{levers}]: 134-inst leaf not inlined");
    }
}

/// Guard miss on a 134-inst leaf (callee rewrites `[RSP]` to redirect return).
#[test]
fn big_leaf_134_guard_miss_exact() {
    let _g = setup();
    let caller = "xor %edx,%edx; xor %r9d,%r9d; xor %r12d,%r12d; vmovdqu 0x40(%rbp),%ymm7; call Ls; 2: add $1,%edx; jmp 9f; 8: add $77,%edx; 9: vmovdqu %ymm7,0x300(%rbp); pushf; pop %r14";
    let p = program(caller, &leaf_n("Ls", 134, REDIRECT));
    let (d, big) = compare(std::slice::from_ref(&p), None, None);
    assert!(d.is_empty(), "guard miss:\n{}", d.join("\n"));
    for ((levers, _), n) in configs().iter().zip(&big) {
        assert!(*n > 0, "guard miss [{levers}]: 134-inst leaf not inlined");
    }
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
            1,
            "[{levers}] guard miss must bump CALLINL_MISSES"
        );
    }
}

/// SMC write to a 134-inst big leaf after Wine's VirtualProtect filter drops the caller
/// and runs the patched callee.
#[test]
fn big_leaf_134_smc_write_after_protect_change() {
    let _g = setup();
    let w = testkit::window();
    // When FLAG != 0, the guest patches the first byte of the tail (`add $1,%eax` -> `add $9,%eax`)
    // via RIP-relative LEA into the 134-inst callee.
    let body = format!(
        "xor %edx,%edx; xor %r9d,%r9d; xor %r12d,%r12d; vmovdqu 0x40(%rbp),%ymm7; cmpl $0,{:#x}(%rbp); jz 1f; lea Lpatch(%rip),%rsi; movb $9,2(%rsi); 1: call Ls; add %eax,%edx; vmovdqu %ymm7,0x300(%rbp); pushf; pop %r14",
        FLAG
    );
    let p = program(
        &body,
        &leaf_n("Ls", 134, "Lpatch: add $1,%eax; shr $1,%eax"),
    );
    let code = asm_all(&[p]).remove(0);
    let write_flag = |val: u32| {
        // SAFETY: window data region under testkit::lock.
        let d = unsafe { std::slice::from_raw_parts_mut(w.data as *mut u8, DATA) };
        d[RBP + FLAG..RBP + FLAG + 4].copy_from_slice(&val.to_le_bytes());
    };
    for (levers, c) in configs() {
        load(&code, None);
        let mut iemu = Emulator::new(Mode::Interp);
        let want0 = run_on(&mut iemu, code.len(), None);
        write_flag(1);
        let want1 = run_on(&mut iemu, code.len(), None);
        write_flag(0);
        let want2 = run_on(&mut iemu, code.len(), None);

        load(&code, None);
        let b0 = CALLINL_BIG_SITES.load(Relaxed);
        let mut emu = Emulator::with_config(Mode::Jit, c);
        let got0 = {
            let _ro = ReadOnly::new(&w);
            let got0 = run_on(&mut emu, code.len(), None);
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
                let prot_rc =
                    // SAFETY: window code region.
                    unsafe { libc::mprotect(page as *mut libc::c_void, ps as usize, prot) };
                assert_eq!(prot_rc, 0);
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
            "[{levers}] 134-inst leaf not inlined"
        );
        write_flag(1);
        let got1 = run_on(&mut emu, code.len(), None);
        write_flag(0);
        let got2 = run_on(&mut emu, code.len(), None);
        drop(emu);
        protect(w.code, libc::PROT_READ | libc::PROT_WRITE);
        for (k, (a, b)) in [(&want0, &got0), (&want1, &got1), (&want2, &got2)]
            .into_iter()
            .enumerate()
        {
            let d = diff(a, b);
            assert!(d.is_empty(), "[{levers}] SMC run {k}:\n{d}");
        }
    }
}

/// Ring balance: a non-leaf calling a 134-inst big leaf 1000 times keeps zero guard misses
/// and low indirect stub probes.
#[test]
fn big_leaf_134_ring_stays_balanced() {
    use jit::ic::STUB_PROBES;
    let _g = setup();
    let p = program(
        "mov $1000,%ecx; 1: call Lb; dec %ecx; jnz 1b",
        &format!(
            "Lb: call Ls; test %eax,%eax; jz 2f; inc %rdx; 2: ret; {}",
            leaf_n("Ls", 134, PLAIN)
        ),
    );
    let (bad, big) = compare(std::slice::from_ref(&p), None, None);
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
    for ((levers, _), n) in configs().iter().zip(&big) {
        assert!(*n > 0, "ring [{levers}]: 134-inst leaf not inlined");
    }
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
        assert!(probes < 50, "[{levers}] stub probes {probes}");
    }
}

/// Twin calls to the same big leaf (two calls to a 91-instruction leaf, and two calls to a
/// 134-instruction leaf): both calls must be inlined (`CALLINL_BIG_SITES == 2`) with exact
/// results.
#[test]
fn twin_calls_to_same_big_leaf_both_inline() {
    let _g = setup();
    let caller = "xor %edx,%edx; xor %r9d,%r9d; xor %r12d,%r12d; vmovdqu 0x40(%rbp),%ymm7; call Ls; lea (%rdx,%rax,1),%rdx; lea 1(%r13),%r13; call Ls; add %eax,%edx; vpaddw %ymm7,%ymm4,%ymm7; vmovdqu %ymm7,0x300(%rbp); pushf; pop %r14";
    for leaf_len in [91usize, 134usize] {
        let p = program(caller, &leaf_n("Ls", leaf_len, PLAIN));
        let (bad, big) = compare(&[p], None, None);
        assert!(bad.is_empty(), "twin {leaf_len}:\n{}", bad.join("\n"));
        for ((levers, _), n) in configs().iter().zip(&big) {
            assert_eq!(
                *n, 2,
                "twin leaf_{leaf_len} [{levers}]: expected both calls inlined (got {n})"
            );
        }
    }
}

/// Post-`Inl::Ret` tail fusion (`Config::call_inline_tail`, caller -> 63-instruction AVX2 leaf
/// -> short AVX2 reduction epilogue ending in RET): with `call_inline_tail=false`, the block
/// splits right after `Inl::Ret` (no `ret x10` in block 1); with `call_inline_tail=true`, the
/// entire caller+leaf+epilogue fuses into ONE single block ending in `ret x10` with strictly
/// fewer words than the split blocks, and matches the interpreter (including a fault inside the
/// fused tail).
#[test]
fn post_inl_ret_tail_fuses_into_one_block_and_matches_interpreter() {
    const RET_T1: u32 = 0xd65f_0140;
    let _g = setup();
    let w = testkit::window();
    // Caller -> 63-inst leaf -> 12-inst AVX2 epilogue ending in RET.
    let callee = leaf_n("Ls", 63, PLAIN);
    let wrapper = "xor %edx,%edx; xor %r9d,%r9d; xor %r12d,%r12d; call Lfn; add %eax,%edx; jmp 99f";
    let lfn = "Lfn: vmovdqu 0x40(%rbp),%ymm7; add $1,%r13; call Ls; mov 0x9030(%rbp),%rsi; vmovdqu %ymm4,(%rsi); vextracti128 $1,%ymm7,%xmm1; vpaddw %xmm1,%xmm7,%xmm7; vpshufd $0x4e,%xmm7,%xmm2; vpaddw %xmm2,%xmm7,%xmm7; vmovd %xmm7,%ecx; add %ecx,%eax; vzeroupper; ret";
    let p = format!("{wrapper}; {lfn}; {callee}; 99: nop");
    let code = asm_all(&[p]).remove(0);

    // Find offset of `Lfn:` by assembling a two-symbol snippet for exact word-count comparison.
    let mut src = String::from("_p0:\n");
    src += &format!(
        "{}\n{}\n",
        lfn.replace("; ", "\n"),
        callee.replace("; ", "\n")
    );
    src += "_e:\n";
    let obj = testkit::assemble(&src).expect("assemble lfn");
    let lfn_code = obj.func("p0");
    // Locate the post-call tail address (instruction right after `call Ls`) using a separate label.
    let tail_src = format!(
        "_p0:\n{}\n{}\n_e:\n",
        lfn.replace("call Ls; ", "call Ls\n_tail:\n")
            .replace("; ", "\n"),
        callee.replace("; ", "\n")
    );
    let tobj = testkit::assemble(&tail_src).expect("assemble tail");
    let tail_off = tobj.sym("tail") - tobj.sym("p0");

    for base_levers in [
        "every,ic,fault_flags,statemap,flags2,ywb,avxq,callinl,callinl_big",
        "every,ic,fault_flags,statemap,flags2,ywb,flagx,nzcv_carrier,dispatch2,avxq,callinl,callinl_big",
    ] {
        let off_cfg = Config::default()
            .with_levers(base_levers)
            .expect("off levers");
        let on_cfg = Config {
            call_inline_tail: true,
            ..off_cfg
        };
        load(lfn_code, None);
        let _ro = ReadOnly::new(&w);
        let mut j_off = jit::Jit::new(off_cfg);
        let mut j_tail = jit::Jit::new(off_cfg);
        let mut j_on = jit::Jit::new(on_cfg);
        let w_off = jit::codegen_words_in_place(&mut [&mut j_off], w.code)
            .remove(0)
            .expect("off");
        let w_tail = jit::codegen_words_in_place(&mut [&mut j_tail], w.code + tail_off as u64)
            .remove(0)
            .expect("tail");
        let w_on = jit::codegen_words_in_place(&mut [&mut j_on], w.code)
            .remove(0)
            .expect("on");
        drop(_ro);

        assert!(
            !w_off.contains(&RET_T1),
            "[{base_levers}] with call_inline_tail=false block 1 should split before epilogue RET"
        );
        assert!(
            w_on.contains(&RET_T1),
            "[{base_levers}] with call_inline_tail=true block 1 must fuse epilogue through RET"
        );
        assert!(
            w_on.len() < w_off.len() + w_tail.len(),
            "[{base_levers}] fused {} must be < split {} + {} = {}",
            w_on.len(),
            w_off.len(),
            w_tail.len(),
            w_off.len() + w_tail.len()
        );
        eprintln!(
            "tail_fusion [{base_levers}]: split {} + {} = {}, fused {}",
            w_off.len(),
            w_tail.len(),
            w_off.len() + w_tail.len(),
            w_on.len()
        );

        // Exactness: normal execution + fault inside the fused tail (table entry 6 bad).
        for bad in [None, Some(6)] {
            let want = oracle(&code, bad, None);
            let got = exec(&code, bad, None, Mode::Jit, on_cfg);
            let d = diff(&want, &got);
            assert!(d.is_empty(), "[{base_levers}] bad={bad:?}:\n{d}");
        }
    }
}

/// CALLINL-U big leaf inside an x64 function unit (`unit_cap = 512, call_inline_unit = true,
/// call_inline_big = 136`): a multi-block loop calling a 91-inst AVX2 leaf inlines the big leaf
/// into the unit, records `CALLINL_BIG_SITES`, and matches the interpreter (normal + fault).
#[test]
fn unit_callinl_u_inlines_big_leaf_91_and_matches_interpreter() {
    let _g = setup();
    let caller = "xor %edx,%edx; xor %r9d,%r9d; xor %r12d,%r12d; mov $4,%ecx; 1: test $1,%ecx; jz 2f; add $3,%edx; jmp 3f; 2: add $5,%edx; 3: call Ls; add %eax,%edx; dec %ecx; jnz 1b; pushf; pop %r14";
    let p = program(caller, &leaf_n("Ls", 91, PLAIN));
    let code = asm_all(&[p]).remove(0);

    for base_levers in [
        "every,ic,fault_flags,statemap,flags2,ywb,avxq,call_cont,callinl,callinl_big,callinl_tail",
        "every,ic,fault_flags,statemap,flags2,ywb,flagx,nzcv_carrier,dispatch2,avxq,call_cont,callinl,callinl_big,callinl_tail",
    ] {
        let cfg = Config {
            unit_cap: 512,
            unit_heat: 0,
            call_inline_unit: true,
            ..Config::default().with_levers(base_levers).expect("levers")
        };
        for bad in [None, Some(3)] {
            let want = oracle(&code, bad, None);
            let b0 = CALLINL_BIG_SITES.load(Relaxed);
            let got = exec(&code, bad, None, Mode::Jit, cfg);
            assert!(
                CALLINL_BIG_SITES.load(Relaxed) > b0,
                "CALLINL-U [{base_levers}] bad={bad:?}: 91-inst leaf not inlined inside unit"
            );
            let d = diff(&want, &got);
            assert!(d.is_empty(), "CALLINL-U [{base_levers}] bad={bad:?}:\n{d}");
        }
    }
}
