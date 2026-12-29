//! DEFAULT-ON AUDIT: read-modify-writes whose operand crosses into an inaccessible
//! page or crosses a 16- or 64-byte line (LSE2's single-copy-atomicity granule, the cache line),
//! under the switches that change their code: RMWPEND (the flag record of a memory RMW kept
//! pending), NARROW (8/16-bit forms), FLAGSNZCV, SHLDFAST, the NZCV carrier and the shipping set
//! (tests/difforacle/allon.txt). Every ALU, unary, shift, rotate, bit, exchange and SHLD/SHRD
//! form of every size, plain and LOCKed where x86 allows it, at every byte offset round the
//! boundary, after a CMP whose flags it reads (ADC/SBB, RCL/RCR) or must leave as they were
//! (a fault). The state at the end or at the fault (RIP, registers, the flags x86 defines, the
//! 64 bytes before the boundary) equals the oracle's: the JIT's interpreter helper
//! (Config::interp_only), which takes page faults as the JIT does. x86 writes none of a faulting
//! operand and changes no flag.
//!
//! Its own test binary: the fault handler is process-wide.

#[path = "difforacle/allon.rs"]
mod allon;

use vmmate_x86::jit::{Config, fault, smc};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const CF: u64 = 1;
const PF: u64 = 4;
const AF: u64 = 0x10;
const ZF: u64 = 0x40;
const SF: u64 = 0x80;
const OF: u64 = 0x800;
const ALL: u64 = CF | PF | AF | ZF | SF | OF;

/// (form with {s} for the size suffix, {r} for RBX's register of that size, {m} for the operand;
/// the flags x86 defines after it; whether LOCK is allowed).
const FORMS: &[(&str, u64, bool)] = &[
    ("add{s} {r},{m}", ALL, true),
    ("sub{s} {r},{m}", ALL, true),
    ("adc{s} {r},{m}", ALL, true),
    ("sbb{s} {r},{m}", ALL, true),
    ("and{s} {r},{m}", ALL & !AF, true),
    ("or{s} {r},{m}", ALL & !AF, true),
    ("xor{s} {r},{m}", ALL & !AF, true),
    ("xchg{s} {r},{m}", ALL, false),
    ("xadd{s} {r},{m}", ALL, true),
    ("cmpxchg{s} {r},{m}", ALL, true),
    ("inc{s} {m}", ALL, true),
    ("dec{s} {m}", ALL, true),
    ("neg{s} {m}", ALL, true),
    ("not{s} {m}", ALL, true),
    ("add{s} $0x7f,{m}", ALL, true),
    ("shl{s} $1,{m}", ALL & !AF, false),
    ("shr{s} $3,{m}", CF | PF | ZF | SF, false),
    ("sar{s} %cl,{m}", CF | PF | ZF | SF, false),
    ("rol{s} $1,{m}", CF | OF, false),
    ("ror{s} $5,{m}", CF, false),
    ("rcl{s} $1,{m}", CF | OF, false),
    ("rcr{s} %cl,{m}", CF, false),
    ("bts{s} $5,{m}", CF, true),
    ("btc{s} $9,{m}", CF, true),
];
/// SHLD/SHRD (16, 32 and 64 bits): (form, flags defined).
const DOUBLE: &[(&str, u64)] = &[
    ("shld{s} $1,{r},{m}", ALL & !AF),
    ("shld{s} $7,{r},{m}", CF | PF | ZF | SF),
    ("shrd{s} %cl,{r},{m}", CF | PF | ZF | SF),
    ("shrd{s} $1,{r},{m}", ALL & !AF),
];

fn reg(size: u8) -> &'static str {
    match size {
        1 => "%bl",
        2 => "%bx",
        4 => "%ebx",
        _ => "%rbx",
    }
}

fn sfx(size: u8) -> &'static str {
    match size {
        1 => "b",
        2 => "w",
        4 => "l",
        _ => "q",
    }
}

/// Two host pages, the second inaccessible: the first page's address.
fn map_guarded() -> u64 {
    let ps = smc::page_size() as usize;
    // SAFETY: a fresh anonymous mapping of our own, kept for the process.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            2 * ps,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    // SAFETY: the second page of our mapping.
    let rc = unsafe { libc::mprotect((p as usize + ps) as *mut libc::c_void, ps, libc::PROT_NONE) };
    assert_eq!(rc, 0);
    p as u64
}

/// The 64 bytes before `at` (all accessible), as a pattern each run starts from.
fn fill(at: u64) {
    for i in 0..64u64 {
        // SAFETY: the accessible page's last 64 bytes (or a line inside it).
        unsafe { std::ptr::write_volatile((at - 64 + i) as *mut u8, (i * 37 + 11) as u8) };
    }
}

fn bytes(at: u64) -> Vec<u8> {
    // SAFETY: as fill.
    (0..64u64)
        .map(|i| unsafe { std::ptr::read_volatile((at - 64 + i) as *const u8) })
        .collect()
}

struct End {
    exit: Exit,
    rip: u64,
    gpr: [u64; 16],
    flags: u64,
    mem: Vec<u8>,
}

fn run(emu: &mut Emulator, code: u64, rdi: u64, boundary: u64) -> End {
    fill(boundary);
    let mut cpu = CpuState::new();
    cpu.rip = code;
    cpu.gpr[0] = 0x8000_0000_0000_00ff;
    cpu.gpr[1] = 0x23;
    cpu.gpr[2] = 0x7fff_ffff_ffff_ff00;
    cpu.gpr[3] = 0x0123_4567_89ab_cdef;
    cpu.gpr[7] = rdi;
    cpu.set_rflags(0x202);
    // SAFETY: the case's code; its only memory operand is RDI's, inside the guarded mapping.
    let exit = unsafe { emu.run(&mut cpu) };
    End {
        exit,
        rip: cpu.rip,
        gpr: cpu.gpr,
        flags: cpu.rflags(),
        mem: bytes(boundary),
    }
}

fn diff(a: &End, b: &End, defined: u64) -> Option<String> {
    let faulted = matches!(a.exit, Exit::Fault(_));
    let mask = if faulted { ALL } else { defined };
    let mut s = String::new();
    if a.exit != b.exit {
        s += &format!(" exit oracle {:x?} JIT {:x?};", a.exit, b.exit);
    }
    if a.rip != b.rip {
        s += &format!(" rip oracle {:#x} JIT {:#x};", a.rip, b.rip);
    }
    for r in 0..16 {
        if a.gpr[r] != b.gpr[r] {
            s += &format!(" r{r} oracle {:#x} JIT {:#x};", a.gpr[r], b.gpr[r]);
        }
    }
    if (a.flags ^ b.flags) & mask != 0 {
        s += &format!(
            " flags oracle {:#x} JIT {:#x} (mask {mask:#x});",
            a.flags & mask,
            b.flags & mask
        );
    }
    if a.mem != b.mem {
        s += &format!(" memory oracle {:02x?} JIT {:02x?};", a.mem, b.mem);
    }
    (!s.is_empty()).then_some(s)
}

fn levers(l: &str) -> Config {
    Config::default()
        .with_levers(l)
        .unwrap_or_else(|| panic!("unknown lever in {l}"))
}

#[test]
fn crossing_read_modify_writes_match_the_oracle() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let ps = smc::page_size();
    let page = map_guarded();
    let guard = page + ps;
    // (the 16- and 64-byte line crossings: inside the page, far from the guard)
    let lines = [page + 0x400, page + 0x810];
    let cfgs = [
        ("fault_flags+carrier", levers("fault_flags,nzcv_carrier")),
        (
            "rmw levers",
            levers(
                "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier,rmw_pend,narrow,flags_nzcv,shld_fast",
            ),
        ),
        ("allon", allon::config()),
    ];
    let oracle_cfg = Config {
        interp_only: true,
        ..Config::default()
    };
    let mut forms: Vec<(String, u64, u64)> = Vec::new();
    for &(f, defined, lockable) in FORMS {
        for size in [1u8, 2, 4, 8] {
            // (BTS and BTC have no byte form)
            if f.starts_with("bt") && size == 1 {
                continue;
            }
            let line = f
                .replace("{s}", sfx(size))
                .replace("{r}", reg(size))
                .replace("{m}", "(%rdi)");
            if lockable {
                forms.push((format!("lock {line}"), defined, size as u64));
            }
            forms.push((line, defined, size as u64));
        }
    }
    for &(f, defined) in DOUBLE {
        for size in [2u8, 4, 8] {
            let line = f
                .replace("{s}", sfx(size))
                .replace("{r}", reg(size))
                .replace("{m}", "(%rdi)");
            forms.push((line, defined, size as u64));
        }
    }
    let code_map = map_guarded();
    let mut bad = Vec::new();
    let mut n = 0;
    for &(ref form, defined, size) in &forms {
        // a CMP whose CF, OF and AF are set (and ZF, SF, PF clear) before the form
        let src = format!("_p:\ncmp %rdx,%rax\n{form}\nnop\n_e:\n");
        let obj = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble {form}: {e}"));
        let code = obj.func("p").to_vec();
        // SAFETY: the code mapping's first page, accessible.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), code_map as *mut u8, code.len()) };
        let end = code_map + code.len() as u64 - 1;
        let mut addrs: Vec<(u64, u64)> = (0..=size).map(|k| (guard - k, guard)).collect();
        for l in lines {
            for k in 1..size {
                addrs.push((l - k, l + 32));
                addrs.push((l + 16 - k, l + 32));
            }
        }
        let mut oracle = Emulator::with_config(Mode::Jit, oracle_cfg);
        oracle.add_exit(end);
        let mut emus: Vec<(&str, Emulator)> = cfgs
            .iter()
            .map(|(name, cfg)| {
                let mut e = Emulator::with_config(Mode::Jit, *cfg);
                e.add_exit(end);
                (*name, e)
            })
            .collect();
        for &(rdi, boundary) in &addrs {
            let want = run(&mut oracle, code_map, rdi, boundary);
            for (name, emu) in emus.iter_mut() {
                n += 1;
                let got = run(emu, code_map, rdi, boundary);
                if let Some(d) = diff(&want, &got, defined) {
                    bad.push(format!(
                        "{form} at boundary - {} under {name}:{d}",
                        boundary - rdi
                    ));
                }
            }
        }
    }
    eprintln!("{} forms, {n} runs, {} mismatches", forms.len(), bad.len());
    assert!(bad.is_empty(), "{} of {n}:\n{}", bad.len(), bad.join("\n"));
}
