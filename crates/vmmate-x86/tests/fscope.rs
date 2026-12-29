//! I386-FSCOPE (`Config::fscope`): under FLAGS2 a pending flag
//! record crosses the inlined CALLs and RETs of a translation (CALLINL in tier-1 blocks,
//! CALLINL-U in function units) and the push of a direct CALL whose callee writes every flag
//! before it reads one, instead of being written before each of them.
//!
//! Every case runs in the interpreter (the oracle) and in the JIT under FLAGS2 with the switch
//! off and on, in blocks and in units, with and without NZCV-CARRIER:
//! - end states equal: the caller's code after an inlined CALL reads the flags of a producer
//!   before the CALL (pending across CALL and RET), the callee's flags (a compare
//!   helper), and the flags of a guard miss (a callee that returns elsewhere writes the
//!   record on the miss path only);
//! - with a fault injected mid-unit (an access through RDI = 0x10 inside the inlined callee,
//!   or the CALL's push with ESP at 0x10) after a producer whose record was not written, the
//!   state at the fault equals the interpreter helper's, flags included (the state map);
//! - fewer host bytes with the switch on for the shapes it serves.
//!
//! x64 cases run on macOS and Linux; the i386 ones need the i386 window (testkit::window32),
//! which only the entitled runner has on macOS (elsewhere they skip with a SKIP line).

use vmmate_x86::jit::{self, Config, fault};
use vmmate_x86::testkit::{self, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// The arithmetic flags and DF.
const FLAGS: u64 = 0x8d5 | 0x400;

/// FLAGS2 under the engine's levers, without and with NZCV-CARRIER.
const BASE: &[&str] = &[
    "every,ic,fault_flags,statemap,flags2",
    "every,ic,fault_flags,statemap,flags2,nzcv_carrier",
    "every,ic,fault_flags,dispatch2,statemap,flags2,flagx",
    // the engine's flag levers (RMWPEND, NARROW, FLAGSNZCV, SHLDFAST on)
    "every,ic,fault_flags,statemap,flags2,nzcv_carrier,rmw_pend,narrow,flags_nzcv,shld_fast",
    "every,ic,fault_flags,statemap,flags2,rmw_pend",
    // 8/16-bit pending CMP/TEST at a guard miss under the carrier (carrier_known's narrow form)
    "every,ic,fault_flags,statemap,flags2,flagx,nzcv_carrier",
    // x87 leaves (the zone closes around the inlined CALL/RET) and YMM upper halves write-back
    "every,ic,fault_flags,x87_t1,statemap,flags2,ywb,callinl_x87",
];

fn cfg(levers: &str) -> Config {
    Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"))
}

/// The translation shapes: tier-1 blocks with CALLINL, function units with CALLINL-U.
fn shapes(c: Config) -> [(&'static str, Config); 2] {
    [
        (
            "block",
            Config {
                call_inline: true,
                ..c
            },
        ),
        (
            "unit",
            Config {
                unit_cap: jit::UNIT_CAP_DEFAULT,
                call_inline_unit: true,
                ..c
            },
        ),
    ]
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    testkit::lock()
}

/// Every body assembled in one clang run.
fn asm_all(bodies: &[String], bits32: bool) -> Vec<Vec<u8>> {
    let mut src = String::from(if bits32 { ".code32\n" } else { "" });
    for (n, b) in bodies.iter().enumerate() {
        src += &format!("_p{n}:\n{}\n", b.replace("; ", "\n"));
    }
    src += "_e:\n";
    let o = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}\n{src}"));
    (0..bodies.len())
        .map(|n| o.func(&format!("p{n}")).to_vec())
        .collect()
}

fn window_of(bits32: bool) -> Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

/// RAX 100, RCX 7, RDX 0; RBX, RSI, RBP and RSP into the data region; RDI 0x10 for a fault
/// run (every access through it faults), else into the data region.
fn start(bits32: bool, fault: bool) -> CpuState {
    let w = window_of(bits32);
    let mut c = CpuState::new();
    c.gpr[0] = 100;
    c.gpr[1] = 7;
    c.gpr[3] = w.data + 0x1000;
    c.gpr[4] = w.data + 0x8000;
    c.gpr[5] = w.data + 0x4000;
    c.gpr[6] = w.data + 0x2000;
    c.gpr[7] = if fault { 0x10 } else { w.data + 0x3000 };
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    c.bits32 = bits32 as u64;
    c
}

struct End {
    cpu: CpuState,
    data: Vec<u8>,
    exit: Exit,
    host_bytes: u64,
}

fn exec(code: &[u8], st: &CpuState, mode: Mode, mut cfg: Config) -> End {
    let bits32 = st.bits32 != 0;
    let w = window_of(bits32);
    let data: Vec<u8> = (0..0x10000u32).map(|k| (k * 7 + 3) as u8).collect();
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: the window is mapped read/write for the life of the process, and setup()'s lock
    // makes this test its only user.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    cfg.bits32 = bits32;
    let mut emu = Emulator::with_config(mode, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let mut cpu = Box::new(st.clone());
    cpu.rip = w.code;
    // SAFETY: the snippet's code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    assert!(
        !matches!(exit, Exit::Boundary(a) if a != end),
        "stopped at an unexpected boundary: {exit:x?}"
    );
    // SAFETY: the data region, read after the run.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, data.len()) }.to_vec();
    let host_bytes = emu.jit_stats().map_or(0, |s| s.host_bytes);
    End {
        cpu: *cpu,
        data,
        exit,
        host_bytes,
    }
}

/// What differs between the oracle's end a and the JIT's b (empty: nothing).
fn diff(a: &End, b: &End) -> String {
    let mut s = String::new();
    if a.exit != b.exit {
        s += &format!("  exit: oracle {:x?} JIT {:x?}\n", a.exit, b.exit);
    }
    if a.cpu.rip != b.cpu.rip && matches!(a.exit, Exit::Fault(_)) {
        s += &format!("  rip: oracle {:#x} JIT {:#x}\n", a.cpu.rip, b.cpu.rip);
    }
    for r in 0..if a.cpu.bits32 != 0 { 8 } else { 16 } {
        if a.cpu.gpr[r] != b.cpu.gpr[r] {
            s += &format!(
                "  r{r}: oracle {:#x} JIT {:#x}\n",
                a.cpu.gpr[r], b.cpu.gpr[r]
            );
        }
    }
    let (fa, fb) = (a.cpu.rflags() & FLAGS, b.cpu.rflags() & FLAGS);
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

/// The call/return flag shapes, in AT&T syntax with %R for the register prefix (e or r) and
/// $W for the stack word. Each is a whole snippet: the leaf callees are straight-line (CALLINL
/// inlines them), the jz/jbe callees are not (an ordinary direct CALL).
const BODIES: &[&str] = &[
    // a producer's flags pending across the inlined CALL into a callee whose first flag writer
    // replaces them, and the callee's flags read after the RET
    "add %Rbx,%Rax; call 1f; setb %dl; jmp 2f; 1: mov %Rax,%Rsi; xor %ecx,%ecx; ret; 2: nop",
    // pending across CALL and RET into the caller's SETcc (the callee writes no flag)
    "sub %Rcx,%Rax; call 1f; setbe %dl; jmp 2f; 1: mov %Rax,%Rsi; lea 4(%Rsi),%Rsi; ret; 2: nop",
    // a compare helper: the callee's CMP read by a Jcc after the CALL
    "add $3,%Rax; call 1f; jb 3f; mov $1,%edx; 3: jmp 2f; 1: cmp %Rbx,%Rax; ret; 2: nop",
    // TEST pending, a callee popping and pushing its own stack word, the flags after it
    "test %eax,%ecx; call 1f; sete %dl; jmp 2f; 1: pop %Rsi; push %Rsi; ret; 2: nop",
    // RET imm16 (stdcall callee cleanup) after a pending SUB
    "push %Rcx; sub $9,%Rax; call 1f; setl %dl; jmp 2f; 1: mov %Rax,%Rsi; ret $W; 2: nop",
    // the guard's miss: the callee returns two bytes past its return address, whose code reads
    // the pending producer's flags (written on the miss path only)
    "sub %Rcx,%Rax; call 1f; .byte 0x90,0x90; setbe %dl; seto %dh; jmp 2f; 1: pop %Rsi; lea 2(%Rsi),%Rsi; push %Rsi; ret; 2: nop",
    // a miss after a pending CMP whose callee changes nothing else
    "cmp $100,%Rax; call 1f; .byte 0x90,0x90; sete %dl; jmp 2f; 1: pop %Rsi; lea 2(%Rsi),%Rsi; push %Rsi; ret; 2: nop",
    // an ordinary direct CALL (the callee has a Jcc) whose callee writes every flag first: the
    // pending record is dead there
    "add %Rbx,%Rax; call 1f; setb %dl; jmp 2f; 1: xor %ecx,%ecx; jz 3f; nop; 3: ret; 2: nop",
    // ... whose callee reads the flags first (ADC) or may fault first (PUSH): written
    "add %Rbx,%Rax; call 1f; setb %dl; jmp 2f; 1: adc $0,%ecx; jz 3f; nop; 3: ret; 2: nop",
    "add %Rbx,%Rax; call 1f; setb %dl; jmp 2f; 1: push %Rbp; pop %Rbp; jbe 3f; nop; 3: ret; 2: nop",
    // a LOGIC record (TEST) at a guard miss, and 8-bit and 16-bit compares (flagx) at one
    "test %ecx,%eax; call 1f; .byte 0x90,0x90; setne %dl; jmp 2f; 1: pop %Rsi; lea 2(%Rsi),%Rsi; push %Rsi; ret; 2: nop",
    "cmp %cl,%al; call 1f; .byte 0x90,0x90; setb %dl; jmp 2f; 1: pop %Rsi; lea 2(%Rsi),%Rsi; push %Rsi; ret; 2: nop",
    "cmp %cx,%ax; call 1f; .byte 0x90,0x90; setl %dl; jmp 2f; 1: pop %Rsi; lea 2(%Rsi),%Rsi; push %Rsi; ret; 2: nop",
    // an ordinary direct CALL whose callee writes no flag, the caller reading the producer's
    "sub %Rcx,%Rax; call 1f; setbe %dl; jmp 2f; 1: mov %Rax,%Rsi; jmp 3f; 3: ret; 2: nop",
    // an x87 leaf after a pending producer (callinl_x87), the flags read after it
    "sub %Rcx,%Rax; call 1f; setb %dl; jmp 2f; 1: fld1; fstp %st(0); ret; 2: nop",
    // a dirty YMM upper half across an inlined RET (YWB: the record written with the halves)
    "vpxor %ymm1,%ymm1,%ymm1; sub %Rcx,%Rax; call 1f; setb %dl; vmovdqu %ymm1,(%Rbx); jmp 2f; 1: vpaddd %ymm1,%ymm1,%ymm1; ret; 2: vzeroupper",
    // two inlined calls in a row, the second callee reading the first's flags
    "sub %Rcx,%Rax; call 1f; call 3f; setb %dl; jmp 2f; 1: mov %Rax,%Rsi; ret; 3: setbe %dh; ret; 2: nop",
];

/// The bodies for bits32; a fault run injects faults mid-unit: an access through RDI at the
/// start of every callee, before its own flag writer, and a CALL whose push faults (ESP 0x10)
/// after a pending producer.
fn bodies(bits32: bool, fault: bool) -> Vec<String> {
    let (r, w, di) = if bits32 {
        ("e", "4", "%edi")
    } else {
        ("r", "8", "%rdi")
    };
    let fix = |b: &str| {
        b.replace("%R", &format!("%{r}"))
            .replace("$W", &format!("{}{w}", '$'))
    };
    if !fault {
        return BODIES.iter().map(|b| fix(b)).collect();
    }
    let mut v: Vec<String> = BODIES
        .iter()
        .map(|b| fix(&b.replacen("1: ", &format!("1: mov ({di}),%edx; "), 1)))
        .collect();
    v.push(fix(&format!(
        "add %Rbx,%Rax; mov {di},%Rsp; call 1f; jmp 2f; 1: ret; 2: nop"
    )));
    v.push(fix(&format!(
        "sub %Rcx,%Rax; call 1f; jmp 2f; 1: mov %Rax,%Rsi; mov ({di}),%Rsi; ret; 2: nop"
    )));
    v
}

/// Records applied at guest faults so far (statemap.rs path FAULT).
fn applied() -> u64 {
    jit::STATEMAP_APPLIED[0].load(std::sync::atomic::Ordering::Relaxed)
}

fn inlined() -> u64 {
    jit::CALLINL_SITES.load(std::sync::atomic::Ordering::Relaxed)
        + jit::CALLINL_UNIT_SITES.load(std::sync::atomic::Ordering::Relaxed)
}

fn run(bits32: bool, fault: bool) {
    let b = bodies(bits32, fault);
    let (oracle_mode, oracle) = if fault {
        (
            Mode::Jit,
            Config {
                interp_only: true,
                ..Config::default()
            },
        )
    } else {
        (Mode::Interp, Config::default())
    };
    let (before, sites) = (applied(), inlined());
    // (a translation that breaks the state map's construction rule is translated again without
    // records, FLAGS2 off, and would still match: none may)
    let retries = || {
        jit::STATEMAP_RETRIES.load(std::sync::atomic::Ordering::Relaxed)
            + jit::STATEMAP_EAGER.load(std::sync::atomic::Ordering::Relaxed)
    };
    let r0 = retries();
    let mut bad = Vec::new();
    for (body, code) in b.iter().zip(asm_all(&b, bits32)) {
        let st = start(bits32, fault);
        let i = exec(&code, &st, oracle_mode, oracle);
        if fault {
            assert!(matches!(i.exit, Exit::Fault(_)), "{body}: {:?}", i.exit);
        }
        for levers in BASE {
            for (shape, c) in shapes(cfg(levers)) {
                for fscope in [0, jit::FSCOPE_INL, jit::FSCOPE_CALL, jit::FSCOPE_ALL] {
                    let j = exec(&code, &st, Mode::Jit, Config { fscope, ..c });
                    let d = diff(&i, &j);
                    if !d.is_empty() {
                        bad.push(format!("{body} [{levers}] {shape} fscope {fscope}\n{d}"));
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "{} failed:\n{}", bad.len(), bad.join("\n"));
    assert_eq!(
        retries(),
        r0,
        "a translation broke the state map's construction rule"
    );
    assert!(inlined() > sites, "no call site was inlined");
    if fault {
        assert!(
            applied() > before,
            "no pending record was applied at a fault"
        );
    }
}

#[test]
fn end_states_match_the_interpreter_x64() {
    let _g = setup();
    run(false, false);
}

#[test]
fn end_states_match_the_interpreter_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    run(true, false);
}

#[test]
fn flags_at_a_fault_mid_unit_x64() {
    let _g = setup();
    run(false, true);
}

#[test]
fn flags_at_a_fault_mid_unit_i386() {
    if testkit::skip_i386() {
        return;
    }
    let _g = setup();
    run(true, true);
}

/// Host bytes of body's translation with the switch off and on (both checked against the
/// oracle).
fn sizes(body: &str, bits32: bool, c: Config) -> (u64, u64) {
    let code = asm_all(&[body.to_string()], bits32).remove(0);
    let st = start(bits32, false);
    let i = exec(&code, &st, Mode::Interp, Config::default());
    let off = exec(&code, &st, Mode::Jit, Config { fscope: 0, ..c });
    let on = exec(
        &code,
        &st,
        Mode::Jit,
        Config {
            fscope: jit::FSCOPE_ALL,
            ..c
        },
    );
    for (n, e) in [("off", &off), ("on", &on)] {
        let d = diff(&i, e);
        assert!(d.is_empty(), "{body} fscope {n}\n{d}");
    }
    (off.host_bytes, on.host_bytes)
}

/// The record is not written at an inlined CALL and RET, nor at a direct CALL into a callee
/// that writes every flag first: fewer host bytes in tier-1 blocks, the same in units (the
/// numbers go to x86-t2-i386.md 2.5).
#[test]
fn fewer_host_bytes_across_calls() {
    let _g = setup();
    let archs: &[bool] = if testkit::skip_i386() {
        &[false]
    } else {
        &[false, true]
    };
    let cases = [
        (
            "inlined",
            "sub %Rcx,%Rax; call 1f; add %Rbx,%Rdx; jmp 2f; 1: mov %Rax,%Rsi; xor %ecx,%ecx; ret; 2: nop",
        ),
        (
            "direct",
            "add %Rbx,%Rax; call 1f; jmp 2f; 1: xor %ecx,%ecx; jz 3f; nop; 3: ret; 2: nop",
        ),
    ];
    for &bits32 in archs {
        let r = if bits32 { "e" } else { "r" };
        for levers in BASE {
            for (shape, c) in shapes(cfg(levers)) {
                for (name, body) in cases {
                    let body = body.replace("%R", &format!("%{r}"));
                    let (off, on) = sizes(&body, bits32, c);
                    println!(
                        "fscope {name} i386={bits32} {shape} [{levers}]: {off} -> {on} host bytes"
                    );
                    // (FLAGS2 is off inside units, which run on REGION's machinery: Tr::f2_on;
                    // there the switch changes nothing until FLAGS2 covers units)
                    if shape == "unit" {
                        assert_eq!(on, off, "{name} unit [{levers}] i386={bits32}");
                    } else {
                        assert!(
                            on < off,
                            "{name} {shape} [{levers}] i386={bits32}: {off} -> {on}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn switch_values() {
    assert_eq!(jit::fscope_from(None), jit::FSCOPE_ALL);
    assert_eq!(jit::fscope_from(Some("1")), jit::FSCOPE_ALL);
    assert_eq!(jit::fscope_from(Some("0")), 0);
    assert_eq!(jit::fscope_from(Some("inl")), jit::FSCOPE_INL);
    assert_eq!(jit::fscope_from(Some("call, inl")), jit::FSCOPE_ALL);
    assert_eq!(jit::fscope_from(Some("inl,bogus")), 0);
    assert_eq!(Config::default().fscope, 0);
}
