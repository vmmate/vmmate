//! Tier 2's region-entry CF (lower.rs entry_cf, plan xlat-2x 10.1 item 2): an INC/DEC at a
//! region's entry whose CF is read later gets the CF of the producer before the region (tier
//! 1's lazy record). Every case runs a hot inner loop `inc; adc; dec; jnz` entered from tier-1
//! code (a HIGH8 move tier 2 does not lower keeps the outer path out of the region) right after
//! a producer of each kind and size, under tier 2 with the engine's levers, and checks:
//! - the final state equals the interpreter's (CF of the producer reaches the ADC);
//! - every save_cf helper key names a real producer kind (<= SBB): PH1D logged FOP values that
//!   were no record (kind 0x9c size 0x94 and three more);
//! - with Config::flag_inline the region entry runs no save_cf helper for the kinds tier 1's
//!   chain covers.

use std::sync::atomic::Ordering;
use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config, tier2_log, tier2_stats};
use vmmate_x86::testkit::{self, Case, Snap};

/// CF PF AF ZF SF OF.
const ARITH_FLAGS: u64 = 0x8d5;

/// The producers of the loop's exit test, each ZF = (RCX == 0), and CF = (RCX != 0) where the
/// kind has a carry: (name, instructions).
const PRODUCERS: &[(&str, &str)] = &[
    ("sub4", "cmp %ecx,%r12d"),
    ("sub8", "cmp %rcx,%r12"),
    ("sub2", "cmp %cx,%r12w"),
    ("sub1", "cmp %cl,%r12b"),
    ("add4", "mov %ecx,%r11d; add $-1,%r11d; lea 1(%r11),%r11d"),
    ("add8", "mov %rcx,%r11; add $-1,%r11; lea 1(%r11),%r11"),
    ("add1", "mov %ecx,%r11d; add $-1,%r11b; lea 1(%r11),%r11d"),
    ("logic4", "test %ecx,%ecx"),
    ("logic8", "mov %rcx,%r11; or %r12,%r11"),
    ("logic2", "test %cx,%cx"),
    (
        "adc4",
        "xor %r11d,%r11d; sub %ecx,%r11d; cmp %ecx,%r12d; adc %ecx,%r11d",
    ),
    (
        "adc8",
        "xor %r11d,%r11d; sub %rcx,%r11; cmp %rcx,%r12; adc %rcx,%r11",
    ),
    ("sbb4", "cmp %ecx,%r12d; mov $0,%r11d; sbb %ecx,%r11d"),
    ("sbb8", "cmp %rcx,%r12; mov $0,%r11d; sbb %rcx,%r11"),
    ("sbb1", "cmp %cl,%r12b; mov $0,%r11d; sbb %cl,%r11b"),
    ("inc8", "cmp %rcx,%r12; lea -1(%rcx),%r11; inc %r11"),
    ("dec4", "cmp %rcx,%r12; lea 1(%rcx),%r11d; dec %r11d"),
];

/// A loop (200 times) whose head INC keeps the producer's CF (the exit test at its end) for
/// the ADC after it. Tier 1 runs the first iterations; its back edge then enters the region at
/// the head with the producer's record in tier 1's lazy registers (tier 2's entry version).
fn kernel(producer: &str) -> Vec<u8> {
    let body = format!(
        "mov $200,%ecx; xor %r12d,%r12d; \
         1: inc %r10d; adc $0,%esi; lea 0x1234(%rsi,%r10),%r8; lea -1(%rcx),%rcx; {producer}; \
         jnz 1b; \
         mov %rsi,0xf00(%rbx); mov %r8,0xf08(%rbx); mov %r11,0xf10(%rbx)"
    );
    let src = format!(".text\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn case<'a>(code: &'a [u8], data: &'a [u8]) -> Case<'a> {
    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x203,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[0] = 0x1234;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s.gpr[8] = 0x8000_0001_7fff_fff3;
    s.gpr[9] = 0x0123_4567_89ab_cdef;
    Case {
        name: "tier2_entry_cf",
        code,
        data,
        snap: s,
        flag_mask: ARITH_FLAGS,
    }
}

/// NZCV-CARRIER forced on (VMMATE_X86_LEVERS_FORCE=nzcv_carrier, on a FlagM host): every
/// block edge carries the flags in host NZCV, so a region's entry receives the carrier's record
/// (kind NZCV), never the producer's; the producer checks below then do not apply.
fn carrier() -> bool {
    jit::has_flagm()
        && std::env::var("VMMATE_X86_LEVERS_FORCE")
            .is_ok_and(|v| v.split(',').any(|l| l.trim() == "nzcv_carrier"))
}

/// A save_cf key that names a record: a producer kind (<= SBB), or the carrier's.
fn a_record(kind: u64, size: u64) -> bool {
    kind <= 10 && matches!(size, 1 | 2 | 4 | 8) || carrier() && (kind, size) == (11, 8)
}

fn cfg(levers: &str) -> Config {
    let mut c = Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"));
    c.tier2 = 2;
    c
}

/// The save_cf keys (kind, size, calls) counted since `before`.
fn save_cf_since(before: &[(String, u64)]) -> Vec<(u64, u64, u64)> {
    let mut out = Vec::new();
    for (k, n) in jit::helper_profile() {
        let Some(rest) = k.strip_prefix("save_cf kind=") else {
            continue;
        };
        let was = before.iter().find(|e| e.0 == k).map_or(0, |e| e.1);
        if n == was {
            continue;
        }
        let (kind, size) = rest.split_once(" size=").expect("key");
        out.push((kind.parse().unwrap(), size.parse().unwrap(), n - was));
    }
    out
}

/// The (kind, size) of a producer's record, from its name (crate::flags kinds).
fn record(name: &str) -> (u64, u64) {
    let at = name.find(|c: char| c.is_ascii_digit()).expect("size");
    let kind = match &name[..at] {
        "add" => 1,
        "sub" => 2,
        "logic" => 3,
        "inc" => 4,
        "dec" => 5,
        "adc" => 9,
        "sbb" => 10,
        k => panic!("kind {k}"),
    };
    (kind, name[at..].parse().unwrap())
}

const LEVERS: &[&str] = &[
    "fault_flags",
    "every,ic,fault_flags,x87_t1",
    "every,ic,fault_flags,x87_t1,flaginl",
];

#[test]
fn x64_region_entry_cf_of_every_producer() {
    jit::fault::install_guest_faults();
    jit::HELPER_PROFILE.store(true, Ordering::Relaxed);
    let _g = testkit::lock();
    let data = vec![0u8; 0x1000];
    let mut report = Vec::new();
    for &(name, p) in PRODUCERS {
        let code = kernel(p);
        let c = case(&code, &data);
        let want = testkit::run_emulated(&c, Mode::Interp, Config::default()).expect("interp");
        for &lv in LEVERS {
            let before_p = jit::helper_profile();
            let before = tier2_stats();
            let got = testkit::run_emulated(&c, Mode::Jit, cfg(lv)).expect("jit");
            let after = tier2_stats();
            assert!(
                after.regions > before.regions,
                "{name} {lv}: no region\n{:#?}",
                tier2_log()
            );
            let d = testkit::diff(&want, &got, ARITH_FLAGS);
            assert!(d.is_empty(), "{name} {lv}: {d}");
            let keys = save_cf_since(&before_p);
            for &(kind, size, n) in &keys {
                assert!(
                    a_record(kind, size),
                    "{name} {lv}: save_cf key kind={kind} size={size} ({n} calls) is no record"
                );
            }
            if lv.contains("flaginl") {
                assert!(keys.is_empty(), "{name} {lv}: save_cf helper ran: {keys:?}");
            } else if !carrier() {
                // the region's entry passes the producer's record to the helper
                assert!(
                    keys.iter().any(|k| (k.0, k.1) == record(name)),
                    "{name} {lv}: no save_cf of the producer: {keys:?}"
                );
            }
            report.push(format!("{name} {lv}: {keys:?}"));
        }
    }
    eprintln!("{}", report.join("\n"));
}

/// Shift producers, each ZF = (RCX == 0) and CF set: (name, instructions). A shift on the
/// loop's own back edge makes tier 2 refuse the region (its CF has no form after the join), so
/// they run on a side path tier 1 keeps (a HIGH8 move), which re-enters the region's head.
const SHIFTS: &[(&str, &str)] = &[
    ("shr4", "lea 1(%rcx,%rcx),%r11d; shr $1,%r11d"),
    ("shr8", "lea 1(%rcx,%rcx),%r11; shr $1,%r11"),
    (
        "shl4",
        "mov $0x80000000,%r11d; lea (%r11,%rcx),%r11d; shl $1,%r11d",
    ),
    (
        "shl8",
        "mov $0x8000000000000000,%r11; lea (%r11,%rcx),%r11; shl $1,%r11",
    ),
    ("sar4", "lea 1(%rcx,%rcx),%r11d; sar $1,%r11d"),
    ("sar8", "lea 1(%rcx,%rcx),%r11; sar $1,%r11"),
];

/// [`kernel`] whose every 16th iteration takes the side path with `shift` before the back edge.
fn kernel_side(shift: &str) -> Vec<u8> {
    let body = format!(
        "mov $200,%ecx; xor %r12d,%r12d; \
         1: inc %r10d; adc $0,%esi; lea 0x1234(%rsi,%r10),%r8; lea -1(%rcx),%rcx; \
         test $15,%cl; jz 4f; cmp %rcx,%r12; jnz 1b; jmp 3f; \
         4: mov %ah,%dl; {shift}; jnz 1b; \
         3: mov %rsi,0xf00(%rbx); mov %r8,0xf08(%rbx); mov %r11,0xf10(%rbx)"
    );
    let src = format!(".text\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

#[test]
fn x64_region_entry_cf_after_a_shift() {
    jit::fault::install_guest_faults();
    jit::HELPER_PROFILE.store(true, Ordering::Relaxed);
    let _g = testkit::lock();
    let data = vec![0u8; 0x1000];
    let mut report = Vec::new();
    for &(name, p) in SHIFTS {
        let code = kernel_side(p);
        let c = case(&code, &data);
        let want = testkit::run_emulated(&c, Mode::Interp, Config::default()).expect("interp");
        let kind = match &name[..3] {
            "shl" => 6,
            "shr" => 7,
            _ => 8,
        };
        let size: u64 = name[3..].parse().unwrap();
        for &lv in LEVERS {
            let before_p = jit::helper_profile();
            let before = tier2_stats();
            let t2_before = jit::T2_SAVE_CF[kind as usize].load(Ordering::Relaxed);
            let got = testkit::run_emulated(&c, Mode::Jit, cfg(lv)).expect("jit");
            let t2_calls = jit::T2_SAVE_CF[kind as usize].load(Ordering::Relaxed) - t2_before;
            let after = tier2_stats();
            assert!(
                after.regions > before.regions,
                "{name} {lv}: no region\n{:#?}",
                tier2_log()
            );
            let d = testkit::diff(&want, &got, ARITH_FLAGS);
            assert!(d.is_empty(), "{name} {lv}: {d}");
            let keys = save_cf_since(&before_p);
            let shift_calls = keys
                .iter()
                .filter(|k| (k.0, k.1) == (kind, size))
                .map(|k| k.2)
                .sum::<u64>();
            if lv.contains("flaginl") {
                assert!(keys.is_empty(), "{name} {lv}: save_cf helper ran: {keys:?}");
                assert_eq!(
                    t2_calls, 0,
                    "{name} {lv}: the region's entry called the helper"
                );
            } else if !carrier() {
                // the side path has no INC: its jnz re-enters the loop head, whose INC calls
                // the helper once per side iteration, in tier 1 before the region exists and
                // at the region's entry (entry_cf, with the shift's record) after it
                assert!(
                    t2_calls > 0 && t2_calls <= shift_calls,
                    "{name} {lv}: {t2_calls} region-entry calls of the shift's save_cf, \
                     {shift_calls} in all: {keys:?}"
                );
            }
            report.push(format!("{name} {lv}: {keys:?}"));
        }
    }
    eprintln!("{}", report.join("\n"));
}

/// The i386 (WoW64) cases (run where the window below 4 GiB can be mapped, on macOS in the
/// signed runner): the 32-bit producers on the back edge, and the shifts on the side path,
/// (name, back-edge producer, side-path producer).
const I386: &[(&str, &str, &str)] = &[
    ("sub4", "cmp %ecx,%edi", "cmp %ecx,%edi"),
    ("sub2", "cmp %cx,%di", "cmp %ecx,%edi"),
    (
        "add4",
        "mov %ecx,%edx; add $-1,%edx; lea 1(%edx),%edx",
        "cmp %ecx,%edi",
    ),
    ("logic4", "test %ecx,%ecx", "cmp %ecx,%edi"),
    (
        "adc4",
        "xor %edx,%edx; sub %ecx,%edx; cmp %ecx,%edi; adc %ecx,%edx",
        "cmp %ecx,%edi",
    ),
    (
        "sbb4",
        "cmp %ecx,%edi; mov $0,%edx; sbb %ecx,%edx",
        "cmp %ecx,%edi",
    ),
    (
        "sbb1",
        "cmp %ecx,%edi; mov $0,%edx; sbb %cl,%dl",
        "cmp %ecx,%edi",
    ),
    (
        "dec4",
        "cmp %ecx,%edi; lea 1(%ecx),%edx; dec %edx",
        "cmp %ecx,%edi",
    ),
    (
        "shr4",
        "cmp %ecx,%edi",
        "lea 1(%ecx,%ecx),%edx; shr $1,%edx",
    ),
    (
        "shl4",
        "cmp %ecx,%edi",
        "lea 0x80000000(%ecx),%edx; shl $1,%edx",
    ),
    (
        "sar4",
        "cmp %ecx,%edi",
        "lea 1(%ecx,%ecx),%edx; sar $1,%edx",
    ),
];

#[test]
fn i386_region_entry_cf_of_every_producer() {
    if testkit::skip_i386() {
        return;
    }
    jit::fault::install_guest_faults();
    jit::HELPER_PROFILE.store(true, Ordering::Relaxed);
    let _g = testkit::lock();
    let w = testkit::window32();
    let data = vec![0u8; 0x1000];
    for &(name, back, side) in I386 {
        let body = format!(
            "mov $200,%ecx; xor %edi,%edi; xor %eax,%eax; \
             1: inc %ebp; adc $0,%esi; lea -1(%ecx),%ecx; \
             test $15,%cl; jz 4f; {back}; jnz 1b; jmp 3f; \
             4: mov %ch,%al; {side}; jnz 1b; \
             3: mov %esi,0xf00(%ebx); mov %ebp,0xf04(%ebx); mov %edx,0xf08(%ebx)"
        );
        let src = format!(".code32\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
        let code = testkit::assemble(&src)
            .expect("assemble")
            .func("p")
            .to_vec();
        let mut s = Snap {
            rflags: 0x203,
            mxcsr: 0x1f80,
            ..Snap::default()
        };
        s.gpr[3] = w.data;
        s.gpr[4] = w.data + 0x8000;
        s.gpr[5] = 0x7fff_fff3;
        let c = Case {
            name: "tier2_entry_cf_i386",
            code: &code,
            data: &data,
            snap: s,
            flag_mask: ARITH_FLAGS,
        };
        let want = testkit::run_emulated32(&c, Mode::Interp, Config::default()).expect("interp");
        for &lv in LEVERS {
            let mut k = cfg(lv);
            k.tier2_i386 = true;
            let before_p = jit::helper_profile();
            let before = tier2_stats();
            let got = testkit::run_emulated32(&c, Mode::Jit, k).expect("jit");
            assert!(
                tier2_stats().regions > before.regions,
                "{name} {lv}: no region\n{:#?}",
                tier2_log()
            );
            let d = testkit::diff(&want, &got, ARITH_FLAGS);
            assert!(d.is_empty(), "{name} {lv}: {d}");
            let keys = save_cf_since(&before_p);
            if lv.contains("flaginl") {
                assert!(keys.is_empty(), "{name} {lv}: save_cf helper ran: {keys:?}");
            }
            eprintln!("i386 {name} {lv}: {keys:?}");
        }
    }
}

/// Row 166 T1 (FOPDEAD): a region that leaves at a point where the flags are dead (a page fault
/// without fault_flags, before an ADD that writes every flag) after a compare with a memory
/// operand, whose loaded value tier 2 keeps in the first free lazy-flag register (FOP), leaves
/// FOP as a record kind: tier 1 reads FOP as the producer's kind (INC/DEC's save_cf), and PH1D-PH1F
/// logged the loaded values as save_cf keys (kind 92 size 155 = 0x9b5c).
#[test]
fn x64_dead_flag_exit_leaves_fop_a_record_kind() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let body = "mov $600,%ecx; xor %r13d,%r13d; mov $0x1000,%r11d; \
         1: mov %rbx,%rdi; cmp $100,%ecx; cmove %r11,%rdi; \
         cmpl $0x9b5c,(%rbx); setne %r9b; \
         mov (%rdi),%edx; add %edx,%r13d; dec %ecx; jnz 1b";
    let src = format!(".text\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    let code = testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec();
    let mut data = vec![0u8; 0x1000];
    data[..4].copy_from_slice(&0x9b5cu32.to_le_bytes());
    let c = case(&code, &data);
    for lv in ["", "every,ic,x87_t1"] {
        let before = tier2_stats();
        let r = testkit::run_emulated(&c, Mode::Jit, cfg(lv));
        assert_eq!(
            r.err(),
            Some(vmmate_x86::Fault::PageFault),
            "{lv}: no page fault"
        );
        assert!(
            tier2_stats().regions > before.regions,
            "{lv}: no region\n{:#?}",
            tier2_log()
        );
        let s = testkit::last_state();
        assert_eq!(
            s.gpr[1], 100,
            "{lv}: the fault is not the 500th iteration's load"
        );
        let op = s.flags.op;
        assert!(
            op & 0xff <= 10 && op >> 8 <= 8,
            "{lv}: FOP {op:#x} at the region's dead-flag exit is no record"
        );
    }
}
