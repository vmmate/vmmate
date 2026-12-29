//! Tier 2 for i386 guests (XPERF-T2I386, docs/designs/x86-t2-i386.md): 32-bit loops shaped like
//! i386 game code (frame-pointer calls with `mov esp, ebp`, LEAVE and `lea esp, [ebp-n]`,
//! stdcall and thiscall callee cleanup, vtable calls, a jump table, FS (TEB) loads, addresses that
//! wrap at 4 GB, x87 on a cold path) run with tier 2 on and must end as the interpreter does, at
//! several profile lengths, with a region installed; far calls, native bindings and hot x87 stop
//! it; a profile that gives up after an indirect call restores its 4-byte slot; a guest fault in a
//! region is raised with tier 1's state; and with `Config::tier2_i386` off, 32-bit code is
//! translated word for word as without tier 2. Needs the i386 window (`testkit::window32`:
//! Linux, or macOS with the entitled runner); its own test binary (the guest-fault handlers are
//! process-wide).
#![cfg(any(target_os = "linux", target_os = "macos"))]

use vmmate_x86::jit::native::{Intrinsic, NativeBind, NativeRet, WINDOW_PRE};
use vmmate_x86::jit::{Config, block_words, fault, t2f_block_words, tier2_log, tier2_stats};
use vmmate_x86::state::fault::WRITE;
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{CpuState, Emulator, Fault, Mode};

/// CF PF AF ZF SF OF.
const ARITH_FLAGS: u64 = 0x8d5;
/// The FS base the TEB kernel runs with: data + this.
const TEB: u64 = 0x3000;

fn assemble(body: &str) -> Vec<u8> {
    let src = format!(".code32\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

/// A kernel's source: EDI = the address of label 9 (for label addresses: `(L-9b)(%edi)`), ESI
/// and EDX zero, then `pro`, the loop `1: body; dec %ecx; jnz 1b`, `funcs` after it, and ESI
/// and EDX stored at data + 0xf00 at the end (the flags written before the end, as in real code).
fn source(pro: &str, body: &str, funcs: &str) -> String {
    format!(
        "call 9f; 9: pop %edi; xor %esi,%esi; xor %edx,%edx; {pro}; 1: {body}; dec %ecx; jnz 1b; \
         jmp 7f; {funcs}; 7: mov %esi,0xf00(%ebx); mov %edx,0xf04(%ebx); xor %eax,%eax"
    )
}

/// (name, source, a region is expected at 300 iterations with 32 profiled)
fn kernels() -> Vec<(&'static str, String, bool)> {
    let w = testkit::window32();
    let frame_f = "Lf: push %ebp; mov %esp,%ebp; sub $8,%esp; mov 8(%ebp),%eax; mov %eax,-4(%ebp); \
                   mov 12(%ebp),%edx; imul -4(%ebp),%edx; lea 1(%edx),%eax";
    vec![
        // cdecl with a frame pointer: `mov esp, ebp` with EBP known, the caller's `add esp, 8`
        (
            "frame",
            source(
                "",
                "push %ecx; push $3; call Lf; add $8,%esp; add %eax,%esi",
                &format!("{frame_f}; mov %ebp,%esp; pop %ebp; ret"),
            ),
            true,
        ),
        (
            "leave",
            source(
                "",
                "push %ecx; push $3; call Lf; add $8,%esp; add %eax,%esi",
                &format!("{frame_f}; leave; ret"),
            ),
            true,
        ),
        // EBP unknown at the epilogue (a join in between): LEAVE and `lea esp, [ebp-n]` write ESP
        (
            "leave_join",
            source(
                "",
                "push %ecx; push $3; call Lf; add $8,%esp; add %eax,%esi; push %ecx; call Lg; pop %edx; \
                 add %eax,%esi",
                "Lf: push %ebp; mov %esp,%ebp; push %ebx; mov 8(%ebp),%eax; test $1,%al; jz 2f; \
                 add 12(%ebp),%eax; 2: mov -4(%ebp),%ebx; leave; ret; \
                 Lg: push %ebp; mov %esp,%ebp; push %esi; push %edi; mov 8(%ebp),%eax; test $2,%al; \
                 jz 3f; shl $1,%eax; 3: lea -8(%ebp),%esp; pop %edi; pop %esi; pop %ebp; ret",
            ),
            true,
        ),
        // stdcall: the callee pops its arguments (`ret 8`), and the flags of its last ALU op
        // are live across the RET into the caller's ADD (i386 keeps them)
        (
            "stdcall",
            source(
                "",
                "push %ecx; push %esi; call Ls; add %eax,%esi",
                "Ls: mov 4(%esp),%eax; xor 8(%esp),%eax; and $0xff,%eax; ret $8",
            ),
            true,
        ),
        // thiscall through vtables (ECX = this, two targets at the site, callee cleanup)
        (
            "thiscall",
            source(
                "lea (Lm1-9b)(%edi),%eax; mov %eax,0x1004(%ebx); lea (Lm2-9b)(%edi),%eax; \
                 mov %eax,0x1044(%ebx); lea 0x1000(%ebx),%eax; mov %eax,0x1100(%ebx); \
                 lea 0x1040(%ebx),%eax; mov %eax,0x1120(%ebx); movl $7,0x1104(%ebx); \
                 movl $9,0x1124(%ebx)",
                "push %ecx; mov %ecx,%eax; and $1,%eax; shl $5,%eax; lea 0x1100(%ebx,%eax),%ecx; \
                 mov (%ecx),%eax; push $5; call *4(%eax); add %eax,%esi; pop %ecx",
                "Lm1: mov 4(%ecx),%eax; add 4(%esp),%eax; ret $4; \
                 Lm2: mov 4(%ecx),%eax; imul 4(%esp),%eax; ret $4",
            ),
            true,
        ),
        // a jump table (absolute addresses, 4 bytes each)
        (
            "switch",
            source(
                "lea (Lc0-9b)(%edi),%eax; mov %eax,0x300(%ebx); lea (Lc1-9b)(%edi),%eax; \
                 mov %eax,0x304(%ebx); lea (Lc2-9b)(%edi),%eax; mov %eax,0x308(%ebx); \
                 lea (Lc3-9b)(%edi),%eax; mov %eax,0x30c(%ebx)",
                "mov %ecx,%eax; and $3,%eax; jmp *0x300(%ebx,%eax,4); Lc0: add $1,%esi; jmp 2f; \
                 Lc1: add $2,%esi; jmp 2f; Lc2: add $3,%esi; jmp 2f; Lc3: add $4,%esi; 2: nop",
                "",
            ),
            true,
        ),
        // FS-relative loads and a store (the TEB's self pointer at fs:0x18), absolute, indexed
        (
            "teb",
            source(
                "",
                "mov %fs:0x18,%eax; add 0x10(%eax),%esi; mov %ecx,%edx; and $7,%edx; \
                 add %fs:0x40(,%edx,4),%esi; movzbl %fs:(%edx),%eax; add %eax,%esi; \
                 mov %esi,%fs:0x80",
                "",
            ),
            true,
        ),
        // 32-bit address arithmetic: an index whose scaled value wraps at 4 GB, absolute
        // [disp32] operands (ModRM and the moffs form)
        (
            "wrap",
            source(
                "",
                &format!(
                    "mov %ecx,%eax; and $7,%eax; lea 0x40000000(%eax),%edx; \
                     add 0x200(%ebx,%edx,4),%esi; add {a:#x},%esi; mov {b:#x},%eax; add %eax,%esi; \
                     lea -0x10000(%ebx),%eax; add 0x10100(%eax,%edx,4),%esi",
                    a = w.data + 0x280,
                    b = w.data + 0x284
                ),
                "",
            ),
            true,
        ),
        // the address-of-self idiom in a callee (`call 1f; 1: pop`)
        (
            "pcthunk",
            source(
                "",
                "push %ecx; call Lt; add $4,%esp; add %eax,%esi",
                "Lt: push %ebx; call 8f; 8: pop %ebx; mov 8(%esp),%eax; lea 1(%eax),%eax; pop %ebx; ret",
            ),
            true,
        ),
        // x87 on a cold path (every 16th iteration): the region stops there and tier 1 runs it
        (
            "x87_cold",
            source(
                "",
                "mov %ecx,%eax; and $15,%eax; jnz 3f; fldl 0x100(%ebx,%eax,8); \
                 fmull 0x140(%ebx); faddl 0xf08(%ebx); fstpl 0xf08(%ebx); 3: add %eax,%esi",
                "",
            ),
            true,
        ),
        // x87 in every iteration after three instructions: refused (an exit an iteration)
        (
            "x87_hot",
            source(
                "",
                "mov %ecx,%eax; and $7,%eax; fldl 0x100(%ebx,%eax,8); fmull 0x140(%ebx); \
                 faddl 0xf10(%ebx); fstpl 0xf10(%ebx); add %eax,%esi",
                "",
            ),
            false,
        ),
        // a far call to 32-bit code (CS 0x23): the profile stops before it
        (
            "farcall",
            source(
                "lea (Lfar-9b)(%edi),%eax; mov %eax,0x50(%ebx); movw $0x23,0x54(%ebx)",
                "lcall *0x50(%ebx); add $2,%esi",
                "Lfar: add $1,%esi; lret",
            ),
            false,
        ),
    ]
}

fn data() -> Vec<u8> {
    let w = testkit::window32();
    let mut d: Vec<u8> = (0..0x4000u32)
        .map(|k| (k.wrapping_mul(0x9e37_79b9) >> 13) as u8)
        .collect();
    for k in 0..9 {
        d[0x100 + 8 * k..0x108 + 8 * k].copy_from_slice(&(1.5 + k as f64 / 8.0).to_le_bytes());
    }
    d[0xf00..0xf20].fill(0);
    // the TEB's self pointer
    let teb = (w.data + TEB) as u32;
    d[TEB as usize + 0x18..TEB as usize + 0x1c].copy_from_slice(&teb.to_le_bytes());
    d
}

fn case<'a>(name: &'a str, code: &'a [u8], data: &'a [u8], iters: u64) -> Case<'a> {
    let w = testkit::window32();
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[5] = 0x1234_5678;
    Case {
        name,
        code,
        data,
        snap: s,
        flag_mask: ARITH_FLAGS,
    }
}

fn t2(n: u32) -> Config {
    Config {
        tier2: n,
        tier2_i386: true,
        ..Config::default()
    }
}

/// FS = the TEB area of the data window.
fn teb(_: &mut Emulator, c: &mut CpuState) {
    c.fs_base = testkit::window32().data + TEB;
}

/// Every kernel at 37 and 300 iterations, 1, 2, 3 and 32 profiled iterations: the interpreter's
/// end state (registers, flags, data); a region where one is expected (300 iterations, 32
/// profiled), none where tier 2 must stay out.
#[test]
fn i386_regions_match_the_interpreter() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let d = data();
    for (name, src, region) in kernels() {
        let code = assemble(&src);
        for iters in [37, 300] {
            let i = testkit::run_emulated32_with(
                &case(name, &code, &d, iters),
                Mode::Interp,
                Config::default(),
                teb,
            )
            .unwrap_or_else(|f| panic!("{name} interp: faulted: {f:?}"));
            for n in [1, 2, 3, 32] {
                let before = tier2_stats().regions;
                let j = testkit::run_emulated32_with(
                    &case(name, &code, &d, iters),
                    Mode::Jit,
                    t2(n),
                    teb,
                )
                .unwrap_or_else(|f| {
                    panic!("{name} tier 2 ({n}): faulted: {f:?}\n{:#?}", tier2_log())
                });
                let diff = testkit::diff(&i, &j, ARITH_FLAGS);
                assert!(
                    diff.is_empty(),
                    "{name} at {iters} iterations: tier 2 ({n} profiled) differs from the interpreter:\n{diff}\n{:#?}",
                    tier2_log()
                );
                if iters == 300 && n == 32 {
                    let got = tier2_stats().regions > before;
                    assert_eq!(
                        got,
                        region,
                        "{name}: region {got}, expected {region}:\n{:#?}",
                        tier2_log()
                    );
                }
            }
        }
    }
}

/// The switch off (Config::tier2 on, tier2_i386 off): no region, and the blocks of 32-bit code,
/// a self-loop's included, are the words they are without tier 2; on, the self-loop's back edge
/// becomes a link slot (so it can ask for its head) and the other block is unchanged.
#[test]
fn i386_switch_off_translates_as_without_tier2() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window32();
    let d = data();
    let (_, src, _) = kernels().into_iter().find(|k| k.0 == "frame").unwrap();
    let code = assemble(&format!(
        "2: add %eax,%edx; dec %ecx; jnz 2b; mov $300,%ecx; {src}"
    ));
    let before = tier2_stats().regions;
    let off = Config {
        tier2: 32,
        ..Config::default()
    };
    let i = testkit::run_emulated32(
        &case("off", &code, &d, 300),
        Mode::Interp,
        Config::default(),
    )
    .expect("interp");
    let j = testkit::run_emulated32(&case("off", &code, &d, 300), Mode::Jit, off).expect("jit");
    let diff = testkit::diff(&i, &j, ARITH_FLAGS);
    assert!(diff.is_empty(), "{diff}");
    assert_eq!(
        tier2_stats().regions,
        before,
        "a region with the switch off"
    );
    let base = Config {
        bits32: true,
        ..Config::default()
    };
    // the self-loop (5 bytes), and the block after it (`mov $300,%ecx; call 9f`)
    let starts: Vec<u64> = [0u64, 5].iter().map(|&o| w.code + o).collect();
    for (k, &rip) in starts.iter().enumerate() {
        let a = block_words(base, rip).expect("block");
        let b = block_words(Config { tier2: 32, ..base }, rip).expect("block");
        // (with the switch on, through a staging translator, which takes tier-2 heads as the
        // live one does: a bare one, as block_words makes, tracks no writes, so since 9842e482b5
        // it takes none and its self-loops stay in the block)
        let (c, _) = t2f_block_words(
            Config {
                tier2: 32,
                tier2_i386: true,
                ..base
            },
            rip,
            false,
        )
        .expect("block");
        assert_eq!(
            a, b,
            "block {k} at {rip:#x}: tier 2 on with the i386 switch off changed it"
        );
        if k == 0 {
            assert_ne!(
                a, c,
                "the self-loop's back edge did not become a slot with the switch on"
            );
        } else {
            assert_eq!(a, c, "block {k} at {rip:#x} changed with the switch on");
        }
    }
}

/// A profile that gives up at an exit right after an indirect CALL undoes it: RIP, ESP and the
/// 4-byte slot the CALL's push wrote, which its operand reads (`call *-4(%esp)`), so tier 1 runs
/// the CALL again from the same state; and a region's guard miss there exits to tier 1 at the
/// CALL. The CALL's target is the snippet's end (an exit) once, inside the profile.
#[test]
fn i386_profile_gives_up_after_an_indirect_call() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let d = data();
    let src = "call 9f; 9: pop %edi; lea (Lf-9b)(%edi),%esi; lea (Lend-9b)(%edi),%ebp; xor %edx,%edx; \
               1: mov %esi,%eax; cmp $20,%ecx; cmove %ebp,%eax; mov %eax,-4(%esp); call *-4(%esp); \
               lea 1(%edx),%edx; dec %ecx; jnz 1b; cmp $0,%ecx; jmp Lend; Lf: add $3,%edx; ret; Lend:";
    let code = assemble(src);
    for iters in [40, 300] {
        let i = testkit::run_emulated32(
            &case("giveup", &code, &d, iters),
            Mode::Interp,
            Config::default(),
        )
        .expect("interp");
        for n in [1, 2, 32] {
            let j = testkit::run_emulated32(&case("giveup", &code, &d, iters), Mode::Jit, t2(n))
                .unwrap_or_else(|f| panic!("tier 2 ({n}): {f:?}"));
            let diff = testkit::diff(&i, &j, ARITH_FLAGS);
            assert!(
                diff.is_empty(),
                "{iters} iterations, {n} profiled:\n{diff}\n{:#?}",
                tier2_log()
            );
        }
    }
}

/// A guest fault inside a region (a load walking down out of the window, 64 KB a round) is
/// raised at its instruction with tier 1's state: the same RIP, registers and fault address as
/// tier 1 alone, through a deopt stub (the bare interpreter does not catch guest faults).
#[test]
fn i386_fault_in_region_has_tier1_state() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let d = data();
    let code = assemble(&source(
        "mov %ebx,%ebp",
        "sub $0x10000,%ebp; push %ecx; add (%ebp),%esi; pop %ecx; add $1,%edx",
        "",
    ));
    let run = |mode, cfg| {
        let r = testkit::run_emulated32(&case("fault", &code, &d, 1000), mode, cfg);
        assert_eq!(r.err(), Some(Fault::PageFault), "{:#?}", tier2_log());
        let c = testkit::last_state();
        (c.rip, c.gpr, c.fault_addr & 0xffff_ffff)
    };
    let t1 = run(Mode::Jit, Config::default());
    for n in [1, 2] {
        let before = tier2_stats();
        let j = run(Mode::Jit, t2(n));
        let after = tier2_stats();
        assert!(
            after.regions > before.regions,
            "no region:\n{:#?}",
            tier2_log()
        );
        assert!(
            after.deopts > before.deopts,
            "the fault did not go through a deopt stub"
        );
        assert_eq!(j.0, t1.0, "rip");
        assert_eq!(j.1[..8], t1.1[..8], "registers");
        assert_eq!(j.2, t1.2, "fault address");
    }
}

/// The i386 twin of tests/tier2_fault_flags.rs (XPERF flips): with Config::fault_flags on, a
/// guest fault in a region (a load through a table of pointers, iteration 200's address 8)
/// shows tier 1's state, the flags included: CF and SF of a CMP whose flags the faulting ADD
/// overwrites (dead to readers, live at the fault). At 1, 2 and 32 profiled iterations.
#[test]
fn i386_fault_in_region_has_tier1_flags() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window32();
    let mut d = data();
    for k in 0..300u32 {
        let p = if k == 200 {
            8
        } else {
            (w.data + 0x2000) as u32 + 4 * (k & 7)
        };
        let at = 0x1000 + 4 * k as usize;
        d[at..at + 4].copy_from_slice(&p.to_le_bytes());
    }
    let code = assemble(
        "xor %edx,%edx; xor %esi,%esi; xor %eax,%eax; 1: mov 0x1000(%ebx,%edx,4),%ebp; \
         cmp %ecx,%eax; add (%ebp),%esi; add $1,%edx; dec %ecx; jnz 1b; mov %esi,0xf00(%ebx); \
         xor %eax,%eax",
    );
    let run = |cfg: Config| {
        let r = testkit::run_emulated32(&case("fault_flags", &code, &d, 300), Mode::Jit, cfg);
        assert_eq!(r.err(), Some(Fault::PageFault), "{:#?}", tier2_log());
        let c = testkit::last_state();
        (
            c.rip,
            c.gpr,
            c.fault_addr & 0xffff_ffff,
            c.rflags() & ARITH_FLAGS,
        )
    };
    let on = |n| Config {
        fault_flags: true,
        ..t2(n)
    };
    let t1 = run(on(0));
    assert_eq!(t1.2, 8, "fault address");
    assert_eq!(
        t1.3 & 0x81,
        0x81,
        "tier 1: the CMP's CF and SF at the fault"
    );
    for n in [1, 2, 32] {
        let before = tier2_stats();
        let j = run(on(n));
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
        assert_eq!(j.0, t1.0, "{n}: rip");
        assert_eq!(j.1[..8], t1.1[..8], "{n}: registers");
        assert_eq!(j.2, t1.2, "{n}: fault address");
        assert_eq!(j.3, t1.3, "{n}: flags {:#x} vs tier 1's {:#x}", j.3, t1.3);
    }
}

/// The i386 twin of x64_locked_split_fault_in_profile_is_a_write (tests/tier2_fault_flags.rs):
/// a locked operation across a 16-byte boundary on an unmapped page is a write fault in the
/// interpreter steps that profile a loop, as in tier 1.
#[test]
fn i386_locked_split_fault_in_profile_is_a_write() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window32();
    for access in ["xchg %esi,(%ebp)", "lock add %esi,(%ebp)"] {
        let code = assemble(&format!(
            "xor %edx,%edx; xor %esi,%esi; 1: mov 0x1000(%ebx,%edx,4),%ebp; {access}; \
             add $1,%edx; dec %ecx; jnz 1b; xor %eax,%eax"
        ));
        let mut profiled = 0;
        for bad in 0..12 {
            let mut d = data();
            for k in 0..64u32 {
                let p = if k == bad {
                    0xe
                } else {
                    w.data as u32 + 0x2000
                };
                let at = 0x1000 + 4 * k as usize;
                d[at..at + 4].copy_from_slice(&p.to_le_bytes());
            }
            let run = |cfg| {
                let c = case("locked_split", &code, &d, 64);
                let r = testkit::run_emulated32(&c, Mode::Jit, cfg);
                assert_eq!(r.err(), Some(Fault::PageFault), "{access}");
                let c = testkit::last_state();
                (c.rip, c.gpr, c.fault_addr, c.fault_info)
            };
            let before = tier2_stats().profile_faults;
            let j = run(t2(2));
            profiled += tier2_stats().profile_faults - before;
            assert_eq!(j.2, 0xe, "{access}, iteration {bad}: address");
            assert_eq!(j.3, WRITE, "{access}, iteration {bad}: info");
            assert_eq!(j, run(t2(0)), "{access}, iteration {bad}: tier 1's state");
        }
        assert!(profiled > 0, "{access}: no profile faulted");
    }
}

/// The native stand-in for `Lf` (whose x86 body returns 3): returns 10.
unsafe extern "C" fn ten(_: *mut CpuState, _: u64, _: u64, _: u64, _: u64) -> NativeRet {
    NativeRet::ret(10, 0)
}

/// A loop calling a function tier 1 runs natively (an i386 binding): the profile stops at the
/// binding, so no region runs the x86 body in its place, and every round gets the native result.
#[test]
fn i386_profile_stops_at_a_native_binding() {
    if testkit::skip_i386() {
        return;
    }
    fault::install_guest_faults();
    let _g = testkit::lock();
    let d = data();
    let code = assemble(
        "xor %edx,%edx; 1: call Lf; add %eax,%edx; dec %ecx; jnz 1b; jmp 7f; .p2align 6; nop; nop; \
         nop; nop; nop; Lf: mov $3,%eax; ret; 7: xor %eax,%eax",
    );
    let f = code
        .windows(6)
        .position(|b| b == [0xb8, 3, 0, 0, 0, 0xc3])
        .expect("Lf") as u64;
    let bind = |emu: &mut Emulator, _: &mut CpuState| {
        let w = testkit::window32();
        // SAFETY: the i386 window, mapped for the life of the process (the code copied there).
        let head = unsafe { ((w.code + f - WINDOW_PRE) as *const u128).read_unaligned() };
        let nb = NativeBind {
            f: Some(ten),
            ctx: 0,
            intrinsic: Intrinsic::None,
            leaf: false,
            head,
            keep: u128::MAX,
            aux: 0,
            thunk: 0,
            thunk_expect: 0,
            stable_id: 0,
        };
        assert!(emu.bind_native(w.code + f, nb));
    };
    let before = tier2_stats().regions;
    let (j, _) =
        testkit::run_emulated32_with(&case("native", &code, &d, 300), Mode::Jit, t2(32), bind)
            .expect("jit");
    assert_eq!(
        j.gpr[2],
        300 * 10,
        "the x86 body ran instead of the binding:\n{:#?}",
        tier2_log()
    );
    assert_eq!(
        tier2_stats().regions,
        before,
        "a region:\n{:#?}",
        tier2_log()
    );
}
