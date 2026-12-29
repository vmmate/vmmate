//! Differential test of the discovery decoder against iced-x86 (MIT, dev-dependency only):
//! instruction lengths, validity and direct branch targets on pseudo-random bytes and on
//! compiler-shaped byte streams, in 32- and 64-bit mode.

use iced_x86::{Decoder, DecoderOptions, FlowControl};
use vmmate_x86_funcdisc::decode::{Bad, Flow, Mode, decode};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Bytes biased towards real code: common opcodes, prefixes, REX, VEX and ModRM shapes.
fn sample(r: &mut Rng, out: &mut [u8; 16]) {
    const HEAD: &[u8] = &[
        0x48, 0x49, 0x4c, 0x66, 0x67, 0xf2, 0xf3, 0x0f, 0x0f, 0x0f, 0xc5, 0xc4, 0x62, 0x8f, 0xe8,
        0xe9, 0xeb, 0x74, 0xff, 0x8b, 0x89, 0x8d, 0x83, 0x81, 0xc7, 0xf6, 0xf7, 0x63, 0xd9, 0xdd,
        0xa1, 0xb8, 0x9a, 0xea, 0xc2, 0xc8, 0x64, 0x65, 0x2e, 0xf0,
    ];
    for b in out.iter_mut() {
        *b = r.next() as u8;
    }
    if !r.next().is_multiple_of(4) {
        out[0] = HEAD[(r.next() % HEAD.len() as u64) as usize];
        if out[0] == 0x0f && r.next().is_multiple_of(3) {
            out[1] = [0x38, 0x3a, 0x1f, 0x84, 0xb6][(r.next() % 5) as usize];
        }
    }
}

fn check(mode: Mode, n: usize, seed: u64) {
    let bits = if mode == Mode::X64 { 64 } else { 32 };
    let mut r = Rng(seed);
    let mut buf = [0u8; 16];
    let (mut valid, mut mismatch, mut we_refuse) = (0u32, Vec::new(), 0u32);
    for _ in 0..n {
        sample(&mut r, &mut buf);
        let ip = 0x1000_0000u64;
        let mut d = Decoder::with_ip(bits, &buf, ip, DecoderOptions::NONE);
        let i = d.decode();
        let ours = decode(mode, &buf, ip);
        if i.is_invalid() {
            continue;
        }
        valid += 1;
        match ours {
            Ok(o) => {
                if o.len as usize != i.len() {
                    mismatch.push(format!(
                        "{:02x?} ours {} iced {} ({})",
                        &buf[..i.len()],
                        o.len,
                        i.len(),
                        i
                    ));
                    continue;
                }
                let direct = matches!(
                    i.flow_control(),
                    FlowControl::UnconditionalBranch
                        | FlowControl::ConditionalBranch
                        | FlowControl::Call
                ) && i.near_branch_target() != 0;
                if direct
                    && o.target != Some(i.near_branch_target())
                    && matches!(o.flow, Flow::Jmp | Flow::Jcc | Flow::Call)
                {
                    mismatch.push(format!(
                        "{:02x?} target ours {:x?} iced {:#x} ({})",
                        &buf[..i.len()],
                        o.target,
                        i.near_branch_target(),
                        i
                    ));
                }
                let iced_flow = match i.flow_control() {
                    FlowControl::Return => Some(Flow::Ret),
                    FlowControl::IndirectBranch if !i.is_jmp_far_indirect() => Some(Flow::JmpInd),
                    FlowControl::IndirectCall if !i.is_call_far_indirect() => Some(Flow::CallInd),
                    _ => None,
                };
                if let Some(f) = iced_flow
                    && f != o.flow
                {
                    mismatch.push(format!(
                        "{:02x?} flow ours {:?} iced {:?} ({})",
                        &buf[..i.len()],
                        o.flow,
                        i.flow_control(),
                        i
                    ));
                }
            }
            Err(Bad::Invalid) => we_refuse += 1,
            Err(Bad::Truncated) => {
                mismatch.push(format!("{:02x?} truncated, iced {}", &buf[..i.len()], i))
            }
        }
    }
    assert!(valid > n as u32 / 4, "too few valid samples: {valid}");
    // refusing a valid encoding only costs recall (the walk stops as on a conflict); a wrong
    // length or target would cost correctness, so none is allowed
    assert!(
        mismatch.is_empty(),
        "{} mismatches of {valid}, first: {:#?}",
        mismatch.len(),
        &mismatch[..mismatch.len().min(12)]
    );
    assert!(
        we_refuse * 200 < valid,
        "refused {we_refuse} of {valid} valid encodings"
    );
}

#[test]
fn x64_matches_iced() {
    check(Mode::X64, 400_000, 0x9e37_79b9_7f4a_7c15);
}

#[test]
fn x86_matches_iced() {
    check(Mode::X86, 400_000, 0x2545_f491_4f6c_dd1d);
}
