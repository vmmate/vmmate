//! XPERF-ADDR32FOLD step 0 (ALGO 4-memory-ordering.md lane A): a static census of the
//! memory operands of i386 code by addressing form, to decide whether folding `[reg+disp]`
//! and `[base+index*s+disp]` into the access is worth building (go: the foldable forms are at
//! least 15 % of the memory operands). A linear sweep of every executable section of the PE in
//! VMMATE_X86_CENSUS_PE (a decode error skips one byte), so it counts static operands, not
//! executed ones, and some of the bytes swept are data.
//!
//! `cargo test -p vmmate-x86 --test addr32_census -- --ignored --nocapture`

use std::collections::BTreeMap;
use vmmate_x86::decode::{self, NO_REG, Op, Operand, Seg};

fn u16_at(b: &[u8], o: usize) -> usize {
    u16::from_le_bytes([b[o], b[o + 1]]) as usize
}

fn u32_at(b: &[u8], o: usize) -> usize {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as usize
}

/// (virtual address, raw bytes) of each executable section.
fn code_sections(pe: &[u8]) -> Vec<(u64, &[u8])> {
    let nt = u32_at(pe, 0x3c);
    assert_eq!(&pe[nt..nt + 4], b"PE\0\0", "not a PE");
    let nsec = u16_at(pe, nt + 6);
    let opt = u16_at(pe, nt + 20);
    let base = u32_at(pe, nt + 24 + 28) as u64;
    let mut v = Vec::new();
    for k in 0..nsec {
        let s = nt + 24 + opt + 40 * k;
        let (va, raw_size, raw_ptr, flags) = (
            u32_at(pe, s + 12),
            u32_at(pe, s + 16),
            u32_at(pe, s + 20),
            u32_at(pe, s + 36),
        );
        if flags & 0x2000_0000 != 0 && raw_ptr + raw_size <= pe.len() {
            v.push((base + va as u64, &pe[raw_ptr..raw_ptr + raw_size]));
        }
    }
    v
}

/// The form of an access's address, as the i386 translator (`mem_addr32`) sees it.
fn form(m: &decode::Mem) -> &'static str {
    let (b, i, d) = (m.base != NO_REG, m.index != NO_REG, m.disp);
    if m.seg == Seg::Fs || m.seg == Seg::Gs {
        return "segment fs/gs";
    }
    match (b, i) {
        (false, false) => "absolute [disp]",
        (true, false) if m.base == 4 => "[esp+disp] (exempt today)",
        (true, false) if d == 0 => "[reg]",
        (true, false) if (-256..0).contains(&d) => "[reg-disp], disp >= -256 (1 word today)",
        (true, false) if (1..16384).contains(&d) => "FOLD [reg+disp], 0 < disp < 16 KiB",
        (true, false) => "[reg+disp] other",
        (_, true) if d == 0 => "[b+i*s]",
        (true, true) if (1..16384).contains(&d) => "FOLD [b+i*s+disp], 0 < disp < 16 KiB",
        (false, true) => "[i*s+disp]",
        (true, true) => "[b+i*s+disp] other",
    }
}

#[test]
#[ignore]
fn census() {
    let path = std::env::var("VMMATE_X86_CENSUS_PE").expect("VMMATE_X86_CENSUS_PE=<i386 PE>");
    let pe = std::fs::read(&path).expect("read the PE");
    let mut forms: BTreeMap<&str, u64> = BTreeMap::new();
    let (mut insts, mut errors) = (0u64, 0u64);
    for (va, code) in code_sections(&pe) {
        let mut off = 0;
        while off < code.len() {
            let end = (off + 15).min(code.len());
            match decode::decode32(&code[off..end], va + off as u64) {
                Ok(i) => {
                    insts += 1;
                    if i.op != Op::Lea {
                        for o in i.ops {
                            if let Operand::Mem(m) = o {
                                *forms.entry(form(&m)).or_default() += 1;
                            }
                        }
                    }
                    off += (i.len as usize).max(1);
                }
                Err(_) => {
                    errors += 1;
                    off += 1;
                }
            }
        }
    }
    let total: u64 = forms.values().sum();
    let fold: u64 = forms
        .iter()
        .filter(|(k, _)| k.starts_with("FOLD"))
        .map(|(_, n)| n)
        .sum();
    println!("{path}: {insts} instructions, {errors} undecodable bytes, {total} memory operands");
    for (k, n) in &forms {
        println!("  {k:45} {n:9} {:5.1} %", 100.0 * *n as f64 / total as f64);
    }
    println!(
        "foldable {fold} = {:.1} % of memory operands, {:.1} per 100 instructions: {}",
        100.0 * fold as f64 / total as f64,
        100.0 * fold as f64 / insts as f64,
        if fold * 100 >= 15 * total {
            "GO (>= 15 %)"
        } else {
            "NO GO (< 15 %)"
        }
    );
}
