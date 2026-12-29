//! Differential fuzz of the x86 decoder (`src/decode.rs`) against iced-x86, a complete
//! reference decoder (dev-dependency only), in 64-bit and 32-bit mode.
//!
//! Byte streams come from two generators: plain random bytes, and a structured generator that
//! builds legacy prefixes, REX, an opcode from one of the maps (one-byte, 0F, 0F38, 0F3A, VEX
//! C4/C5, x87) and a ModRM/SIB biased toward the interesting forms (RIP-relative, SIB, no-base
//! SIB). For every stream where our decoder returns an instruction it must agree with iced on:
//!
//! - the instruction is valid at all (iced rejects it: we accept an invalid encoding);
//! - its length (and a `Truncated` from us must mean iced also ran out of bytes);
//! - the memory operand: base, index, scale, displacement (RIP/EIP-relative resolved to the
//!   absolute address), FS/GS segment;
//! - every GPR/XMM/YMM/MMX register operand iced reports, with its size (operand size, REX,
//!   high-byte registers);
//! - every immediate and the near branch target;
//! - the LOCK prefix.
//!
//! `Unsupported` from us is not a disagreement (the decoder covers a subset; the callers fall
//! back), it is only counted. Known, intentional differences are listed in `allowed()` with
//! the reason.
//!
//! `VMMATE_X86_DIFF=<n>` sets the cases per mode and generator (default 50 000, a few seconds
//! in debug); `VMMATE_X86_DIFF_SEED=<n>` the seed; `VMMATE_X86_DIFF_REPORT=1` prints the
//! counters and coverage gaps. A long campaign: `VMMATE_X86_DIFF=2000000 cargo test --release
//! -p vmmate-x86 --test decoder_diff -- --nocapture`.
//!
//! The decoder source is compiled into this test directly (`#[path]`), not through the crate:
//! it is pure Rust, while the crate's JIT needs macOS (MAP_JIT, `pthread_jit_write_protect_np`).
//! `difffuzz/Cargo.toml` builds this file alone, so the fuzz also runs on Linux:
//! `cargo test --release --manifest-path crates/vmmate-x86/difffuzz/Cargo.toml`.

use std::collections::BTreeMap;

use iced_x86::{
    Decoder, DecoderError, DecoderOptions, EncodingKind, Formatter, Instruction, IntelFormatter,
    OpKind, Register,
};
// (an inline module with a directory path, so decode.rs's own `mod sse4; mod vex;` resolve to
// src/decode/ as in the crate)
#[allow(
    dead_code,
    clippy::enum_variant_names,
    reason = "the decoder's API is wider than what the fuzz compares; its public names are \
              linted in the crate"
)]
#[path = "../src"]
mod src {
    pub mod decode;
}

use src::decode::{self, DecodeError, Inst, NO_REG, Op, Operand, Seg};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
}

const LEGACY: [u8; 11] = [
    0x66, 0x67, 0xf2, 0xf3, 0xf0, 0x64, 0x65, 0x2e, 0x3e, 0x26, 0x36,
];

/// A structured instruction-shaped byte stream (16 bytes; the decoders read at most 15).
fn structured(r: &mut Rng, m32: bool) -> [u8; 16] {
    let mut b = [0u8; 16];
    for x in b.iter_mut() {
        *x = r.byte();
    }
    let mut p = 0;
    let n = match r.below(20) {
        0..=9 => 0,
        10..=15 => 1,
        16..=18 => 2,
        _ => 3,
    };
    for _ in 0..n {
        b[p] = LEGACY[r.below(LEGACY.len() as u64) as usize];
        p += 1;
    }
    if !m32 && r.below(2) == 0 {
        b[p] = 0x40 | (r.byte() & 15);
        p += 1;
    }
    match r.below(100) {
        0..=44 => p += 1,
        45..=69 => {
            b[p] = 0x0f;
            p += 2;
        }
        70..=79 => {
            b[p] = 0x0f;
            b[p + 1] = 0x38;
            p += 3;
        }
        80..=86 => {
            b[p] = 0x0f;
            b[p + 1] = 0x3a;
            p += 3;
        }
        87..=94 => {
            if r.below(2) == 0 {
                b[p] = 0xc5;
                if m32 {
                    b[p + 1] |= 0x80; // VEX.R must be 1 (inverted) in 32-bit mode
                }
                p += 3;
            } else {
                b[p] = 0xc4;
                b[p + 1] = (b[p + 1] & 0xe0) | (1 + r.below(3) as u8);
                if m32 {
                    b[p + 1] |= 0xc0;
                }
                p += 4;
            }
        }
        _ => {
            b[p] = 0xd8 + (r.byte() & 7);
            p += 1;
        }
    }
    // ModRM (whether or not the opcode has one): bias toward RIP-relative and SIB forms
    let m = &mut b[p];
    match r.below(8) {
        0 | 1 => *m = (*m & 0x38) | 0x05, // mod 00 r/m 101: RIP-relative / disp32
        2 | 3 => *m = (*m & 0xf8) | 0x04, // SIB
        4 => *m |= 0xc0,                  // register form
        _ => {}
    }
    if *m & 7 == 4 && *m >> 6 != 3 && r.below(3) == 0 {
        b[p + 1] = (b[p + 1] & 0xf8) | 0x05; // SIB base 101 (no base with mod 00)
    }
    b
}

/// Our number for an iced GPR; `Err(n)` for AH..BH (High8(n)).
fn gpr_num(reg: Register) -> Result<u8, u8> {
    if reg.is_gpr8() {
        let i = reg as u32 - Register::AL as u32;
        return match i {
            4..=7 => Err((i - 4) as u8),
            8.. => Ok((i - 4) as u8),
            _ => Ok(i as u8),
        };
    }
    Ok(reg.number() as u8)
}

/// One disagreement class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    AcceptsInvalid,
    Length,
    Truncated,
    Memory,
    /// Ours has a memory operand where iced has none.
    ExtraMem,
    MemSize,
    Register,
    Immediate,
    Target,
    Lock,
}

/// Known differences that are intentional (the reason is the returned text); `None` when the
/// case is a real disagreement.
fn allowed(kind: Kind, ins: &Instruction, ours: &Inst) -> Option<&'static str> {
    Some(match (kind, ours.op) {
        // CLI/STI/IN/OUT/INS/OUTS/HLT/MOV CRn/DRn decode to Op::Hlt, which raises #GP (Windows:
        // STATUS_PRIVILEGED_INSTRUCTION) without looking at the operands; where the CPU raises
        // #UD instead (CR7, DR8+) both fault in user mode.
        (_, Op::Hlt) => "privileged instruction: operands not decoded, #GP",
        // x87 register forms are passed through as Op::X87(escape, modrm); x87::exec_reg raises
        // #UD for the undefined ones at execution
        (Kind::AcceptsInvalid, Op::X87(_)) => "x87 register form: validity checked by x87::exec",
        // hint NOPs, PREFETCHh, CLFLUSH, CLDEMOTE: no operands kept (nothing to execute)
        (Kind::Memory | Kind::Register, Op::Nop) => "hint NOP / prefetch: operands dropped",
        // string instructions have implicit operands (rSI/rDI/rAX/DX)
        (Kind::Register, Op::Lods | Op::Stos | Op::Scas | Op::Movs | Op::Cmps) => {
            "string instruction: implicit operands"
        }
        // XLAT: iced reports AL as the index register; ours is the documented [rBX + AL] form
        (Kind::Memory, Op::Xlat) => "xlat: AL index implicit",
        // far CALL/JMP m16:32: `Mem::size` is the offset's size (the executor reads the
        // selector after it); FXSAVE/FXRSTOR: size 0, the executor handles the 512-byte image
        // MASKMOVQ/MASKMOVDQU store to [rDI]; POP Sreg loads the selector from the stack slot:
        // ours makes the implicit memory operand explicit
        (Kind::ExtraMem, Op::Maskmovq | Op::Maskmovdqu | Op::LoadSeg) => "implicit memory operand",
        (Kind::MemSize, Op::FarCall | Op::FarJmp) => "far pointer: size is the offset's",
        (Kind::MemSize, Op::Fxsave | Op::Fxrstor) => "fxsave image: size 0",
        // MOV Sreg, r32: only the low 16 bits are a selector
        (Kind::Register, Op::LoadSeg) => "mov sreg, r: 16-bit selector",
        // REX.W on MOVMSK/PMOVMSKB/PEXTRB/W/EXTRACTPS (the 32-bit result is zero-extended either
        // way) and on PINSRB/W (they read the low 8/16 bits either way); PEXTRD/Q, PINSRD/Q
        // (where REX.W matters) are checked
        (
            Kind::Register,
            Op::Movmsk(_)
            | Op::Pmovmskb
            | Op::Pextrw
            | Op::Pinsrw
            | Op::Pextr(1 | 2)
            | Op::Pinsr(1 | 2)
            | Op::Extractps,
        ) => "REX.W ignored: same result",
        // VEX CMPPS/PD/SS/SD: the predicate is imm8[4:0], the upper bits are ignored
        (Kind::Immediate, Op::Cmpf(_)) if ins.immediate8() & 0x1f == imm_of(ours) as u8 & 0x1f => {
            "cmp predicate imm8[4:0]"
        }
        _ => return None,
    })
}

/// The first immediate operand of ours (0 if none).
fn imm_of(o: &Inst) -> i64 {
    o.ops
        .iter()
        .find_map(|x| match x {
            Operand::Imm(v) => Some(*v),
            _ => None,
        })
        .unwrap_or(0)
}

#[derive(Default)]
struct Stats {
    cases: u64,
    ours_ok: u64,
    unsupported: u64,
    iced_invalid: u64,
    allowed: BTreeMap<&'static str, u64>,
    bad: BTreeMap<(Kind, String), (u64, String)>,
    gaps: BTreeMap<String, (u64, String)>,
}

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn text(ins: &Instruction) -> String {
    let mut s = String::new();
    IntelFormatter::new().format(ins, &mut s);
    s
}

fn check(st: &mut Stats, bytes: &[u8], m32: bool, ip: u64) {
    st.cases += 1;
    let bits = if m32 { 32 } else { 64 };
    let mut dec = Decoder::with_ip(bits, bytes, ip, DecoderOptions::NONE);
    let ins = dec.decode();
    let err = dec.last_error();
    let ours = decode::decode_mode(bytes, ip, m32);
    let mode = if m32 { "32" } else { "64" };
    let bad = |st: &mut Stats, kind: Kind, ins: &Instruction, detail: String| {
        // invalid encodings are grouped by what we decoded them as (iced has no mnemonic)
        let what = match (kind, &ours) {
            (Kind::AcceptsInvalid, Ok(o)) => format!("ours {:?} lock {}", o.op, o.lock),
            _ => format!("{:?}", ins.mnemonic()),
        };
        let key = (kind, format!("{mode} {what}"));
        let e = st.bad.entry(key).or_insert((0, String::new()));
        if e.0 == 0 {
            e.1 = format!("{} | {} | {detail}", hex(bytes), text(ins));
        }
        e.0 += 1;
    };
    let o = match ours {
        Err(DecodeError::Unsupported(_)) => {
            if err == DecoderError::None {
                st.unsupported += 1;
                let e = st
                    .gaps
                    .entry(format!("{mode} {:?}", ins.mnemonic()))
                    .or_insert((0, String::new()));
                if e.0 == 0 {
                    e.1 = format!("{} | {}", hex(&bytes[..ins.len()]), text(&ins));
                }
                e.0 += 1;
            } else {
                st.iced_invalid += 1;
            }
            return;
        }
        Err(DecodeError::Truncated) => {
            if err == DecoderError::None {
                bad(st, Kind::Truncated, &ins, "ours: Truncated".into());
            }
            return;
        }
        Ok(o) => o,
    };
    st.ours_ok += 1;
    if err != DecoderError::None {
        st.iced_invalid += 1;
        if let Some(why) = allowed(Kind::AcceptsInvalid, &ins, &o) {
            *st.allowed.entry(why).or_default() += 1;
        } else {
            bad(
                st,
                Kind::AcceptsInvalid,
                &ins,
                format!("iced {err:?}, ours {:?} len {}", o.op, o.len),
            );
        }
        return;
    }
    let report = |st: &mut Stats, kind: Kind, detail: String| {
        if let Some(why) = allowed(kind, &ins, &o) {
            *st.allowed.entry(why).or_default() += 1;
        } else {
            bad(st, kind, &ins, detail);
        }
    };
    if o.len as usize != ins.len() {
        report(
            st,
            Kind::Length,
            format!("len ours {} iced {} ({:?})", o.len, ins.len(), o.op),
        );
        return;
    }
    if ins.has_lock_prefix() != o.lock {
        report(st, Kind::Lock, format!("lock ours {} ({:?})", o.lock, o.op));
    }
    let our_mem = o.ops.iter().find_map(|x| match x {
        Operand::Mem(m) => Some(*m),
        _ => None,
    });
    let our_regs: Vec<Operand> = o.ops.to_vec();
    let mut iced_has_mem = false;
    for k in 0..ins.op_count() {
        match ins.op_kind(k) {
            OpKind::Memory => {
                iced_has_mem = true;
                let Some(m) = our_mem else {
                    report(
                        st,
                        Kind::Memory,
                        format!("no memory operand ({:?} {:?})", o.op, o.ops),
                    );
                    continue;
                };
                // 32-bit address arithmetic: 32-bit mode, or a 0x67 among the prefixes
                let a32 = m32 || has_prefix(bytes, 0x67, m32);
                let mask = if a32 { 0xffff_ffffu64 } else { u64::MAX };
                let (base, disp) = if ins.is_ip_rel_memory_operand() {
                    (NO_REG, ins.ip_rel_memory_address())
                } else {
                    let base = match ins.memory_base() {
                        Register::None => NO_REG,
                        r => r.number() as u8,
                    };
                    (base, ins.memory_displacement64())
                };
                let (index, scale) = match ins.memory_index() {
                    Register::None => (NO_REG, 0),
                    r => (
                        r.number() as u8,
                        ins.memory_index_scale().trailing_zeros() as u8,
                    ),
                };
                let our_index_scale = if m.index == NO_REG { 0 } else { m.scale };
                let seg = match ins.segment_prefix() {
                    Register::FS => Seg::Fs,
                    Register::GS => Seg::Gs,
                    _ => Seg::None,
                };
                if m.base != base
                    || m.index != index
                    || our_index_scale != scale
                    || (m.disp as u64 & mask) != (disp & mask)
                    || m.seg != seg
                    || m.addr32 != a32
                {
                    report(
                        st,
                        Kind::Memory,
                        format!(
                            "ours base {} index {} scale {} disp {:#x} seg {:?} a32 {}; iced base {base} index {index} scale {scale} disp {disp:#x} seg {seg:?} a32 {a32}",
                            m.base, m.index, m.scale, m.disp, m.seg, m.addr32
                        ),
                    );
                }
                let isz = ins.memory_size().size();
                if isz != 0 && m.size as usize != isz {
                    report(
                        st,
                        Kind::MemSize,
                        format!("size ours {} iced {isz} ({:?})", m.size, o.op),
                    );
                }
            }
            OpKind::Register => {
                let reg = ins.op_register(k);
                let found = if reg.is_gpr() {
                    let size = reg.size() as u8;
                    match gpr_num(reg) {
                        // (BMI/BMI2 VEX forms keep their vvvv GPR in `vreg`)
                        Ok(num) => {
                            our_regs.contains(&Operand::Gpr { num, size })
                                || (ins.encoding() == EncodingKind::VEX && o.vreg == num)
                        }
                        Err(h) => our_regs.contains(&Operand::High8(h)),
                    }
                } else if reg.is_xmm() || reg.is_ymm() {
                    let n = reg.number() as u8;
                    our_regs.contains(&Operand::Xmm(n)) || (o.vex != 0 && o.vreg == n)
                } else if reg.is_mm() {
                    our_regs.contains(&Operand::Mmx(reg.number() as u8))
                } else {
                    true
                };
                if !found {
                    report(
                        st,
                        Kind::Register,
                        format!("{reg:?} not in ours {:?} {:?} vreg {}", o.op, o.ops, o.vreg),
                    );
                }
            }
            OpKind::Immediate8
            | OpKind::Immediate8_2nd
            | OpKind::Immediate16
            | OpKind::Immediate32
            | OpKind::Immediate64
            | OpKind::Immediate8to16
            | OpKind::Immediate8to32
            | OpKind::Immediate8to64
            | OpKind::Immediate32to64 => {
                let v = ins.immediate(k);
                let mask = match ins.op_kind(k) {
                    OpKind::Immediate8 | OpKind::Immediate8_2nd => 0xff,
                    OpKind::Immediate16 | OpKind::Immediate8to16 => 0xffff,
                    OpKind::Immediate32 | OpKind::Immediate8to32 => 0xffff_ffff,
                    _ => u64::MAX,
                };
                let found = our_regs
                    .iter()
                    .any(|x| matches!(x, Operand::Imm(i) if (*i as u64 & mask) == (v & mask)));
                if !found {
                    report(
                        st,
                        Kind::Immediate,
                        format!("imm {v:#x} not in ours {:?} {:?}", o.op, o.ops),
                    );
                }
            }
            OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64
                if o.target != ins.near_branch_target() =>
            {
                report(
                    st,
                    Kind::Target,
                    format!(
                        "target ours {:#x} iced {:#x}",
                        o.target,
                        ins.near_branch_target()
                    ),
                );
            }
            _ => {}
        }
    }
    if our_mem.is_some() && !iced_has_mem {
        report(
            st,
            Kind::ExtraMem,
            format!(
                "ours has a memory operand, iced none ({:?} {:?})",
                o.op, o.ops
            ),
        );
    }
}

/// Whether legacy prefix `p` is among the instruction's prefixes (REX bytes skipped in 64-bit
/// mode).
fn has_prefix(bytes: &[u8], p: u8, m32: bool) -> bool {
    for &b in bytes {
        if b == p {
            return true;
        }
        if !(LEGACY.contains(&b) || (!m32 && (0x40..=0x4f).contains(&b))) {
            return false;
        }
    }
    false
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
fn decoder_agrees_with_iced() {
    let n = env_u64("VMMATE_X86_DIFF", 50_000);
    let seed = env_u64("VMMATE_X86_DIFF_SEED", 0x5eed_d1ff);
    let report = std::env::var("VMMATE_X86_DIFF_REPORT").is_ok_and(|v| v == "1");
    let mut st = Stats::default();
    let mut r = Rng(seed | 1);
    for m32 in [false, true] {
        for g in 0..2 {
            for _ in 0..n {
                let b = if g == 0 {
                    let mut b = [0u8; 16];
                    for x in b.iter_mut() {
                        *x = r.byte();
                    }
                    b
                } else {
                    structured(&mut r, m32)
                };
                let ip = if m32 {
                    r.next() & 0xffff_fff0
                } else {
                    0x1_4000_0000 + (r.next() & 0xff_fff0)
                };
                // a quarter of the streams are cut short (truncation handling)
                let n = if r.below(4) == 0 {
                    1 + r.below(15) as usize
                } else {
                    15
                };
                check(&mut st, &b[..n], m32, ip);
            }
        }
    }
    eprintln!(
        "decoder_diff: {} cases, ours decoded {}, ours unsupported (iced valid) {}, iced invalid {}, allowed {:?}",
        st.cases, st.ours_ok, st.unsupported, st.iced_invalid, st.allowed
    );
    if report {
        let mut gaps: Vec<_> = st.gaps.iter().collect();
        gaps.sort_by_key(|(_, (c, _))| std::cmp::Reverse(*c));
        for (k, (c, ex)) in gaps.iter().take(60) {
            eprintln!("  gap {k}: {c} e.g. {ex}");
        }
    }
    for ((kind, mn), (c, ex)) in &st.bad {
        eprintln!("DISAGREE {kind:?} {mn}: {c} e.g. {ex}");
    }
    assert!(
        st.bad.is_empty(),
        "{} disagreement classes (see stderr)",
        st.bad.len()
    );
}
